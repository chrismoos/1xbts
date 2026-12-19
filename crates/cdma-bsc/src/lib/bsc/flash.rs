//! Flash With Information relay between the traffic channel and A1.

use std::time::{Duration, Instant};

use cdma_common::access::AccessMessage;
use cdma_common::bits::Bitstream;
use cdma_common::events::{AccessCellId, AccessChannelEvent};
use cdma_common::lac::message_types::MessageId;
use cdma_common::lac::paging_messages::ForwardFlashWithInformationMessage;
use cdma_ios::info_records::info_record_list;
use cdma_ios::typed::{MsInformationRecord, MsInformationRecords, Tag};
use cdma_ios::{FlashWithInformationAckMessage, FlashWithInformationMessage, MessageType};
use log::{info, warn};

use super::core::Bsc;
use super::traffic_forward::TrafficSignalingDetail;

#[derive(Debug, Clone)]
pub(crate) struct PendingForwardFlash {
    pub completion: FlashCompletion,
    pub msg_seq: u8,
    pub pdu: Bitstream,
    pub attempts: u32,
    pub deadline: Instant,
}

/// What the BSC reports to the MSC once the mobile acknowledges the FWIM.
#[derive(Debug, Clone)]
pub(crate) enum FlashCompletion {
    A1Flash { call_id: u64, tag: Option<Tag> },
    FeatureNotification { imsi: String, tag: Option<Tag> },
}

impl Bsc {
    /// C.S0005-E 3.6.4: the flash belongs to the call control instance
    /// identified by NULL, which is the A1 call of the channel.
    pub(crate) fn relay_reverse_flash(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        event: &AccessChannelEvent,
    ) {
        let Some(AccessMessage::FlashWithInfo(flash)) = event.decoded_l3.as_ref() else {
            warn!("BSC: flash on walsh={walsh_code} has no decoded body, ignoring");
            return;
        };
        let Some(call_id) = self
            .mobiles
            .get_traffic_channel(cell, walsh_code)
            .and_then(|tc| tc.a1_call_id)
        else {
            info!("BSC: flash on walsh={walsh_code} has no A1 call, ignoring");
            return;
        };
        if let Some(con_ref) = flash.con_ref {
            info!(
                "BSC: EFWIM on walsh={walsh_code} with CON_REF={con_ref}, relayed without SOCI because concurrent services are not supported"
            );
        }
        let records = (!flash.records.is_empty()).then(|| MsInformationRecords {
            records: flash
                .records
                .iter()
                .map(|record| MsInformationRecord {
                    record_type: record.record_type,
                    content: record.data.clone(),
                })
                .collect(),
        });
        let message = FlashWithInformationMessage {
            ms_information_records: records,
            ..Default::default()
        };
        match message.encode() {
            Ok(payload) => {
                info!(
                    "BSC: relaying flash from walsh={walsh_code} call_id={call_id} records={}",
                    flash.records.len()
                );
                self.a1
                    .send_message(call_id, MessageType::FlashWithInformation, payload);
            }
            Err(error) => warn!("BSC: failed to encode A1 Flash with Information: {error}"),
        }
    }

    pub(crate) fn handle_a1_flash_with_information(
        &mut self,
        call_id: Option<u64>,
        message: FlashWithInformationMessage,
    ) {
        let Some(call_id) = call_id else {
            warn!("BSC: refusing A1 Flash with Information without call correlation");
            return;
        };
        let Some((_, cell, walsh_code)) = self.mobiles.locate_a1_call(call_id) else {
            warn!("BSC: A1 Flash with Information for unknown call_id={call_id}, ignoring");
            return;
        };
        let records = message
            .ms_information_records
            .as_ref()
            .map(info_record_list)
            .unwrap_or_default();
        if records.is_empty() {
            if let Some(tag) = message.tag {
                self.send_flash_ack(call_id, tag);
            }
            return;
        }
        self.send_forward_flash(
            cell,
            walsh_code,
            records,
            FlashCompletion::A1Flash {
                call_id,
                tag: message.tag,
            },
        );
    }

