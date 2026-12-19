//! Soft handoff: one voice call on several cells at once.
//!
//! The traffic channel a call was set up on is its primary leg, and every
//! other part of the BSC addresses the call by that leg's cell and Walsh code.
//! Cells added later are extra legs. Forward frames go to every leg with one
//! frame number, and reverse frames from every leg pass through a selector
//! that hands on one frame per frame number as if the primary had received it.

use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cdma_abis::bearer::ReverseFchDcchFrame;
use cdma_common::access::PilotStrengthMeasurementMessage;
use cdma_common::lac::handoff_messages::{
    ActiveSetPilot, HandoffDirectionKind, HandoffDirectionMessage, NLUM_MAX_NEIGHBORS,
    NeighborListUpdateMessage, UHDM_MAX_PILOTS,
};
use cdma_common::lac::message_types::MessageId;
use cdma_common::traffic::FPC_SUBCHAN_GAIN;
use log::{info, warn};

use crate::abis_edge::HandoffLegRequest;
use crate::addressing::format_ms_address;

use super::{AccessCellId, Bsc};

/// The Frame Sequence Number counts CDMA System Time in 20 ms frames modulo
/// 16 (A.S0015-A §4.2.14 forward, §4.2.15 reverse).
pub(crate) const FRAME_SEQUENCE_MODULUS: u64 = 16;
const PILOT_PN_CHIPS: i32 = 64;
const PILOT_PN_COUNT: i32 = 512;
const CHIP_RATE_HZ: u64 = 1_228_800;
/// One-way delays on Abis are in units of 100 ns.
const DELAY_UNITS_PER_SECOND: u64 = 10_000_000;
/// A frame that failed its quality check waits this long for the same frame
/// from another leg.
const SELECTION_HOLD: Duration = Duration::from_millis(15);
/// A leg is delivering frames when its last good frame is this recent.
const LEG_RECENT_GOOD: Duration = Duration::from_millis(100);
/// Half the Frame Sequence Number cycle. A number delivered longer ago than
/// this belongs to an earlier cycle.
const DELIVERED_MEMORY: Duration = Duration::from_millis(160);
/// A pilot dropped because its cell never decoded the mobile is not added
/// again for this long, so a cell that hears the pilot report but not the
/// mobile is not added and dropped in a loop.
const READD_BACKOFF: Duration = Duration::from_secs(10);
/// A mobile reports a candidate pilot once and repeats it only when its
/// strength changes (C.S0005 2.6.6.2.5.2), so the BSC acts on a report up to
/// this old when the reported cell becomes available later.
const REPORT_REUSE: Duration = Duration::from_secs(8);
/// Noise passes the eighth-rate frame check about once a second, so one good
/// frame does not prove a leg hears the mobile. A leg's good frames take
/// priority once this many more good than bad frames arrived in a row.
const LEG_TRUST_THRESHOLD: u8 = 3;
const LEG_TRUST_MAX: u8 = 10;
const HANDOFF_HISTORY_LIMIT: usize = 64;

/// Running count of a leg's good frames less its bad ones.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LegTrust {
    score: u8,
    trusted_at: Option<Instant>,
}

impl LegTrust {
    /// Records a frame and returns whether a good frame from this leg takes
    /// priority.
    fn record(&mut self, good: bool, now: Instant) -> bool {
        self.score = if good {
            (self.score + 1).min(LEG_TRUST_MAX)
        } else {
            self.score.saturating_sub(1)
        };
        let trusted = self.score >= LEG_TRUST_THRESHOLD;
        if trusted && good {
            self.trusted_at = Some(now);
        }
        trusted
    }

