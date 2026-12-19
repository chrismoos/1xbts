//! PCM conference bridge for three-way calling.
//!
//! Each member is decoded from its own vocoder, and each member receives the
//! saturating sum of the other members' PCM, encoded in its own vocoder.

use cdma_voice::{EncodedVoiceFrame, SAMPLES_PER_FRAME, VoiceCodec, VoiceDecoder, VoiceEncoder};

use crate::media_gateway::CallHandle;

type Pcm = [i16; SAMPLES_PER_FRAME];

const SILENCE: Pcm = [0; SAMPLES_PER_FRAME];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MediaEndpoint {
    Circuit(u16),
    Gateway(CallHandle),
}

struct Member {
    endpoint: MediaEndpoint,
    codec: VoiceCodec,
    decoder: VoiceDecoder,
    encoder: VoiceEncoder,
    /// The newest decoded frame since the last mix.
    latest: Option<Pcm>,
}

pub(crate) struct ConferenceBridge {
    members: Vec<Member>,
}

impl std::fmt::Debug for ConferenceBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(
                self.members
                    .iter()
                    .map(|member| (member.endpoint, member.codec)),
            )
            .finish()
    }
}

impl ConferenceBridge {
    pub(crate) fn new(members: &[(MediaEndpoint, VoiceCodec)]) -> Result<Self, String> {
        let members = members
            .iter()
            .map(|&(endpoint, codec)| {
                Ok(Member {
                    endpoint,
                    codec,
                    decoder: VoiceDecoder::new(codec)?,
                    encoder: VoiceEncoder::new(codec)?,
                    latest: None,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self { members })
    }

    pub(crate) fn contains(&self, endpoint: MediaEndpoint) -> bool {
        self.members
            .iter()
            .any(|member| member.endpoint == endpoint)
    }

    pub(crate) fn codec(&self, endpoint: MediaEndpoint) -> Option<VoiceCodec> {
        self.members
            .iter()
            .find(|member| member.endpoint == endpoint)
            .map(|member| member.codec)
    }

    /// One frame from a member, in that member's vocoder with packed payload
    /// bytes.
    pub(crate) fn push(
        &mut self,
        from: MediaEndpoint,
        rate_bps: u32,
        payload: &[u8],
    ) -> Result<(), String> {
        let member = self
            .members
            .iter_mut()
            .find(|member| member.endpoint == from)
            .ok_or_else(|| format!("{from:?} is not a conference member"))?;
        let rate = member
            .codec
            .rate_from_bps(rate_bps)
            .ok_or_else(|| format!("rate {rate_bps} is invalid for {:?}", member.codec))?;
        member.latest = Some(member.decoder.decode(rate, payload)?);
        Ok(())
    }

    /// One output frame per member. A member that sent nothing since the last
    /// mix contributes its decoder's erasure concealment, else silence.
    pub(crate) fn mix(&mut self) -> Vec<(MediaEndpoint, Result<EncodedVoiceFrame, String>)> {
        let inputs: Vec<Pcm> = self
            .members
            .iter_mut()
            .map(|member| {
                member
                    .latest
                    .take()
                    .or_else(|| member.decoder.decode_erasure())
                    .unwrap_or(SILENCE)
            })
            .collect();
        self.members
            .iter_mut()
            .enumerate()
            .map(|(index, member)| {
                let mut sum = SILENCE;
                for (other, pcm) in inputs.iter().enumerate() {
                    if other == index {
                        continue;
                    }
                    for (out, sample) in sum.iter_mut().zip(pcm) {
                        *out = out.saturating_add(*sample);
                    }
                }
                let frame = member
                    .encoder
                    .encode(&sum)
                    .map(|(rate, payload)| EncodedVoiceFrame {
                        rate_bps: member.codec.rate_bps(rate),
                        payload,
                    });
                (member.endpoint, frame)
            })
            .collect()
    }
}

/// What a circuit hears instead of its routed far end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InjectionKind {
    /// The in-band call waiting burst, played over the selected far end.
    CallWaitingTone,
    /// The hold source toward a held mobile.
    Hold,
}

/// Generated frames that replace a circuit's forward voice while they last.
pub(crate) struct Injection {
    pub kind: InjectionKind,
    pub codec: VoiceCodec,
    player: cdma_voice::tone_player::CadenceTonePlayer,
}

impl std::fmt::Debug for Injection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Injection")
            .field("kind", &self.kind)
            .field("codec", &self.codec)
            .finish()
    }
}

const TONE_AMPLITUDE: f32 = 7000.0;
/// 440 Hz for 300 ms, once.
const CALL_WAITING_TONE_HZ: f32 = 440.0;
const CALL_WAITING_TONE_FRAMES: u32 = 15;
/// 480 Hz for 100 ms every 2 s.
const HOLD_TONE_HZ: f32 = 480.0;
const HOLD_TONE_ON_FRAMES: u32 = 5;
const HOLD_TONE_OFF_FRAMES: u32 = 95;

