//! Forward DTMF: A2p telephone events toward a circuit become one f-dsch Send
//! Burst DTMF Message (A.S0013-D 2.5, C.S0005-E 3.7.3.3.2.9).

use std::time::{Duration, Instant};

use cdma_common::access::{BdtmfmOffLength, BdtmfmOnLength, bdtmfm_digit};
use cdma_common::bits::Bitstream;
use cdma_common::lac::message_types::MessageId;
use cdma_common::lac::paging_messages::ForwardSendBurstDtmfMessage;
use log::{debug, info, warn};

use super::Bsc;
use super::traffic_forward::TrafficSignalingDetail;

/// Quiet time after the last digit before the collected digits are sent.
const FLUSH_DELAY: Duration = Duration::from_millis(120);
/// RFC 4733 durations count 8 kHz samples.
const SAMPLES_PER_MS: u16 = 8;
/// DTMF_ON_LENGTH caps at 350 ms (C.S0005-E Table 2.7.2.3.2.7-1).
const MAX_ON_MS: u32 = 350;
/// NUM_DIGITS is an 8-bit field.
const MAX_DIGITS: usize = u8::MAX as usize;
const RFC4733_STAR: u8 = 10;
const RFC4733_POUND: u8 = 11;

/// C.S0005-E Table 2.7.1.3.2.4-4 digit for an RFC 4733 event. Events 12 to 15
/// (A to D) have no code.
pub(crate) fn cdma_digit_from_event(event: u8) -> Option<u8> {
    match event {
        1..=9 => Some(event),
        0 => Some(bdtmfm_digit::ZERO),
        RFC4733_STAR => Some(bdtmfm_digit::STAR),
        RFC4733_POUND => Some(bdtmfm_digit::POUND),
        _ => None,
    }
}

/// The narrowest DTMF_ON_LENGTH at least as long as `ms`, capped at 350 ms.
fn on_length_for(ms: u32) -> BdtmfmOnLength {
    let ms = ms.min(MAX_ON_MS);
    [
        BdtmfmOnLength::Ms95,
        BdtmfmOnLength::Ms150,
        BdtmfmOnLength::Ms200,
        BdtmfmOnLength::Ms250,
        BdtmfmOnLength::Ms300,
    ]
    .into_iter()
    .find(|length| length.to_ms() >= ms)
    .unwrap_or(BdtmfmOnLength::Ms350)
}

/// Collects the digits of one circuit (RFC 4733 2.5). The first end packet
/// closes a digit, and its repeats are ignored.
#[derive(Debug, Default)]
pub(crate) struct ForwardDtmfAssembler {
    current: Option<(u8, u16)>,
    closed: Option<(u8, u16)>,
    digits: Vec<(u8, u16)>,
    flush_at: Option<Instant>,
}

impl ForwardDtmfAssembler {
    pub(crate) fn push(&mut self, event: &cdma_ios::DtmfBearerEvent, now: Instant) {
        let same_as_current = self.current.is_some_and(|(code, _)| code == event.event);
        if event.start_of_event || !same_as_current {
            if self.closed == Some((event.event, event.duration_samples)) && !event.start_of_event {
                return;
            }
            self.current = Some((event.event, event.duration_samples));
            self.closed = None;
            self.flush_at = None;
        }
        if let Some((_, duration)) = self.current.as_mut() {
            *duration = (*duration).max(event.duration_samples);
        }
        if event.end
            && let Some(digit) = self.current.take()
        {
            self.closed = Some(digit);
            self.digits.push(digit);
            self.flush_at = Some(now + FLUSH_DELAY);
        }
    }

    pub(crate) fn flush_at(&self) -> Option<Instant> {
        self.flush_at
    }

    /// The message for the collected digits once the quiet time has passed.
    pub(crate) fn take_due(&mut self, now: Instant) -> Option<ForwardSendBurstDtmfMessage> {
        if self.flush_at.is_none_or(|at| at > now) || self.current.is_some() {
            return None;
        }
        self.flush_at = None;
        let collected = std::mem::take(&mut self.digits);
        let longest_ms = collected
            .iter()
            .map(|&(_, duration)| u32::from(duration / SAMPLES_PER_MS))
            .max()
            .unwrap_or_default();
        let digits: Vec<u8> = collected
            .iter()
            .filter_map(|&(event, _)| {
                let digit = cdma_digit_from_event(event);
                if digit.is_none() {
                    debug!("BSC: forward DTMF event {event} has no CDMA digit, dropped");
                }
                digit
            })
            .take(MAX_DIGITS)
            .collect();
        (!digits.is_empty()).then(|| ForwardSendBurstDtmfMessage {
            dtmf_on_length: on_length_for(longest_ms),
            dtmf_off_length: BdtmfmOffLength::Ms100,
            digits,
        })
    }
}