    /// Sends records to a mobile on a traffic channel as a Flash With
    /// Information Message (C.S0005-E 3.7.3.3.2.14) and holds it for the ack.
    pub(crate) fn send_forward_flash(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        records: cdma_common::lac::InfoRecordList,
        completion: FlashCompletion,
    ) -> bool {
        let air = ForwardFlashWithInformationMessage { records };
        let sdu = match air.to_ftch_sdu() {
            Ok(sdu) => sdu,
            Err(error) => {
                warn!("BSC: records do not fit FWIM: {error}");
                return false;
            }
        };
        let sent = self.send_traffic_signaling_pdu(
            cell,
            walsh_code,
            sdu,
            MessageId::FlashWithInfo,
            super::DEFAULT_TRAFFIC_ACK_SEQ,
            true,
            TrafficSignalingDetail {
                flash_with_info: Some(air),
                ..Default::default()
            },
        );
        match sent {
            Ok((msg_seq, pdu)) => {
                let deadline = Instant::now() + self.flash_ack_timeout();
                self.pending_forward_flash
                    .entry((cell, walsh_code))
                    .or_default()
                    .push(PendingForwardFlash {
                        completion,
                        msg_seq,
                        pdu,
                        attempts: 0,
                        deadline,
                    });
                true
            }
            Err(error) => {
                warn!("BSC: failed to send FWIM on walsh={walsh_code}: {error}");
                false
            }
        }
    }

    pub(crate) fn complete_forward_flash(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        ack_seq: u8,
    ) {
        let Some(pending) = self.pending_forward_flash.get_mut(&(cell, walsh_code)) else {
            return;
        };
        let Some(index) = pending.iter().position(|entry| entry.msg_seq == ack_seq) else {
            return;
        };
        let entry = pending.remove(index);
        if pending.is_empty() {
            self.pending_forward_flash.remove(&(cell, walsh_code));
        }
        match entry.completion {
            FlashCompletion::A1Flash {
                call_id,
                tag: Some(tag),
            } => self.send_flash_ack(call_id, tag),
            FlashCompletion::FeatureNotification {
                imsi,
                tag: Some(tag),
            } => self.send_feature_notification_ack(imsi, tag),
            _ => {}
        }
    }

    /// Drops a pending forward flash the mobile rejected. A.S0014-D defines no
    /// failing Ack, so the MSC's T62 decides what happens next.
    pub(crate) fn reject_forward_flash(&mut self, cell: AccessCellId, walsh_code: u8, ordq: u8) {
        if let Some(pending) = self.pending_forward_flash.remove(&(cell, walsh_code)) {
            warn!(
                "BSC: mobile on walsh={walsh_code} rejected {} FWIM (ORDQ=0x{ordq:02x})",
                pending.len()
            );
        }
    }

    pub(crate) fn drop_forward_flashes(&mut self, cell: AccessCellId, walsh_code: u8) {
        self.pending_forward_flash.remove(&(cell, walsh_code));
    }

    /// Sends unacknowledged FWIMs again with the same MSG_SEQ so the mobile's
    /// duplicate detection discards a second copy.
    pub(crate) fn retransmit_forward_flashes(&mut self, now: Instant) {
        let max_retries = self.config.traffic_retry.max_retries;
        let timeout = self.flash_ack_timeout();
        let mut resend = Vec::new();
        for (&(cell, walsh_code), entries) in self.pending_forward_flash.iter_mut() {
            entries.retain_mut(|entry| {
                if entry.deadline > now {
                    return true;
                }
                if entry.attempts >= max_retries {
                    warn!(
                        "BSC: FWIM msg_seq={} on walsh={walsh_code} not acknowledged after {} retransmissions",
                        entry.msg_seq, entry.attempts
                    );
                    return false;
                }
                entry.attempts += 1;
                entry.deadline = now + timeout;
                resend.push((cell, walsh_code, entry.pdu.clone()));
                true
            });
        }
        self.pending_forward_flash
            .retain(|_, entries| !entries.is_empty());
        for (cell, walsh_code, pdu) in resend {
            info!("BSC: retransmitting FWIM on walsh={walsh_code}");
            if let Err(error) = self.enqueue_f_dsch_pdu(cell, walsh_code, &pdu) {
                warn!("BSC: FWIM retransmission on walsh={walsh_code} failed: {error}");
            }
        }
    }

    pub(crate) fn next_forward_flash_deadline(&self) -> Option<Instant> {
        self.pending_forward_flash
            .values()
            .flatten()
            .map(|entry| entry.deadline)
            .min()
    }

    fn flash_ack_timeout(&self) -> Duration {
        Duration::from_millis(self.config.traffic_retry.ack_timeout_ms)
    }

    fn send_flash_ack(&self, call_id: u64, tag: Tag) {
        let ack = FlashWithInformationAckMessage {
            tag,
            service_option_connection_identifier: None,
        };
        match ack.encode() {
            Ok(payload) => {
                self.a1
                    .send_message(call_id, MessageType::FlashWithInformationAck, payload)
            }
            Err(error) => warn!("BSC: failed to encode Flash with Information Ack: {error}"),
        }
    }
}