impl Injection {
    pub(crate) fn call_waiting_tone(codec: VoiceCodec) -> Result<Self, String> {
        Ok(Self {
            kind: InjectionKind::CallWaitingTone,
            codec,
            player: cdma_voice::tone_player::CadenceTonePlayer::new(
                codec,
                Some(CALL_WAITING_TONE_HZ),
                TONE_AMPLITUDE,
                CALL_WAITING_TONE_FRAMES,
                0,
                Some(1),
            )?,
        })
    }

    pub(crate) fn hold(
        codec: VoiceCodec,
        source: crate::supplementary::HoldSource,
    ) -> Result<Self, String> {
        let player = match source {
            crate::supplementary::HoldSource::Silence => {
                cdma_voice::tone_player::CadenceTonePlayer::new(codec, None, 0.0, 0, 1, None)?
            }
            crate::supplementary::HoldSource::Tone => {
                cdma_voice::tone_player::CadenceTonePlayer::new(
                    codec,
                    Some(HOLD_TONE_HZ),
                    TONE_AMPLITUDE,
                    HOLD_TONE_ON_FRAMES,
                    HOLD_TONE_OFF_FRAMES,
                    None,
                )?
            }
        };
        Ok(Self {
            kind: InjectionKind::Hold,
            codec,
            player,
        })
    }

    /// The next frame with packed payload bytes, or `None` once it has ended.
    pub(crate) fn next_frame(&mut self) -> Option<EncodedVoiceFrame> {
        let frame = self.player.next_frame()?;
        Some(EncodedVoiceFrame {
            rate_bps: self.codec.rate_bps(frame.rate),
            payload: frame.packet_data(self.codec),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frequency: f32, amplitude: f32, phase: &mut f32) -> Pcm {
        let mut pcm = SILENCE;
        for sample in pcm.iter_mut() {
            *sample = (amplitude * phase.sin()) as i16;
            *phase += 2.0 * std::f32::consts::PI * frequency / 8000.0;
        }
        pcm
    }

    fn energy(pcm: &Pcm) -> f64 {
        pcm.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / pcm.len() as f64
    }

    #[test]
    fn each_member_hears_the_other_two() {
        let a = MediaEndpoint::Circuit(1);
        let b = MediaEndpoint::Circuit(2);
        let c = MediaEndpoint::Gateway(CallHandle(7));
        let codecs = [
            (a, VoiceCodec::EvrcA),
            (b, VoiceCodec::Qcelp13k),
            (c, VoiceCodec::EvrcA),
        ];
        let mut bridge = ConferenceBridge::new(&codecs).unwrap();
        let mut encoders: Vec<VoiceEncoder> = codecs
            .iter()
            .map(|&(_, codec)| VoiceEncoder::new(codec).unwrap())
            .collect();
        let mut listeners: Vec<VoiceDecoder> = codecs
            .iter()
            .map(|&(_, codec)| VoiceDecoder::new(codec).unwrap())
            .collect();
        let mut phase = 0.0;
        let mut heard = [0.0f64; 3];
        for frame in 0..50 {
            let speech = tone(440.0, 8000.0, &mut phase);
            let (rate, payload) = encoders[1].encode(&speech).unwrap();
            bridge
                .push(b, VoiceCodec::Qcelp13k.rate_bps(rate), &payload)
                .unwrap();
            for (index, (endpoint, out)) in bridge.mix().into_iter().enumerate() {
                assert_eq!(endpoint, codecs[index].0);
                let out = out.unwrap();
                let codec = codecs[index].1;
                let pcm = listeners[index]
                    .decode(codec.rate_from_bps(out.rate_bps).unwrap(), &out.payload)
                    .unwrap();
                if frame >= 10 {
                    heard[index] += energy(&pcm);
                }
            }
        }
        assert!(heard[0] > 10.0 * heard[1].max(1.0), "{heard:?}");
        assert!(heard[2] > 10.0 * heard[1].max(1.0), "{heard:?}");
        assert!(bridge.push(MediaEndpoint::Circuit(9), 9600, &[]).is_err());
        assert_eq!(bridge.codec(b), Some(VoiceCodec::Qcelp13k));
    }

    #[test]
    fn call_waiting_burst_ends_and_hold_continues() {
        let mut tone = Injection::call_waiting_tone(VoiceCodec::EvrcA).unwrap();
        let frames = std::iter::from_fn(|| tone.next_frame()).count();
        assert_eq!(frames, CALL_WAITING_TONE_FRAMES as usize);
        for source in [
            crate::supplementary::HoldSource::Silence,
            crate::supplementary::HoldSource::Tone,
        ] {
            let mut hold = Injection::hold(VoiceCodec::Qcelp13k, source).unwrap();
            for _ in 0..200 {
                let frame = hold.next_frame().expect("hold never ends");
                assert!(VoiceCodec::Qcelp13k.rate_from_bps(frame.rate_bps).is_some());
            }
        }
    }
}