impl Bsc {
    pub(crate) fn handle_forward_bearer_dtmf(&mut self, event: cdma_ios::DtmfBearerEvent) {
        debug!(
            "BSC: forward DTMF on A2p circuit_id={} event={} duration={} end={}",
            event.circuit_id, event.event, event.duration_samples, event.end,
        );
        self.forward_dtmf
            .entry(event.circuit_id)
            .or_default()
            .push(&event, Instant::now());
    }

    pub(crate) fn flush_forward_dtmf(&mut self, now: Instant) {
        let due: Vec<(u16, ForwardSendBurstDtmfMessage)> = self
            .forward_dtmf
            .iter_mut()
            .filter_map(|(circuit, assembler)| Some((*circuit, assembler.take_due(now)?)))
            .collect();
        self.forward_dtmf
            .retain(|_, assembler| assembler.flush_at().is_some() || assembler.current.is_some());
        for (circuit, message) in due {
            let Some((_, cell, walsh_code)) = self.mobiles.locate_msc_circuit(circuit) else {
                debug!("BSC: forward DTMF for unknown circuit_id={circuit}, dropped");
                continue;
            };
            let sdu: Bitstream = match message.to_ftch_sdu() {
                Ok(sdu) => sdu,
                Err(error) => {
                    warn!("BSC: failed to encode Send Burst DTMF: {error}");
                    continue;
                }
            };
            info!(
                "BSC: sending {} forward DTMF digits on walsh={walsh_code}",
                message.digits.len()
            );
            if let Err(error) = self.send_traffic_signaling_with_detail(
                cell,
                walsh_code,
                sdu,
                MessageId::SendBurstDtmf,
                super::DEFAULT_TRAFFIC_ACK_SEQ,
                true,
                TrafficSignalingDetail {
                    send_burst_dtmf: Some(message),
                    ..Default::default()
                },
            ) {
                warn!("BSC: failed to send Send Burst DTMF on walsh={walsh_code}: {error}");
            }
        }
    }

    pub(crate) fn next_forward_dtmf_deadline(&self) -> Option<Instant> {
        self.forward_dtmf
            .values()
            .filter_map(ForwardDtmfAssembler::flush_at)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(event: u8, duration: u16, end: bool, start: bool) -> cdma_ios::DtmfBearerEvent {
        cdma_ios::DtmfBearerEvent {
            circuit_id: 7,
            event,
            volume: 10,
            duration_samples: duration,
            end,
            start_of_event: start,
        }
    }

    #[test]
    fn rfc4733_packets_become_one_burst_in_order() {
        let now = Instant::now();
        let mut assembler = ForwardDtmfAssembler::default();
        for (event, last) in [(5u8, 1600u16), (RFC4733_POUND, 800), (0, 2400)] {
            assembler.push(&packet(event, 160, false, true), now);
            assembler.push(&packet(event, last / 2, false, false), now);
            for _ in 0..3 {
                assembler.push(&packet(event, last, true, false), now);
            }
        }
        assembler.push(&packet(12, 400, true, true), now);
        assert!(
            assembler.take_due(now).is_none(),
            "waits for the quiet time"
        );
        let message = assembler.take_due(now + FLUSH_DELAY).expect("one burst");
        assert_eq!(
            message.digits,
            vec![5, bdtmfm_digit::POUND, bdtmfm_digit::ZERO]
        );
        assert_eq!(message.dtmf_on_length, BdtmfmOnLength::Ms300);
        assert_eq!(message.dtmf_off_length, BdtmfmOffLength::Ms100);
        assert!(assembler.take_due(now + FLUSH_DELAY * 2).is_none());
    }

    #[test]
    fn on_length_and_digit_mapping() {
        assert_eq!(on_length_for(40), BdtmfmOnLength::Ms95);
        assert_eq!(on_length_for(100), BdtmfmOnLength::Ms150);
        assert_eq!(on_length_for(900), BdtmfmOnLength::Ms350);
        assert_eq!(
            cdma_digit_from_event(RFC4733_STAR),
            Some(bdtmfm_digit::STAR)
        );
        assert_eq!(cdma_digit_from_event(15), None);
        for event in 0..12 {
            let digit = cdma_digit_from_event(event).unwrap();
            assert_eq!(
                cdma_ios::DtmfBearerEvent::event_from_cdma_digit(digit),
                Some(event)
            );
        }
    }
}