    fn recent(&self, now: Instant) -> bool {
        self.trusted_at
            .is_some_and(|at| now.duration_since(at) < LEG_RECENT_GOOD)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegState {
    /// Allocated and transmitting. The mobile has not confirmed the Active
    /// Set that includes it.
    Adding,
    Active,
    /// A Handoff Direction Message that removes it is outstanding.
    Dropping,
}

#[derive(Debug, Clone)]
pub(crate) struct HandoffLeg {
    pub(crate) cell: AccessCellId,
    pub(crate) walsh_code: u8,
    /// Pilot PN offset in units of 64 chips.
    pub(crate) pilot_pn: u16,
    pub(crate) state: LegState,
    pub(crate) since: Instant,
    pub(crate) trust: LegTrust,
    pub(crate) good_frames: u64,
    pub(crate) bad_frames: u64,
    pub(crate) used_frames: u64,
    /// The BTS asked to release it.
    pub(crate) lost: bool,
    /// One-way delay from this cell, in units of 100 ns.
    pub(crate) one_way_delay_100ns: u16,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingDirection {
    pub(crate) message: HandoffDirectionMessage,
    pub(crate) sent_at: Instant,
    pub(crate) attempts: u8,
    pub(crate) drops_primary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegRemovalReason {
    /// The mobile stopped keeping its pilot.
    Dropped,
    /// The mobile never confirmed an Active Set that included it.
    NotConfirmed,
    /// The cell never decoded the mobile.
    NeverHeard,
    /// The cell's BTS released the channel.
    Lost,
    CellDetached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffHistoryEvent {
    LegAdded {
        cell: AccessCellId,
        pilot_pn: u16,
        walsh_code: u8,
    },
    ActiveSetConfirmed {
        pilot_pns: Vec<u16>,
    },
    LegRemoved {
        cell: AccessCellId,
        pilot_pn: u16,
        walsh_code: u8,
        reason: LegRemovalReason,
    },
    CallMoved {
        from_cell: AccessCellId,
        from_walsh_code: u8,
        to_cell: AccessCellId,
        to_pilot_pn: u16,
        to_walsh_code: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffHistoryEntry {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub event: HandoffHistoryEvent,
}

fn removal_reason(leg: &HandoffLeg) -> LegRemovalReason {
    if leg.lost {
        LegRemovalReason::Lost
    } else if leg.trust.trusted_at.is_none() {
        LegRemovalReason::NeverHeard
    } else {
        LegRemovalReason::Dropped
    }
}

fn record_detached_legs(handoff: &mut HandoffState, cell: AccessCellId) {
    let removed: Vec<HandoffHistoryEvent> = handoff
        .legs
        .iter()
        .filter(|leg| leg.cell == cell)
        .map(|leg| removed_event(leg, LegRemovalReason::CellDetached))
        .collect();
    for event in removed {
        handoff.record(event);
    }
}

fn removed_event(leg: &HandoffLeg, reason: LegRemovalReason) -> HandoffHistoryEvent {
    HandoffHistoryEvent::LegRemoved {
        cell: leg.cell,
        pilot_pn: leg.pilot_pn,
        walsh_code: leg.walsh_code,
        reason,
    }
}

#[derive(Default)]
pub(crate) struct HandoffState {
    /// Legs other than the primary.
    pub(crate) legs: Vec<HandoffLeg>,
    pub(crate) pending: Option<PendingDirection>,
    next_hdm_seq: u8,
    next_traffic_frame: u64,
    next_signaling_frame: u64,
    pub(crate) selector: FrameSelector,
    primary_trust: LegTrust,
    pub(crate) primary_good_frames: u64,
    pub(crate) primary_bad_frames: u64,
    pub(crate) primary_used_frames: u64,
    pub(crate) last_reverse_msg_seq: Option<u8>,
    /// A pilot report that arrived while a direction was outstanding.
    deferred_report: Option<PilotStrengthMeasurementMessage>,
    /// The last pilot report, kept so a pilot whose cell was not available
    /// when it arrived is still added once the cell is.
    last_report: Option<(PilotStrengthMeasurementMessage, Instant)>,
    rejected_pilots: Vec<(u16, Instant)>,
    /// One-way delay from the primary cell, in units of 100 ns. Unset until
    /// the call moves, while the access probe measurement still applies.
    pub(crate) primary_delay_100ns: Option<u16>,
    /// What happened to the call's cells, oldest first.
    pub(crate) history: VecDeque<HandoffHistoryEntry>,
}

impl HandoffState {
    pub(crate) fn record(&mut self, event: HandoffHistoryEvent) {
        if self.history.len() == HANDOFF_HISTORY_LIMIT {
            self.history.pop_front();
        }
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        self.history.push_back(HandoffHistoryEntry { at_ms, event });
    }

    pub(crate) fn in_soft_handoff(&self) -> bool {
        !self.legs.is_empty()
    }

    /// Frame Sequence Number for the next traffic frame. Traffic frames get
    /// consecutive numbers, so two that arrive within one frame still go out
    /// in consecutive frames.
    pub(crate) fn stamp_traffic(&mut self, now_frame: u64, lead_frames: u64) -> u8 {
        next_stamp(&mut self.next_traffic_frame, now_frame, lead_frames)
    }

    /// Frame Sequence Number for the next signaling frame. Frames of one
    /// message get consecutive numbers.
    pub(crate) fn stamp_signaling(&mut self, now_frame: u64, lead_frames: u64) -> u8 {
        next_stamp(&mut self.next_signaling_frame, now_frame, lead_frames)
    }

    pub(crate) fn adopt_primary_counters(&mut self, leg: &HandoffLeg) {
        self.primary_trust = leg.trust;
        self.primary_good_frames = leg.good_frames;
        self.primary_bad_frames = leg.bad_frames;
        self.primary_used_frames = leg.used_frames;
    }

    fn credit_used_frames(&mut self, primary: RadioLeg) {
        for source in self.selector.take_used() {
            if source == primary {
                self.primary_used_frames += 1;
            } else if let Some(leg) = self
                .legs
                .iter_mut()
                .find(|leg| leg.cell == source.cell && leg.walsh_code == source.walsh_code)
            {
                leg.used_frames += 1;
            }
        }
    }

    fn take_hdm_seq(&mut self) -> u8 {
        const HDM_SEQ_MODULUS: u8 = 4;
        let seq = self.next_hdm_seq;
        self.next_hdm_seq = (seq + 1) % HDM_SEQ_MODULUS;
        seq
    }

    fn pilot_rejected(&mut self, pilot_pn: u16, now: Instant) -> bool {
        self.rejected_pilots.retain(|(_, until)| *until > now);
        self.rejected_pilots.iter().any(|(pn, _)| *pn == pilot_pn)
    }
}

fn now_chip() -> u64 {
    cdma_common::time::chips_since_epoch(
        cdma_common::time::system_time_now(),
        cdma_common::consts::SR1_CHIP_RATE_HZ,
    )
}

/// CDMA System Time in 20 ms frames, from the host clock.
/// A BTS holds a stamped frame for at most this many frames and treats a stamp
/// farther ahead as late, so a burst that would stamp past it starts again at
/// the lead.
const MAX_FRAMES_STAMPED_AHEAD: u64 = 7;

/// Stamps the frame after the last one stamped, or `lead` frames ahead of
/// `now_frame` when that is later.
fn next_stamp(next_frame: &mut u64, now_frame: u64, lead: u64) -> u8 {
    let earliest = now_frame + lead;
    let mut frame = (*next_frame).max(earliest);
    if frame > now_frame + MAX_FRAMES_STAMPED_AHEAD {
        frame = earliest;
    }
    *next_frame = frame + 1;
    (frame % FRAME_SEQUENCE_MODULUS) as u8
}

pub(crate) fn forward_frame_now() -> u64 {
    cdma_common::time::system_time_20ms_frames(cdma_common::time::system_time_now())
}

/// Frame Sequence Number `lead_frames` ahead of now, for a frame of no call
/// the BSC tracks.
pub(crate) fn lead_frame_sequence_number(lead_frames: u64) -> u8 {
    ((forward_frame_now() + lead_frames) % FRAME_SEQUENCE_MODULUS) as u8
}

struct HeldFrame {
    fsn: u8,
    source: RadioLeg,
    frame: ReverseFchDcchFrame,
    tx_frame_number: u32,
    since: Instant,
    copies: usize,
}

/// Picks one reverse frame per Frame Sequence Number from the legs of a call:
/// the first that passed its quality check, or a failed one when no leg
/// delivers a good one in time.
#[derive(Default)]
pub(crate) struct FrameSelector {
    delivered: [Option<Instant>; FRAME_SEQUENCE_MODULUS as usize],
    held: Vec<HeldFrame>,
    pub(crate) handed_on: u64,
    used: Vec<RadioLeg>,
}

pub(crate) type SelectedFrame = (ReverseFchDcchFrame, u32);

impl FrameSelector {
    /// Offers a frame from one leg. `preferred` is set for a good frame from
    /// a leg that has been delivering good frames, and `other_live_legs`
    /// counts the other such legs. Returns the frames to hand on, oldest
    /// first.
    #[cfg(test)]
    pub(crate) fn offer(
        &mut self,
        frame: ReverseFchDcchFrame,
        tx_frame_number: u32,
        preferred: bool,
        other_live_legs: usize,
        now: Instant,
    ) -> Vec<SelectedFrame> {
        let source = RadioLeg {
            cell: AccessCellId { cell: 0, sector: 0 },
            walsh_code: 0,
        };
        self.offer_from(
            source,
            frame,
            tx_frame_number,
            preferred,
            other_live_legs,
            now,
        )
    }

    pub(crate) fn offer_from(
        &mut self,
        source: RadioLeg,
        frame: ReverseFchDcchFrame,
        tx_frame_number: u32,
        preferred: bool,
        other_live_legs: usize,
        now: Instant,
    ) -> Vec<SelectedFrame> {
        let mut out = self.release_expired(now);
        let before = out.len();
        self.select(
            source,
            frame,
            tx_frame_number,
            preferred,
            other_live_legs,
            now,
            &mut out,
        );
        self.handed_on += (out.len() - before) as u64;
        out
    }

    pub(crate) fn take_used(&mut self) -> Vec<RadioLeg> {
        std::mem::take(&mut self.used)
    }

    fn select(
        &mut self,
        source: RadioLeg,
        frame: ReverseFchDcchFrame,
        tx_frame_number: u32,
        preferred: bool,
        other_live_legs: usize,
        now: Instant,
        out: &mut Vec<SelectedFrame>,
    ) {
        let fsn = frame.fsn % FRAME_SEQUENCE_MODULUS as u8;
        if self.delivered[usize::from(fsn)]
            .is_some_and(|at| now.duration_since(at) < DELIVERED_MEMORY)
        {
            return;
        }
        if preferred {
            self.held.retain(|held| held.fsn != fsn);
            self.flush_held(now, out);
            self.delivered[usize::from(fsn)] = Some(now);
            self.used.push(source);
            out.push((frame, tx_frame_number));
            return;
        }
        if let Some(held) = self.held.iter_mut().find(|held| held.fsn == fsn) {
            // A good frame from an unproven leg still beats a failed one.
            if frame.fqi && !held.frame.fqi {
                held.source = source;
                held.frame = frame;
                held.tx_frame_number = tx_frame_number;
            }
            held.copies += 1;
            if held.copies > other_live_legs {
                self.flush_held(now, out);
            }
            return;
        }
        // Frames are handed on in order, so a frame for a new number sends
        // the held ones on first.
        self.flush_held(now, out);
        if other_live_legs == 0 {
            self.delivered[usize::from(fsn)] = Some(now);
            self.used.push(source);
            out.push((frame, tx_frame_number));
        } else {
            self.held.push(HeldFrame {
                fsn,
                source,
                frame,
                tx_frame_number,
                since: now,
                copies: 1,
            });
        }
    }

    pub(crate) fn release_expired(&mut self, now: Instant) -> Vec<SelectedFrame> {
        let mut out = Vec::new();
        if self
            .held
            .iter()
            .any(|held| now.duration_since(held.since) >= SELECTION_HOLD)
        {
            self.flush_held(now, &mut out);
        }
        self.handed_on += out.len() as u64;
        out
    }

    fn flush_held(&mut self, now: Instant, out: &mut Vec<SelectedFrame>) {
        for held in self.held.drain(..) {
            self.delivered[usize::from(held.fsn)] = Some(now);
            self.used.push(held.source);
            out.push((held.frame, held.tx_frame_number));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReportedPilot {
    pilot_pn: u16,
    /// Arrival of this pilot after the reference pilot, in chips.
    offset_chips: i32,
    /// In units of -0.5 dB Ec/Io. Smaller is stronger.
    strength: u8,
    keep: bool,
}

/// Splits a pilot PN phase into the nearest pilot PN offset and the chips the
/// pilot arrived after it (C.S0005 2.6.6.2.4).
pub(crate) fn split_pn_phase(pn_phase: u16) -> (u16, i32) {
    let phase = i32::from(pn_phase);
    let pilot = (phase + PILOT_PN_CHIPS / 2).div_euclid(PILOT_PN_CHIPS);
    let offset = phase - pilot * PILOT_PN_CHIPS;
    (pilot.rem_euclid(PILOT_PN_COUNT) as u16, offset)
}

fn reported_pilots(report: &PilotStrengthMeasurementMessage) -> Vec<ReportedPilot> {
    let mut pilots = vec![ReportedPilot {
        pilot_pn: report.ref_pn,
        offset_chips: 0,
        strength: report.pilot_strength,
        keep: report.keep,
    }];
    for pilot in &report.pilots {
        let (pilot_pn, offset_chips) = split_pn_phase(pilot.pilot_pn_phase);
        pilots.push(ReportedPilot {
            pilot_pn,
            offset_chips,
            strength: pilot.pilot_strength,
            keep: pilot.keep,
        });
    }
    pilots
}

fn chips_to_delay_100ns(chips: i32) -> i64 {
    i64::from(chips) * DELAY_UNITS_PER_SECOND as i64 / CHIP_RATE_HZ as i64
}

/// The one-way delay from the target cell. The mobile reports the target
/// pilot's phase against its own time reference, which lags the serving
/// cell by the serving one-way delay (C.S0005 2.6.6.2.4).
fn target_delay_100ns(serving_100ns: u16, offset_chips: i32) -> u16 {
    (i64::from(serving_100ns) + chips_to_delay_100ns(offset_chips)).clamp(0, i64::from(u16::MAX))
        as u16
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ActiveSetChange {
    add: Vec<ReportedPilot>,
    drop: Vec<u16>,
}

/// Decides the Active Set change for a pilot report. `members` are the pilots
/// in the Active Set now and `candidates` the pilots of cells that can take
/// the call. When the Active Set is full, a candidate at least `t_comp`
/// (0.5 dB units) stronger than the weakest member replaces it. `None` leaves
/// a full Active Set unchanged.
fn plan_active_set(
    members: &[u16],
    candidates: &[u16],
    reported: &[ReportedPilot],
    max_active_set: usize,
    t_comp: Option<u8>,
) -> ActiveSetChange {
    let mut drop: Vec<u16> = reported
        .iter()
        .filter(|pilot| !pilot.keep && members.contains(&pilot.pilot_pn))
        .map(|pilot| pilot.pilot_pn)
        .collect();
    let mut add: Vec<ReportedPilot> = reported
        .iter()
        .filter(|pilot| {
            pilot.keep && !members.contains(&pilot.pilot_pn) && candidates.contains(&pilot.pilot_pn)
        })
        .copied()
        .collect();
    add.sort_by_key(|pilot| pilot.strength);
    add.dedup_by_key(|pilot| pilot.pilot_pn);
    let remaining = members.len() - drop.len();
    let excess = add.split_off(max_active_set.saturating_sub(remaining).min(add.len()));
    if let Some(t_comp) = t_comp {
        for candidate in excess {
            let weakest = reported
                .iter()
                .filter(|pilot| {
                    members.contains(&pilot.pilot_pn) && !drop.contains(&pilot.pilot_pn)
                })
                .max_by_key(|pilot| pilot.strength);
            let Some(weakest) = weakest else { break };
            let margin = weakest.strength.saturating_sub(candidate.strength);
            if margin == 0 || margin < t_comp {
                break;
            }
            drop.push(weakest.pilot_pn);
            add.push(candidate);
        }
    }
    if remaining == 0 && add.is_empty() {
        // The call keeps its strongest member when the mobile would drop
        // every pilot and no other cell can take it.
        let strongest = reported
            .iter()
            .filter(|pilot| drop.contains(&pilot.pilot_pn))
            .min_by_key(|pilot| pilot.strength)
            .map(|pilot| pilot.pilot_pn);
        drop.retain(|pn| Some(*pn) != strongest);
    }
    ActiveSetChange { add, drop }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RadioLeg {
    pub(crate) cell: AccessCellId,
    pub(crate) walsh_code: u8,
}

struct CallSnapshot {
    addr: cdma_common::lac::paging_messages::MsAddress,
    esn: u32,
    for_rc: u8,
    rev_rc: u8,
    service_option: u16,
    privacy: Option<std::sync::Arc<cdma_common::phy::long_code_privacy::LongCodePrivacy>>,
    private_active: bool,
    /// A long code transition is requested or not yet reached.
    privacy_changing: bool,
    p_rev_in_use: u8,
    gating: bool,
    /// A voice call, whether or not service negotiation has finished.
    voice: bool,
    eligible: bool,
    primary_pn: u16,
    /// One-way delay from the primary cell, in units of 100 ns.
    primary_delay_100ns: u16,
    legs: Vec<HandoffLeg>,
    pending: bool,
}

impl Bsc {
    fn soft_handoff_config(&self) -> &crate::config::SoftHandoffConfig {
        &self.config.traffic_assignment.soft_handoff
    }

    pub(crate) fn forward_lead_frames(&self) -> u64 {
        u64::from(self.soft_handoff_config().forward_lead_frames)
    }

    fn call_snapshot(&self, cell: AccessCellId, walsh_code: u8) -> Option<CallSnapshot> {
        let ms = self.mobiles.get_by_walsh(cell, walsh_code)?;
        let tc = ms.find_traffic_channel_by_walsh(walsh_code)?;
        let params = self.params_for_cell(cell);
        let voice = tc.packet_session_id.is_none()
            && super::traffic_forward::voice_service_option_for_channel(tc).is_some();
        let eligible = voice
            && matches!(
                tc.channel_state,
                super::ChannelState::Active
                    | super::ChannelState::VoiceAlerting { .. }
                    | super::ChannelState::VoiceConnected { .. }
            );
        Some(CallSnapshot {
            addr: ms.fwd_address.clone(),
            esn: ms.esn.unwrap_or(0),
            for_rc: tc.for_rc,
            rev_rc: tc.rev_rc,
            service_option: super::traffic_forward::voice_service_option_for_channel(tc)
                .unwrap_or(tc.service_option),
            privacy: tc.long_code_privacy.clone(),
            private_active: tc
                .long_code_privacy
                .as_ref()
                .is_some_and(|privacy| privacy.is_private_at(now_chip())),
            privacy_changing: tc
                .long_code_privacy
                .as_ref()
                .is_some_and(|privacy| privacy.status_at(now_chip()) == "pending"),
            p_rev_in_use: params.overhead.p_rev.min(ms.mob_p_rev),
            gating: super::traffic_assignment::reverse_fch_gating_enabled(
                self.config.traffic_assignment.rev_fch_gating_mode,
                ms.rev_fch_gating_req,
                tc.rev_rc,
            ),
            voice,
            eligible,
            primary_pn: params.pilot_offset as u16,
            primary_delay_100ns: tc.handoff.primary_delay_100ns.unwrap_or_else(|| {
                ms.access_delay
                    .as_ref()
                    .filter(|reading| reading.cell == cell)
                    .map_or(0, |reading| reading.one_way_delay_100ns)
            }),
            legs: tc.handoff.legs.clone(),
            pending: tc.handoff.pending.is_some(),
        })
    }

    /// Cells that can take a leg of a call served by `cell`: in service, on
    /// the same carrier, with an Abis link. Returns each with its pilot PN.
    fn handoff_candidates(&self, cell: AccessCellId) -> Vec<(AccessCellId, u16)> {
        let serving = self.params_for_cell(cell);
        self.config
            .bts
            .in_service()
            .iter()
            .filter(|entry| entry.cell() != cell && entry.control().is_some())
            .filter_map(|entry| {
                let params = entry.params();
                (params.tx_center_frequency_hz == serving.tx_center_frequency_hz)
                    .then_some((entry.cell(), params.pilot_offset as u16))
            })
            .collect()
    }

    pub(crate) fn cell_for_pilot(&self, pilot_pn: u16) -> Option<AccessCellId> {
        self.config
            .bts
            .in_service()
            .iter()
            .find(|entry| entry.params().pilot_offset as u16 == pilot_pn)
            .map(|entry| entry.cell())
    }

    pub(crate) fn forward_legs(&self, cell: AccessCellId, walsh_code: u8) -> Vec<RadioLeg> {
        let mut legs = vec![RadioLeg { cell, walsh_code }];
        if let Some(tc) = self.mobiles.get_traffic_channel(cell, walsh_code) {
            legs.extend(tc.handoff.legs.iter().map(|leg| RadioLeg {
                cell: leg.cell,
                walsh_code: leg.walsh_code,
            }));
        }
        legs
    }

    /// Runs a reverse frame from any leg through the call's selector.
    /// Returns the primary leg and the frames to process as received on it,
    /// or `None` when the frame belongs to no call.
    pub(crate) fn select_reverse_frame(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        frame: &ReverseFchDcchFrame,
        tx_frame_number: u32,
    ) -> Option<(RadioLeg, Vec<SelectedFrame>)> {
        let primary = self.mobiles.primary_leg(cell, walsh_code)?;
        let from_primary = primary.cell == cell && primary.walsh_code == walsh_code;
        let now = Instant::now();
        let is_null = frame.frame_content == cdma_abis::bearer::REVERSE_FRAME_CONTENT_NULL;
        let selected = self
            .mobiles
            .update_tc(primary.cell, primary.walsh_code, |_, tc| {
                let handoff = &mut tc.handoff;
                if !handoff.in_soft_handoff() {
                    return vec![(frame.clone(), tx_frame_number)];
                }
                if is_null {
                    // Only the primary's acquisition report means anything to
                    // the call. An added leg joins a call already in traffic.
                    return if from_primary {
                        vec![(frame.clone(), tx_frame_number)]
                    } else {
                        Vec::new()
                    };
                }
                let mut other_live = handoff
                    .legs
                    .iter()
                    .filter(|leg| !(leg.cell == cell && leg.walsh_code == walsh_code))
                    .filter(|leg| leg.trust.recent(now))
                    .count();
                if !from_primary && handoff.primary_trust.recent(now) {
                    other_live += 1;
                }
                let trusted = if from_primary {
                    if frame.fqi {
                        handoff.primary_good_frames += 1;
                    } else {
                        handoff.primary_bad_frames += 1;
                    }
                    handoff.primary_trust.record(frame.fqi, now)
                } else if let Some(leg) = handoff
                    .legs
                    .iter_mut()
                    .find(|leg| leg.cell == cell && leg.walsh_code == walsh_code)
                {
                    if frame.fqi {
                        leg.good_frames += 1;
                    } else {
                        leg.bad_frames += 1;
                    }
                    leg.trust.record(frame.fqi, now)
                } else {
                    false
                };
                let selected = handoff.selector.offer_from(
                    RadioLeg { cell, walsh_code },
                    frame.clone(),
                    tx_frame_number,
                    frame.fqi && trusted,
                    other_live,
                    now,
                );
                handoff.credit_used_frames(primary);
                selected
            })?;
        Some((primary, selected))
    }

    pub(crate) fn expired_held_reverse_frames(&mut self) -> Vec<(RadioLeg, Vec<SelectedFrame>)> {
        let now = Instant::now();
        self.mobiles.for_each_handoff(|primary, handoff| {
            let frames = handoff.selector.release_expired(now);
            handoff.credit_used_frames(primary);
            (!frames.is_empty()).then_some((primary, frames))
        })
    }

    pub(crate) async fn handle_pilot_strength_measurement(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        report: &PilotStrengthMeasurementMessage,
    ) {
        let max_active_set =
            usize::from(self.soft_handoff_config().max_active_set).min(UHDM_MAX_PILOTS);
        if max_active_set < 2 {
            return;
        }
        let Some(call) = self.call_snapshot(cell, walsh_code) else {
            return;
        };
        let now = Instant::now();
        if !call.eligible {
            if call.voice {
                // The mobile repeats a report only when a pilot crosses a
                // threshold (C.S0005 2.6.6.2.5.2), so one sent during call
                // setup is kept and used once the call is up.
                self.mobiles.update_tc(cell, walsh_code, |_, tc| {
                    tc.handoff.last_report = Some((report.clone(), now));
                });
            }
            return;
        }
        if call.gating {
            info!(
                "BSC: soft handoff skipped on walsh={}: reverse FCH gating is active",
                walsh_code
            );
            return;
        }
        self.mobiles.update_tc(cell, walsh_code, |_, tc| {
            tc.handoff.last_report = Some((report.clone(), now));
        });
        if call.pending {
            self.mobiles.update_tc(cell, walsh_code, |_, tc| {
                tc.handoff.deferred_report = Some(report.clone());
            });
            return;
        }
        if call.privacy_changing {
            // An added cell starts on the long code in use, so it waits until
            // the transition has taken effect, then the stored report is used.
            info!(
                "BSC: soft handoff deferred on walsh={}: long code transition in progress",
                walsh_code
            );
            return;
        }
        let reported = reported_pilots(report);
        let (members, candidates, change) =
            self.plan_for_report(cell, walsh_code, &call, &reported, max_active_set, now);
        if change.add.is_empty() && change.drop.is_empty() {
            let unknown: Vec<u16> = reported
                .iter()
                .filter(|pilot| pilot.keep && !members.contains(&pilot.pilot_pn))
                .map(|pilot| pilot.pilot_pn)
                .filter(|pn| !candidates.iter().any(|(_, candidate)| candidate == pn))
                .collect();
            if !unknown.is_empty() {
                info!(
                    "BSC: pilot report on walsh={} includes PN {:?}, which no in-service cell on this carrier uses",
                    walsh_code, unknown
                );
            }
            return;
        }
        info!(
            "BSC: pilot report on walsh={} for {}: active={:?} add={:?} drop={:?}",
            walsh_code,
            format_ms_address(&call.addr),
            members,
            change
                .add
                .iter()
                .map(|pilot| pilot.pilot_pn)
                .collect::<Vec<_>>(),
            change.drop,
        );

        let mut added = false;
        for pilot in &change.add {
            let Some((target_cell, _)) = candidates.iter().find(|(_, pn)| *pn == pilot.pilot_pn)
            else {
                continue;
            };
            if self
                .add_handoff_leg(cell, walsh_code, &call, *target_cell, *pilot)
                .await
            {
                added = true;
            }
        }
        if !added && change.drop.is_empty() {
            return;
        }
        self.direct_active_set(cell, walsh_code, &change.drop);
    }

    fn plan_for_report(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        call: &CallSnapshot,
        reported: &[ReportedPilot],
        max_active_set: usize,
        now: Instant,
    ) -> (Vec<u16>, Vec<(AccessCellId, u16)>, ActiveSetChange) {
        let mut members = vec![call.primary_pn];
        members.extend(
            call.legs
                .iter()
                .filter(|leg| leg.state != LegState::Dropping)
                .map(|leg| leg.pilot_pn),
        );
        let candidates = self.handoff_candidates(cell);
        let candidate_pns: Vec<u16> = self
            .mobiles
            .update_tc(cell, walsh_code, |_, tc| {
                candidates
                    .iter()
                    .map(|(_, pn)| *pn)
                    .filter(|pn| !tc.handoff.pilot_rejected(*pn, now))
                    .collect()
            })
            .unwrap_or_default();
        let t_comp = self.params_for_cell(cell).t_comp;
        let change = plan_active_set(&members, &candidate_pns, reported, max_active_set, t_comp);
        (members, candidates, change)
    }

    /// Acts again on a recent pilot report whose pilot now has a cell that
    /// can take the call, as when that cell attached after the report.
    async fn reuse_recent_reports(&mut self) {
        let max_active_set =
            usize::from(self.soft_handoff_config().max_active_set).min(UHDM_MAX_PILOTS);
        if max_active_set < 2 {
            return;
        }
        let now = Instant::now();
        let recent = self.mobiles.for_each_handoff(|primary, handoff| {
            if handoff.pending.is_some() {
                return None;
            }
            let (report, at) = handoff.last_report.as_ref()?;
            if now.duration_since(*at) >= REPORT_REUSE {
                handoff.last_report = None;
                return None;
            }
            Some((primary, report.clone()))
        });
        for (primary, report) in recent {
            let Some(call) = self.call_snapshot(primary.cell, primary.walsh_code) else {
                continue;
            };
            if !call.eligible || call.gating || call.privacy_changing {
                continue;
            }
            let reported = reported_pilots(&report);
            let (_, _, change) = self.plan_for_report(
                primary.cell,
                primary.walsh_code,
                &call,
                &reported,
                max_active_set,
                now,
            );
            if change.add.is_empty() {
                continue;
            }
            info!(
                "BSC: acting on the stored pilot report for walsh={}",
                primary.walsh_code
            );
            Box::pin(self.handle_pilot_strength_measurement(
                primary.cell,
                primary.walsh_code,
                &report,
            ))
            .await;
            // A report is used again once, so a stale one cannot add a cell
            // repeatedly.
            self.mobiles
                .update_tc(primary.cell, primary.walsh_code, |_, tc| {
                    tc.handoff.last_report = None;
                });
        }
    }

    async fn add_handoff_leg(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        call: &CallSnapshot,
        target_cell: AccessCellId,
        pilot: ReportedPilot,
    ) -> bool {
        const FIRST_CDMA2000_RC: u8 = 3;
        if call.for_rc < FIRST_CDMA2000_RC
            && cdma_common::lac::paging_messages::service_option_default_rc(call.service_option)
                != Some(call.for_rc)
        {
            // An IS-95 channel type on Abis implies the radio configuration
            // of the service option's rate set.
            warn!(
                "BSC: soft handoff skipped on walsh={}: SO {} on RC{} has no Abis channel type",
                walsh_code, call.service_option, call.for_rc
            );
            return false;
        }
        let Some(client) = self.client_for_cell(target_cell) else {
            return false;
        };
        let request = HandoffLegRequest {
            esn: call.esn,
            for_rc: call.for_rc,
            rev_rc: call.rev_rc,
            service_option: Some(call.service_option),
            privacy: call.privacy.clone(),
            private_active: call.private_active,
            serving_delay_100ns: call.primary_delay_100ns,
            target_delay_100ns: target_delay_100ns(call.primary_delay_100ns, pilot.offset_chips),
        };
        let Some(handle) = client.allocate_handoff_leg(request).await else {
            warn!(
                "BSC: cell {:?} could not take a soft handoff leg for {}",
                target_cell,
                format_ms_address(&call.addr)
            );
            let retry_at = Instant::now() + READD_BACKOFF;
            self.mobiles.update_tc(cell, walsh_code, |_, tc| {
                tc.handoff.rejected_pilots.push((pilot.pilot_pn, retry_at));
            });
            return false;
        };
        let stored = self.mobiles.update_tc(cell, walsh_code, |_, tc| {
            tc.handoff.legs.push(HandoffLeg {
                cell: target_cell,
                walsh_code: handle.walsh_code,
                pilot_pn: pilot.pilot_pn,
                state: LegState::Adding,
                since: Instant::now(),
                trust: LegTrust::default(),
                good_frames: 0,
                bad_frames: 0,
                used_frames: 0,
                lost: false,
                one_way_delay_100ns: target_delay_100ns(
                    call.primary_delay_100ns,
                    pilot.offset_chips,
                ),
            });
            tc.handoff.record(HandoffHistoryEvent::LegAdded {
                cell: target_cell,
                pilot_pn: pilot.pilot_pn,
                walsh_code: handle.walsh_code,
            });
        });
        if stored.is_none() {
            // The call ended while the cell was allocating.
            client.deallocate_traffic(handle.walsh_code).await;
            return false;
        }
        info!(
            "BSC: soft handoff leg added for {}: cell {:?} pilot_pn={} walsh={} offset={} chips serving_delay={}x100ns target_delay={}x100ns",
            format_ms_address(&call.addr),
            target_cell,
            pilot.pilot_pn,
            handle.walsh_code,
            pilot.offset_chips,
            call.primary_delay_100ns,
            target_delay_100ns(call.primary_delay_100ns, pilot.offset_chips),
        );
        true
    }

    /// Sends a Handoff Direction Message for the call's legs minus the
    /// pilots in `drop`, and waits for the Handoff Completion Message.
    fn direct_active_set(&mut self, cell: AccessCellId, walsh_code: u8, drop: &[u16]) {
        let Some(call) = self.call_snapshot(cell, walsh_code) else {
            return;
        };
        let drops_primary = drop.contains(&call.primary_pn);
        let mut pilots = Vec::new();
        if !drops_primary {
            pilots.push(ActiveSetPilot {
                pilot_pn: call.primary_pn,
                pwr_comb_ind: false,
                code_chan: u16::from(walsh_code),
            });
        }
        for leg in &call.legs {
            if leg.state == LegState::Dropping || drop.contains(&leg.pilot_pn) {
                continue;
            }
            pilots.push(ActiveSetPilot {
                pilot_pn: leg.pilot_pn,
                pwr_comb_ind: false,
                code_chan: u16::from(leg.walsh_code),
            });
        }
        if pilots.is_empty() {
            return;
        }
        let Some(hdm_seq) = self.mobiles.update_tc(cell, walsh_code, |_, tc| {
            for leg in &mut tc.handoff.legs {
                if drop.contains(&leg.pilot_pn) && leg.state != LegState::Dropping {
                    leg.state = LegState::Dropping;
                    leg.since = Instant::now();
                }
            }
            tc.handoff.take_hdm_seq()
        }) else {
            return;
        };
        let message = HandoffDirectionMessage {
            kind: HandoffDirectionKind::for_p_rev_in_use(call.p_rev_in_use),
            action_time: None,
            hdm_seq,
            pilots,
            fpc_subchan_gain: FPC_SUBCHAN_GAIN,
            rev_fch_gating_mode: false,
            p_rev_in_use: call.p_rev_in_use,
        };
        if self.send_handoff_direction(cell, walsh_code, &message) {
            self.mobiles.update_tc(cell, walsh_code, |_, tc| {
                tc.handoff.pending = Some(PendingDirection {
                    message,
                    sent_at: Instant::now(),
                    attempts: 1,
                    drops_primary,
                });
            });
        }
    }

    fn send_handoff_direction(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        message: &HandoffDirectionMessage,
    ) -> bool {
        let sdu = match message.to_ftch_sdu() {
            Ok(sdu) => sdu,
            Err(error) => {
                warn!("BSC: Handoff Direction Message not encoded: {error}");
                return false;
            }
        };
        let msg_id = match message.kind {
            HandoffDirectionKind::Extended => MessageId::ExtendedHandoffDirection,
            HandoffDirectionKind::Universal => MessageId::UniversalHandoffDirection,
        };
        let ack_seq = self
            .mobiles
            .get_traffic_channel(cell, walsh_code)
            .and_then(|tc| tc.handoff.last_reverse_msg_seq)
            .unwrap_or(super::DEFAULT_TRAFFIC_ACK_SEQ);
        info!(
            "BSC: sending {} on walsh={} hdm_seq={} pilots={:?}",
            msg_id.tag(),
            walsh_code,
            message.hdm_seq,
            message
                .pilots
                .iter()
                .map(|pilot| (pilot.pilot_pn, pilot.code_chan))
                .collect::<Vec<_>>(),
        );
        match self.send_traffic_signaling_with_detail(
            cell,
            walsh_code,
            sdu,
            msg_id,
            ack_seq,
            true,
            super::traffic_forward::TrafficSignalingDetail {
                handoff_direction: Some(message.clone()),
                ..Default::default()
            },
        ) {
            Ok(_) => true,
            Err(error) => {
                warn!(
                    "BSC: failed to send {} on walsh={}: {}",
                    msg_id.tag(),
                    walsh_code,
                    error
                );
                false
            }
        }
    }

    pub(crate) async fn handle_handoff_completion(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        last_hdm_seq: u8,
        pilot_pns: &[u16],
    ) {
        let Some(pending) = self
            .mobiles
            .update_tc(cell, walsh_code, |_, tc| {
                if tc
                    .handoff
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.message.hdm_seq == last_hdm_seq)
                {
                    tc.handoff.pending.take()
                } else {
                    None
                }
            })
            .flatten()
        else {
            info!(
                "BSC: Handoff Completion on walsh={} for hdm_seq={} matches no outstanding direction",
                walsh_code, last_hdm_seq
            );
            return;
        };
        info!(
            "BSC: handoff complete on walsh={} hdm_seq={} active set {:?}",
            walsh_code, last_hdm_seq, pilot_pns
        );
        let (primary, released) = self.apply_active_set(cell, walsh_code, &pending).await;
        self.release_legs(released).await;
        self.send_neighbor_list_update(primary.cell, primary.walsh_code);
        self.publish_mobiles();
        let deferred = self
            .mobiles
            .update_tc(primary.cell, primary.walsh_code, |_, tc| {
                tc.handoff.deferred_report.take()
            })
            .flatten();
        if let Some(report) = deferred {
            Box::pin(self.handle_pilot_strength_measurement(
                primary.cell,
                primary.walsh_code,
                &report,
            ))
            .await;
        }
    }

    /// Makes the call's legs match a completed direction. Returns the primary
    /// leg afterwards and the legs to release at their cells.
    async fn apply_active_set(
        &mut self,
        cell: AccessCellId,
        walsh_code: u8,
        pending: &PendingDirection,
    ) -> (RadioLeg, Vec<RadioLeg>) {
        let now = Instant::now();
        let mut released: Vec<RadioLeg> = self
            .mobiles
            .update_tc(cell, walsh_code, |_, tc| {
                tc.handoff.record(HandoffHistoryEvent::ActiveSetConfirmed {
                    pilot_pns: pending.message.pilots.iter().map(|p| p.pilot_pn).collect(),
                });
                let mut released = Vec::new();
                let mut removed = Vec::new();
                tc.handoff.legs.retain_mut(|leg| match leg.state {
                    LegState::Dropping => {
                        released.push(RadioLeg {
                            cell: leg.cell,
                            walsh_code: leg.walsh_code,
                        });
                        removed.push(removed_event(leg, removal_reason(leg)));
                        false
                    }
                    LegState::Adding => {
                        leg.state = LegState::Active;
                        leg.since = now;
                        true
                    }
                    LegState::Active => true,
                });
                for event in removed {
                    tc.handoff.record(event);
                }
                released
            })
            .unwrap_or_default();
        let mut primary = RadioLeg { cell, walsh_code };
        if pending.drops_primary {
            if let Some(promoted) = self.promote_handoff_leg(cell, walsh_code) {
                released.push(primary);
                primary = promoted;
            }
        }
        (primary, released)
    }

    /// Makes the call's strongest remaining leg its primary, so the call is
    /// addressed by a cell that still serves it. Returns the new primary.
    fn promote_handoff_leg(&mut self, cell: AccessCellId, walsh_code: u8) -> Option<RadioLeg> {
        let promoted = self.mobiles.promote_handoff_leg(cell, walsh_code)?;
        let to_pilot_pn = self.params_for_cell(promoted.cell).pilot_offset as u16;
        self.mobiles
            .update_tc(promoted.cell, promoted.walsh_code, |_, tc| {
                tc.handoff.record(HandoffHistoryEvent::CallMoved {
                    from_cell: cell,
                    from_walsh_code: walsh_code,
                    to_cell: promoted.cell,
                    to_pilot_pn,
                    to_walsh_code: promoted.walsh_code,
                });
            });
        let old = (cell, walsh_code);
        let new = (promoted.cell, promoted.walsh_code);
        if let Some(value) = self.traffic_bearer.reverse_mux_readers.remove(&old) {
            self.traffic_bearer.reverse_mux_readers.insert(new, value);
        }
        if let Some(value) = self
            .traffic_bearer
            .reverse_voice_silence_encoders
            .remove(&old)
        {
            self.traffic_bearer
                .reverse_voice_silence_encoders
                .insert(new, value);
        }
        if let Some(value) = self.pending_otasp_dbm.remove(&old) {
            self.pending_otasp_dbm.insert(new, value);
        }
        if let Some(value) = self.pending_forward_flash.remove(&old) {
            self.pending_forward_flash.insert(new, value);
        }
        if let Some(value) = self.pending_sms_escalations.remove(&old) {
            self.pending_sms_escalations.insert(new, value);
        }
        info!(
            "BSC: call moved from cell {:?} walsh={} to cell {:?} walsh={}",
            cell, walsh_code, promoted.cell, promoted.walsh_code
        );
        Some(promoted)
    }

    async fn release_legs(&mut self, legs: Vec<RadioLeg>) {
        for leg in legs {
            let Some(client) = self.client_for_cell(leg.cell) else {
                continue;
            };
            client.deallocate_traffic(leg.walsh_code).await;
            client.drop_pending_rx_request(leg.walsh_code).await;
            client.request_rx_removal(leg.walsh_code).await;
            info!(
                "BSC: soft handoff leg released: cell {:?} walsh={}",
                leg.cell, leg.walsh_code
            );
        }
    }

    pub(crate) async fn release_handoff_legs(&mut self, legs: &[HandoffLeg]) {
        let legs = legs
            .iter()
            .map(|leg| RadioLeg {
                cell: leg.cell,
                walsh_code: leg.walsh_code,
            })
            .collect();
        self.release_legs(legs).await;
    }

    /// Tells the mobile the neighbors of its new Active Set
    /// (C.S0005 3.6.6.2.1.3).
    fn send_neighbor_list_update(&mut self, cell: AccessCellId, walsh_code: u8) {
        let Some(call) = self.call_snapshot(cell, walsh_code) else {
            return;
        };
        let mut active = vec![call.primary_pn];
        active.extend(call.legs.iter().map(|leg| leg.pilot_pn));
        let mut cells = vec![cell];
        cells.extend(call.legs.iter().map(|leg| leg.cell));
        let mut neighbor_pns: Vec<u16> = Vec::new();
        let mut pilot_inc = None;
        for member in cells {
            let Some((member_pilot_inc, pilots)) = self.config.bts.neighbor_pilots(member) else {
                continue;
            };
            pilot_inc.get_or_insert(member_pilot_inc);
            for pn in pilots {
                if !active.contains(&pn) && !neighbor_pns.contains(&pn) {
                    neighbor_pns.push(pn);
                }
            }
        }
        neighbor_pns.truncate(NLUM_MAX_NEIGHBORS);
        let Some(pilot_inc) = pilot_inc.filter(|_| !neighbor_pns.is_empty()) else {
            return;
        };
        let message = NeighborListUpdateMessage {
            pilot_inc,
            neighbor_pns,
        };
        let Ok(sdu) = message.to_ftch_sdu() else {
            return;
        };
        let ack_seq = self
            .mobiles
            .get_traffic_channel(cell, walsh_code)
            .and_then(|tc| tc.handoff.last_reverse_msg_seq)
            .unwrap_or(super::DEFAULT_TRAFFIC_ACK_SEQ);
        if let Err(error) = self.send_traffic_signaling_with_detail(
            cell,
            walsh_code,
            sdu,
            MessageId::NeighborListUpdate,
            ack_seq,
            true,
            super::traffic_forward::TrafficSignalingDetail {
                neighbor_list_update: Some(message),
                ..Default::default()
            },
        ) {
            warn!(
                "BSC: failed to send Neighbor List Update on walsh={}: {}",
                walsh_code, error
            );
        }
    }

    pub(crate) async fn poll_soft_handoff(&mut self) {
        self.reuse_recent_reports().await;
        let config = self.soft_handoff_config().clone();
        let completion_timeout = Duration::from_millis(config.completion_timeout_ms);
        let acquire_timeout = Duration::from_millis(config.leg_acquire_timeout_ms);
        let now = Instant::now();

        enum Action {
            Resend(HandoffDirectionMessage),
            Abandon,
            Drop(Vec<u16>),
        }
        let actions = self.mobiles.for_each_handoff(|primary, handoff| {
            if let Some(pending) = handoff.pending.as_mut() {
                if now.duration_since(pending.sent_at) < completion_timeout {
                    return None;
                }
                if pending.attempts < config.max_direction_attempts {
                    pending.attempts += 1;
                    pending.sent_at = now;
                    return Some((primary, Action::Resend(pending.message.clone())));
                }
                return Some((primary, Action::Abandon));
            }
            let failed: Vec<u16> = handoff
                .legs
                .iter()
                .filter(|leg| leg.state == LegState::Active)
                .filter(|leg| {
                    leg.lost
                        || now.duration_since(leg.trust.trusted_at.unwrap_or(leg.since))
                            >= acquire_timeout
                })
                .map(|leg| leg.pilot_pn)
                .collect();
            if failed.is_empty() {
                return None;
            }
            for pn in &failed {
                handoff.rejected_pilots.push((*pn, now + READD_BACKOFF));
            }
            Some((primary, Action::Drop(failed)))
        });

        for (primary, action) in actions {
            match action {
                Action::Resend(message) => {
                    info!(
                        "BSC: no Handoff Completion on walsh={} for hdm_seq={}, sending it again",
                        primary.walsh_code, message.hdm_seq
                    );
                    self.send_handoff_direction(primary.cell, primary.walsh_code, &message);
                }
                Action::Abandon => self.abandon_direction(primary).await,
                Action::Drop(pilots) => {
                    warn!(
                        "BSC: dropping soft handoff pilots {:?} on walsh={}: no good reverse frames",
                        pilots, primary.walsh_code
                    );
                    self.direct_active_set(primary.cell, primary.walsh_code, &pilots);
                }
            }
        }
    }

    /// Gives up on a direction the mobile never completed: the legs it added
    /// or dropped are released, then one more direction tells the mobile the
    /// Active Set the BSC is left with. A leg is dropped because the mobile
    /// stopped keeping its pilot or because it never heard the mobile, so it
    /// is not kept on the air for a mobile that may already have left it.
    async fn abandon_direction(&mut self, primary: RadioLeg) {
        let now = Instant::now();
        let released: Vec<RadioLeg> = self
            .mobiles
            .update_tc(primary.cell, primary.walsh_code, |_, tc| {
                tc.handoff.pending = None;
                let mut released = Vec::new();
                let mut rejected = Vec::new();
                let mut removed = Vec::new();
                tc.handoff.legs.retain_mut(|leg| match leg.state {
                    LegState::Adding => {
                        released.push(RadioLeg {
                            cell: leg.cell,
                            walsh_code: leg.walsh_code,
                        });
                        rejected.push((leg.pilot_pn, now + READD_BACKOFF));
                        removed.push(removed_event(leg, LegRemovalReason::NotConfirmed));
                        false
                    }
                    LegState::Dropping => {
                        released.push(RadioLeg {
                            cell: leg.cell,
                            walsh_code: leg.walsh_code,
                        });
                        removed.push(removed_event(leg, removal_reason(leg)));
                        false
                    }
                    LegState::Active => true,
                });
                tc.handoff.rejected_pilots.extend(rejected);
                for event in removed {
                    tc.handoff.record(event);
                }
                released
            })
            .unwrap_or_default();
        warn!(
            "BSC: handoff on walsh={} never completed, releasing {} leg(s) it added or dropped",
            primary.walsh_code,
            released.len()
        );
        self.release_legs(released).await;
        let Some(call) = self.call_snapshot(primary.cell, primary.walsh_code) else {
            return;
        };
        let mut pilots = vec![ActiveSetPilot {
            pilot_pn: call.primary_pn,
            pwr_comb_ind: false,
            code_chan: u16::from(primary.walsh_code),
        }];
        pilots.extend(call.legs.iter().map(|leg| ActiveSetPilot {
            pilot_pn: leg.pilot_pn,
            pwr_comb_ind: false,
            code_chan: u16::from(leg.walsh_code),
        }));
        let Some(hdm_seq) = self
            .mobiles
            .update_tc(primary.cell, primary.walsh_code, |_, tc| {
                tc.handoff.take_hdm_seq()
            })
        else {
            return;
        };
        let message = HandoffDirectionMessage {
            kind: HandoffDirectionKind::for_p_rev_in_use(call.p_rev_in_use),
            action_time: None,
            hdm_seq,
            pilots,
            fpc_subchan_gain: FPC_SUBCHAN_GAIN,
            rev_fch_gating_mode: false,
            p_rev_in_use: call.p_rev_in_use,
        };
        self.send_handoff_direction(primary.cell, primary.walsh_code, &message);
        self.publish_mobiles();
    }

    /// Handles a BTS that lost or released the leg on `cell`. Returns true
    /// when the call goes on through its other legs, so the caller must not
    /// clear it.
    pub(crate) async fn handoff_leg_lost(&mut self, cell: AccessCellId, walsh_code: u8) -> bool {
        let Some(primary) = self.mobiles.primary_leg(cell, walsh_code) else {
            return false;
        };
        if primary.cell != cell || primary.walsh_code != walsh_code {
            self.mobiles
                .update_tc(primary.cell, primary.walsh_code, |_, tc| {
                    if let Some(leg) = tc
                        .handoff
                        .legs
                        .iter_mut()
                        .find(|leg| leg.cell == cell && leg.walsh_code == walsh_code)
                    {
                        leg.lost = true;
                        if leg.state == LegState::Adding {
                            // Supervision only considers confirmed legs.
                            leg.state = LegState::Active;
                        }
                    }
                });
            return true;
        }
        let has_active_leg = self
            .mobiles
            .get_traffic_channel(cell, walsh_code)
            .is_some_and(|tc| {
                tc.handoff
                    .legs
                    .iter()
                    .any(|leg| leg.state == LegState::Active && !leg.lost)
            });
        if !has_active_leg {
            return false;
        }
        let primary_pn = self.params_for_cell(cell).pilot_offset as u16;
        self.mobiles.update_tc(cell, walsh_code, |_, tc| {
            tc.handoff.pending = None;
            tc.handoff.record(HandoffHistoryEvent::LegRemoved {
                cell,
                pilot_pn: primary_pn,
                walsh_code,
                reason: LegRemovalReason::Lost,
            });
        });
        let Some(promoted) = self.promote_handoff_leg(cell, walsh_code) else {
            return false;
        };
        self.release_legs(vec![RadioLeg { cell, walsh_code }]).await;
        warn!(
            "BSC: cell {:?} lost walsh={} (pilot_pn={}), the call goes on through cell {:?}",
            cell, walsh_code, primary_pn, promoted.cell
        );
        self.direct_active_set(promoted.cell, promoted.walsh_code, &[]);
        self.publish_mobiles();
        true
    }

    /// Removes every leg on a cell whose Abis link dropped. Calls with a leg
    /// on another cell go on through it.
    pub(crate) async fn handoff_cell_detached(&mut self, cell: AccessCellId) {
        let affected: Vec<RadioLeg> = self.mobiles.for_each_handoff(|primary, handoff| {
            let on_cell = primary.cell == cell || handoff.legs.iter().any(|leg| leg.cell == cell);
            on_cell.then_some(primary)
        });
        for primary in affected {
            if primary.cell == cell {
                let primary_pn = self.params_for_cell(cell).pilot_offset as u16;
                self.mobiles
                    .update_tc(primary.cell, primary.walsh_code, |_, tc| {
                        tc.handoff.pending = None;
                        tc.handoff.record(HandoffHistoryEvent::LegRemoved {
                            cell,
                            pilot_pn: primary_pn,
                            walsh_code: primary.walsh_code,
                            reason: LegRemovalReason::CellDetached,
                        });
                        record_detached_legs(&mut tc.handoff, cell);
                        tc.handoff.legs.retain(|leg| leg.cell != cell);
                        for leg in &mut tc.handoff.legs {
                            leg.state = LegState::Active;
                        }
                    });
                if let Some(promoted) = self.promote_handoff_leg(primary.cell, primary.walsh_code) {
                    self.direct_active_set(promoted.cell, promoted.walsh_code, &[]);
                }
            } else {
                self.mobiles
                    .update_tc(primary.cell, primary.walsh_code, |_, tc| {
                        tc.handoff.pending = None;
                        record_detached_legs(&mut tc.handoff, cell);
                        tc.handoff.legs.retain(|leg| leg.cell != cell);
                    });
                self.direct_active_set(primary.cell, primary.walsh_code, &[]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdma_abis::bearer::{ChannelFamily, FrameContent};

    fn frame(fsn: u8, fqi: bool) -> ReverseFchDcchFrame {
        ReverseFchDcchFrame {
            channel_family: ChannelFamily::Fch,
            soft_handoff_leg: 0,
            fsn,
            fqi,
            reverse_link_quality: 0,
            scaling: 0,
            packet_arrival_time_error: 0,
            frame_content: FrameContent::FchRc1_9600,
            fpc_s: 0,
            eib: false,
            reverse_link_information: vec![fsn],
            message_crc: 0,
        }
    }

    fn fsns(frames: &[SelectedFrame]) -> Vec<(u8, bool)> {
        frames
            .iter()
            .map(|(frame, _)| (frame.fsn, frame.fqi))
            .collect()
    }

    #[test]
    fn the_first_good_copy_of_a_frame_is_handed_on_and_the_second_dropped() {
        let mut selector = FrameSelector::default();
        let now = Instant::now();
        assert_eq!(
            fsns(&selector.offer(frame(3, true), 0, true, 1, now)),
            [(3, true)]
        );
        assert!(selector.offer(frame(3, true), 0, true, 1, now).is_empty());
        assert!(selector.offer(frame(3, false), 0, false, 1, now).is_empty());
    }

    #[test]
    fn a_handed_on_frame_is_counted_against_the_leg_it_came_from() {
        let leg = |cell| RadioLeg {
            cell: AccessCellId { cell, sector: 1 },
            walsh_code: 10,
        };
        let mut selector = FrameSelector::default();
        let now = Instant::now();
        // Cell 1 fails frame 3 and cell 2 delivers it. Cell 1 delivers frame 4.
        selector.offer_from(leg(1), frame(3, false), 0, false, 1, now);
        selector.offer_from(leg(2), frame(3, true), 0, true, 1, now);
        selector.offer_from(leg(1), frame(4, true), 0, true, 1, now);
        selector.offer_from(leg(2), frame(4, true), 0, true, 1, now);
        assert_eq!(selector.take_used(), [leg(2), leg(1)]);
        assert!(selector.take_used().is_empty());
    }

    #[test]
    fn a_bad_frame_waits_for_the_other_leg() {
        let mut selector = FrameSelector::default();
        let now = Instant::now();
        assert!(selector.offer(frame(3, false), 0, false, 1, now).is_empty());
        assert_eq!(
            fsns(&selector.offer(frame(3, true), 0, true, 1, now + Duration::from_millis(4))),
            [(3, true)]
        );
    }

    #[test]
    fn a_bad_frame_is_handed_on_when_every_leg_failed_it() {
        let mut selector = FrameSelector::default();
        let now = Instant::now();
        assert!(selector.offer(frame(3, false), 0, false, 1, now).is_empty());
        assert_eq!(
            fsns(&selector.offer(frame(3, false), 0, false, 1, now)),
            [(3, false)]
        );
    }

    #[test]
    fn a_bad_frame_is_handed_on_when_the_wait_runs_out() {
        let mut selector = FrameSelector::default();
        let now = Instant::now();
        assert!(selector.offer(frame(3, false), 0, false, 1, now).is_empty());
        assert!(
            selector
                .release_expired(now + Duration::from_millis(5))
                .is_empty()
        );
        assert_eq!(
            fsns(&selector.release_expired(now + SELECTION_HOLD)),
            [(3, false)]
        );
        assert!(
            selector
                .offer(frame(3, true), 0, true, 1, now + SELECTION_HOLD)
                .is_empty()
        );
    }

    #[test]
    fn a_bad_frame_is_not_held_when_no_other_leg_is_delivering() {
        let mut selector = FrameSelector::default();
        assert_eq!(
            fsns(&selector.offer(frame(3, false), 0, false, 0, Instant::now())),
            [(3, false)]
        );
    }

    #[test]
    fn frames_are_handed_on_in_order() {
        let mut selector = FrameSelector::default();
        let now = Instant::now();
        assert!(selector.offer(frame(3, false), 0, false, 1, now).is_empty());
        assert_eq!(
            fsns(&selector.offer(frame(4, true), 0, true, 1, now)),
            [(3, false), (4, true)]
        );
    }

    #[test]
    fn a_frame_number_is_reusable_in_the_next_cycle() {
        let mut selector = FrameSelector::default();
        let now = Instant::now();
        assert_eq!(selector.offer(frame(3, true), 0, true, 1, now).len(), 1);
        assert_eq!(
            selector
                .offer(frame(3, true), 0, true, 1, now + Duration::from_millis(320))
                .len(),
            1
        );
    }

    #[test]
    fn a_good_frame_from_an_unproven_leg_waits_for_a_proven_one() {
        let mut selector = FrameSelector::default();
        let now = Instant::now();
        assert!(selector.offer(frame(3, true), 7, false, 1, now).is_empty());
        let selected = selector.offer(frame(3, true), 9, true, 1, now);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].1, 9);
    }

    #[test]
    fn a_good_frame_from_an_unproven_leg_replaces_a_failed_one() {
        let mut selector = FrameSelector::default();
        let now = Instant::now();
        assert!(selector.offer(frame(3, false), 7, false, 1, now).is_empty());
        let selected = selector.offer(frame(3, true), 9, false, 1, now);
        assert_eq!(fsns(&selected), [(3, true)]);
    }

    #[test]
    fn a_leg_is_trusted_after_a_run_of_good_frames_and_not_after_one() {
        let mut trust = LegTrust::default();
        let now = Instant::now();
        assert!(!trust.record(true, now));
        assert!(!trust.recent(now));
        assert!(!trust.record(true, now));
        assert!(trust.record(true, now));
        assert!(trust.recent(now));
        assert!(!trust.record(false, now));
        assert!(trust.record(true, now));
    }

    #[test]
    fn a_pn_phase_splits_into_a_pilot_and_its_arrival_offset() {
        assert_eq!(split_pn_phase(12 * 64), (12, 0));
        assert_eq!(split_pn_phase(12 * 64 + 5), (12, 5));
        assert_eq!(split_pn_phase(12 * 64 - 7), (12, -7));
        assert_eq!(split_pn_phase(511 * 64 + 40), (0, -24));
    }

    #[test]
    fn the_target_delay_adds_the_reported_offset_to_the_serving_delay() {
        assert_eq!(target_delay_100ns(0, 0), 0);
        assert_eq!(target_delay_100ns(0, 10), 81);
        assert_eq!(target_delay_100ns(100, 10), 181);
        assert_eq!(target_delay_100ns(100, -4), 68);
        assert_eq!(target_delay_100ns(10, -4), 0);
    }

    fn pilot(pilot_pn: u16, strength: u8, keep: bool) -> ReportedPilot {
        ReportedPilot {
            pilot_pn,
            offset_chips: 0,
            strength,
            keep,
        }
    }

    #[test]
    fn a_reported_neighbor_cell_is_added() {
        let change = plan_active_set(
            &[4],
            &[12],
            &[pilot(4, 10, true), pilot(12, 18, true)],
            2,
            None,
        );
        assert_eq!(change.add, [pilot(12, 18, true)]);
        assert!(change.drop.is_empty());
    }

    #[test]
    fn a_pilot_of_no_known_cell_is_not_added() {
        let change = plan_active_set(
            &[4],
            &[12],
            &[pilot(4, 10, true), pilot(20, 12, true)],
            2,
            None,
        );
        assert_eq!(change, ActiveSetChange::default());
    }

    #[test]
    fn the_active_set_size_limits_additions_to_the_strongest() {
        let reported = [pilot(4, 10, true), pilot(12, 20, true), pilot(20, 14, true)];
        let change = plan_active_set(&[4], &[12, 20], &reported, 2, None);
        assert_eq!(change.add, [pilot(20, 14, true)]);
        let change = plan_active_set(&[4, 12], &[20], &reported, 2, None);
        assert!(change.add.is_empty());
    }

    #[test]
    fn a_member_the_mobile_stops_keeping_is_dropped() {
        let change = plan_active_set(
            &[4, 12],
            &[],
            &[pilot(12, 9, true), pilot(4, 30, false)],
            2,
            None,
        );
        assert_eq!(change.drop, [4]);
    }

    #[test]
    fn a_drop_frees_a_place_for_an_addition_in_the_same_direction() {
        let reported = [pilot(12, 9, true), pilot(4, 30, false), pilot(20, 15, true)];
        let change = plan_active_set(&[4, 12], &[20], &reported, 2, None);
        assert_eq!(change.drop, [4]);
        assert_eq!(change.add, [pilot(20, 15, true)]);
    }

    #[test]
    fn the_last_member_is_never_dropped() {
        let change = plan_active_set(&[4], &[], &[pilot(4, 30, false)], 2, None);
        assert_eq!(change, ActiveSetChange::default());
        let change = plan_active_set(
            &[4, 12],
            &[],
            &[pilot(4, 30, false), pilot(12, 26, false)],
            2,
            None,
        );
        assert_eq!(change.drop, [4]);
    }

    #[test]
    fn a_stronger_candidate_replaces_the_weakest_member_of_a_full_active_set() {
        let reported = [pilot(4, 22, true), pilot(12, 21, true), pilot(20, 14, true)];
        let change = plan_active_set(&[4, 12], &[20], &reported, 2, Some(8));
        assert_eq!(change.drop, [4]);
        assert_eq!(change.add, [pilot(20, 14, true)]);
    }

    #[test]
    fn a_candidate_within_t_comp_leaves_a_full_active_set_unchanged() {
        let reported = [pilot(4, 21, true), pilot(12, 20, true), pilot(20, 18, true)];
        assert_eq!(
            plan_active_set(&[4, 12], &[20], &reported, 2, Some(8)),
            ActiveSetChange::default()
        );
        let reported = [pilot(4, 22, true), pilot(12, 21, true), pilot(20, 14, true)];
        assert_eq!(
            plan_active_set(&[4, 12], &[20], &reported, 2, None),
            ActiveSetChange::default()
        );
    }

    #[test]
    fn replacement_never_takes_a_member_already_dropped() {
        let reported = [
            pilot(4, 30, false),
            pilot(12, 22, true),
            pilot(20, 14, true),
            pilot(28, 12, true),
        ];
        let change = plan_active_set(&[4, 12], &[20, 28], &reported, 2, Some(8));
        assert_eq!(change.drop, [4, 12]);
        assert_eq!(change.add, [pilot(28, 12, true), pilot(20, 14, true)]);
    }

    #[test]
    fn forward_frames_are_stamped_the_lead_ahead_and_in_sequence() {
        let mut handoff = HandoffState::default();
        assert_eq!(handoff.stamp_traffic(100, 2), 6);
        assert_eq!(handoff.stamp_traffic(100, 2), 7);
        assert_eq!(handoff.stamp_traffic(103, 2), 9);
        assert_eq!(handoff.stamp_signaling(100, 2), 6);
        assert_eq!(handoff.stamp_signaling(100, 2), 7);
        assert_eq!(handoff.stamp_signaling(103, 2), 9);
    }

    #[test]
    fn a_burst_never_stamps_past_what_a_bts_holds() {
        let mut handoff = HandoffState::default();
        let stamps: Vec<u8> = (0..6).map(|_| handoff.stamp_traffic(200, 3)).collect();
        // Frames 203 to 207, then back to the lead at 203.
        assert_eq!(stamps, [11, 12, 13, 14, 15, 11]);
    }
}
