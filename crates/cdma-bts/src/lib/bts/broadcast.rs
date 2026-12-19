//! Broadcast delivery on the Paging Channel (C.S0005-E §3.6.2.4.1.1.2).
//!
//! The Abis agent pushes each broadcast Data Burst into a lock-free queue. The
//! paging supplier calls [`BroadcastScheduler::begin_slot`] once per 80 ms slot
//! and, when it returns a request, sends it right after the slot's General Page
//! Message with `BROADCAST_DONE` = 0 (C.S0004-E §2.1.2.2.2.4).
//!
//! Two delivery methods exist, selected by `BCAST_INDEX` in the Extended System
//! Parameters Message:
//!
//! 1. Multi-slot transmission (`BCAST_INDEX` = 0, §3.6.2.4.1.1.2.1.1). The
//!    message starts once in every slot of the maximum paging cycle,
//!    M = 16 × 2^`MAX_SLOT_CYCLE_INDEX` slots, so every slotted mobile sees one
//!    start in its own slot. A message longer than one slot cannot start while
//!    its previous copy is still on the air, so the train makes as many passes
//!    as it needs until every slot index has had a start.
//! 2. Periodic broadcast paging (`BCAST_INDEX` 1 to 7, §3.6.2.4.1.1.2.1.2). The
//!    message is sent in the first slot of a broadcast paging cycle,
//!    B + 3 slots with B = 16 × 2^`BCAST_INDEX`, and repeated in the following
//!    cycles. Another message with the same `BURST_TYPE` and `BC_ADDR` waits
//!    4 × (B + 3) slots after the last copy (§3.6.2.4.1.1.2.2).
//!
//! A broadcast must fit in three consecutive slots (C.S0015-B §2.4.2.2). Longer
//! ones are rejected.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crossbeam_queue::ArrayQueue;

use cdma_common::lac::message_types::MessageId;
use cdma_common::lac::paging_messages::MsAddress;
use cdma_common::lac::{DataRequest, MessageControlStatusBlock};
use cdma_common::mac::ChannelType;
use cdma_common::sms_broadcast::SmsBroadcastAddress;

use crate::lac::Layer2Lac;

pub const BROADCAST_QUEUE_CAPACITY: usize = 16;
const REPORT_QUEUE_CAPACITY: usize = 64;
/// C.S0015-B §2.4.2.2: no broadcast may need more than three Paging Channel slots.
pub const MAX_BROADCAST_SLOTS: u64 = 3;
/// Paging slots in one slot cycle at index 0 (C.S0005-E §2.6.2.1.1.3.3.1).
const SLOTS_PER_CYCLE_UNIT: u64 = 16;
/// The broadcast paging cycle is B + 3 slots (C.S0005-E §2.6.2.1.1.3.3.1).
const BROADCAST_CYCLE_EXTRA_SLOTS: u64 = 3;
/// A repeat of one broadcast address waits 4 × (B + 3) slots (C.S0005-E §3.6.2.4.1.1.2.2).
const PERIODIC_HOLD_CYCLES: u64 = 4;
/// Half frames in one 80 ms paging slot (C.S0005-E §3.1.2.3.1.1).
const HALF_FRAMES_PER_SLOT: usize = 8;
const HALF_FRAMES_PER_SECOND: usize = 100;
/// Each Paging Channel half frame starts with one SCI bit (C.S0004-E §3.1.2.3.1.1).
const SCI_BITS_PER_HALF_FRAME: usize = 1;
const DEFAULT_PAGING_RATE_BPS: usize = 9600;
pub const DEFAULT_PERIODIC_REPEATS: u8 = 2;
/// MSG_SEQ is 3 bits (C.S0004-E §3.1.2.1.1.1).
const MSG_SEQ_MODULUS: u8 = 8;

pub fn sms_broadcast_address(
    address: &cdma_abis::control::typed::BroadcastAddress,
) -> SmsBroadcastAddress {
    SmsBroadcastAddress {
        priority: address.priority,
        message_id: address.message_id,
        zone_id: address.zone_id,
        service: address.service,
        language: address.language,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadcastCommand {
    pub burst_type: u8,
    pub bc_addr: Vec<u8>,
    /// The Data Burst Message SDU, as the Abis Air Interface Message holds it.
    pub data_burst_sdu: Vec<u8>,
    pub correlation_id: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastRejection {
    /// More than [`MAX_BROADCAST_SLOTS`] slots, or LAC assembly failed.
    TooLong,
    QueueFull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastDelivery {
    MultiSlot { max_slot_cycle_index: u8 },
    Periodic { bcast_index: u8, repeats: u8 },
}

impl BroadcastDelivery {
    /// `BCAST_INDEX` 0 selects multi-slot transmission and 1 to 7 periodic
    /// broadcast paging, so the overhead and the scheduler always agree.
    pub fn from_overhead(bcast_index: u8, max_slot_cycle_index: u8) -> Self {
        if bcast_index == 0 {
            Self::MultiSlot {
                max_slot_cycle_index,
            }
        } else {
            Self::Periodic {
                bcast_index,
                repeats: DEFAULT_PERIODIC_REPEATS,
            }
        }
    }
}

/// The highest slot cycle index for which multi-slot delivery repeats a
/// broadcast over a cycle shorter than about five seconds.
pub const MAX_MULTI_SLOT_CYCLE_INDEX: u8 = 2;

/// Slots between taking a broadcast from the queue and first sending it. The
/// QPCH indicators of a paging slot are fixed seven frames before it starts, so
/// the slots that follow at once already have their indicators set without the
/// broadcast. An idle handset with its slot among them sleeps through the
/// broadcast, and multi-slot delivery does not return to that slot. A broadcast
/// held for an earlier one with the same address has kept the indicators on
/// while it waited, so it is not delayed again.
pub const QPCH_SETTLED_SLOTS: u64 =
    super::qpch_planner::QPCH_COMMIT_LEAD_FRAMES.div_ceil(cdma_common::paging::QPCH_SLOT_FRAMES);

/// Returns whether a broadcast sent with this overhead holds the paging
/// channel for longer than [`MAX_MULTI_SLOT_CYCLE_INDEX`] allows.
pub fn multi_slot_broadcast_is_long(bcast_index: u8, max_slot_cycle_index: u8) -> bool {
    bcast_index == 0 && max_slot_cycle_index > MAX_MULTI_SLOT_CYCLE_INDEX
}

pub fn warn_on_long_multi_slot_broadcast(bcast_index: u8, max_slot_cycle_index: u8) {
    if multi_slot_broadcast_is_long(bcast_index, max_slot_cycle_index) {
        let cycle_slots = SLOTS_PER_CYCLE_UNIT << max_slot_cycle_index;
        log::warn!(
            "broadcast SMS: bcast_index is 0 with max_slot_cycle_index {max_slot_cycle_index}, so each broadcast is repeated in every slot for {cycle_slots} slots. Set bcast_index in extended_system_parameters to use periodic broadcast paging."
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BroadcastOutcome {
    Completed {
        emissions: u32,
        slots_per_emission: u8,
        delivery: BroadcastDelivery,
    },
    Rejected(BroadcastRejection),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadcastReport {
    pub correlation_id: Option<u32>,
    pub burst_type: u8,
    pub bc_addr: Vec<u8>,
    pub outcome: BroadcastOutcome,
}

#[derive(Clone)]
pub struct BroadcastQueue {
    commands: Arc<ArrayQueue<BroadcastCommand>>,
    reports: Arc<ArrayQueue<BroadcastReport>>,
    data_rate_bps: Arc<AtomicUsize>,
    busy: Arc<AtomicBool>,
}

impl Default for BroadcastQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl BroadcastQueue {
    pub fn new() -> Self {
        Self {
            commands: Arc::new(ArrayQueue::new(BROADCAST_QUEUE_CAPACITY)),
            reports: Arc::new(ArrayQueue::new(REPORT_QUEUE_CAPACITY)),
            data_rate_bps: Arc::new(AtomicUsize::new(DEFAULT_PAGING_RATE_BPS)),
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Whether a broadcast is queued or on the air, so mobiles that use the
    /// QPCH must wake for every slot.
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed) || !self.commands.is_empty()
    }

    /// Queues `command`, refusing it at once when it exceeds the three-slot
    /// limit at the Paging Channel rate the scheduler runs at.
    pub fn push(&self, command: BroadcastCommand) -> Result<(), BroadcastRejection> {
        if !fits(&command, self.data_rate_bps.load(Ordering::Relaxed)) {
            return Err(BroadcastRejection::TooLong);
        }
        self.commands
            .push(command)
            .map_err(|_| BroadcastRejection::QueueFull)
    }

    pub fn drain_reports(&self) -> Vec<BroadcastReport> {
        std::iter::from_fn(|| self.reports.pop()).collect()
    }

    fn report(&self, report: BroadcastReport) {
        if self.reports.force_push(report).is_some() {
            log::warn!("BTS broadcast: report queue full, dropped the oldest report");
        }
    }
}

struct Train {
    command: BroadcastCommand,
    request: DataRequest,
    slots_needed: u64,
    emissions: u32,
    /// Slot after the end of the copy currently on the air.
    busy_until: u64,
    /// Multi-slot only: whether each slot index of the cycle has had a start.
    started: Vec<bool>,
    delivery: BroadcastDelivery,
}

struct Hold {
    burst_type: u8,
    bc_addr: Vec<u8>,
    until_slot: u64,
}

/// Owned by the paging supplier closure. Nothing here is shared except the queue.
pub struct BroadcastScheduler {
    queue: BroadcastQueue,
    active: Option<Train>,
    holds: Vec<Hold>,
    waiting: Option<BroadcastCommand>,
    msg_seq: u8,
    /// Encapsulated length of an empty General Page Message, which precedes
    /// the broadcast in its slot.
    gpm_bits: usize,
    slot_payload_bits: usize,
    overhead_mcc: u16,
    overhead_imsi_11_12: u8,
}

impl BroadcastScheduler {
    pub fn new(
        queue: BroadcastQueue,
        data_rate_bps: usize,
        overhead_mcc: u16,
        overhead_imsi_11_12: u8,
    ) -> Self {
        queue.data_rate_bps.store(data_rate_bps, Ordering::Relaxed);
        Self {
            gpm_bits: empty_general_page_bits(),
            slot_payload_bits: slot_payload_bits(data_rate_bps),
            queue,
            active: None,
            holds: Vec::new(),
            waiting: None,
            msg_seq: 0,
            overhead_mcc,
            overhead_imsi_11_12,
        }
    }

    /// Called once at each slot boundary, before the General Page Message is
    /// built. `absolute_slot` is ⌊t/4⌋ with t the system time in 20 ms frames.
    /// Returns the broadcast to send after the General Page Message.
    pub fn begin_slot(
        &mut self,
        absolute_slot: u64,
        delivery: BroadcastDelivery,
    ) -> Option<DataRequest> {
        self.holds.retain(|hold| hold.until_slot > absolute_slot);
        if self.active.is_none() {
            self.admit(absolute_slot, delivery);
        }
        self.publish_busy();
        let train = self.active.as_mut()?;
        let emit = match train.delivery {
            BroadcastDelivery::MultiSlot { .. } => {
                let index = (absolute_slot % train.started.len() as u64) as usize;
                if absolute_slot >= train.busy_until && !train.started[index] {
                    train.started[index] = true;
                    true
                } else {
                    false
                }
            }
            BroadcastDelivery::Periodic { bcast_index, .. } => {
                absolute_slot >= train.busy_until
                    && absolute_slot.is_multiple_of(broadcast_cycle_slots(bcast_index))
            }
        };
        let request = emit.then(|| {
            train.emissions += 1;
            train.busy_until = absolute_slot + train.slots_needed;
            train.request.clone()
        });
        if self.train_finished() {
            self.finish(absolute_slot);
        }
        self.publish_busy();
        request
    }

    fn publish_busy(&self) {
        self.queue.busy.store(
            self.active.is_some() || self.waiting.is_some(),
            Ordering::Relaxed,
        );
    }

    fn train_finished(&self) -> bool {
        let Some(train) = self.active.as_ref() else {
            return false;
        };
        match train.delivery {
            BroadcastDelivery::MultiSlot { .. } => train.started.iter().all(|s| *s),
            BroadcastDelivery::Periodic { repeats, .. } => {
                train.emissions >= u32::from(repeats.max(1))
            }
        }
    }

    fn finish(&mut self, absolute_slot: u64) {
        let Some(train) = self.active.take() else {
            return;
        };
        if let BroadcastDelivery::Periodic { bcast_index, .. } = train.delivery {
            self.holds.push(Hold {
                burst_type: train.command.burst_type,
                bc_addr: train.command.bc_addr.clone(),
                until_slot: absolute_slot
                    + PERIODIC_HOLD_CYCLES * broadcast_cycle_slots(bcast_index),
            });
        }
        log::info!(
            "BTS broadcast: train done correlation_id={:?} bc_addr={:02X?} emissions={} slots_per_emission={}",
            train.command.correlation_id,
            train.command.bc_addr,
            train.emissions,
            train.slots_needed
        );
        self.queue.report(BroadcastReport {
            correlation_id: train.command.correlation_id,
            burst_type: train.command.burst_type,
            bc_addr: train.command.bc_addr,
            outcome: BroadcastOutcome::Completed {
                emissions: train.emissions,
                slots_per_emission: train.slots_needed as u8,
                delivery: train.delivery,
            },
        });
    }

    fn admit(&mut self, absolute_slot: u64, delivery: BroadcastDelivery) {
        loop {
            let held = self.waiting.take();
            let fresh = held.is_none();
            let Some(command) = held.or_else(|| self.queue.commands.pop()) else {
                return;
            };
            if self.held(&command) {
                self.waiting = Some(command);
                return;
            }
            match self.build_train(command, delivery) {
                Ok(mut train) => {
                    if fresh {
                        train.busy_until = absolute_slot + QPCH_SETTLED_SLOTS;
                    }
                    log::info!(
                        "BTS broadcast: admitted correlation_id={:?} bc_addr={:02X?} slots_per_emission={} delivery={:?}",
                        train.command.correlation_id,
                        train.command.bc_addr,
                        train.slots_needed,
                        delivery
                    );
                    self.active = Some(train);
                    return;
                }
                Err((command, rejection)) => {
                    log::warn!(
                        "BTS broadcast: rejected correlation_id={:?} bc_addr={:02X?} reason={:?}",
                        command.correlation_id,
                        command.bc_addr,
                        rejection
                    );
                    self.queue.report(BroadcastReport {
                        correlation_id: command.correlation_id,
                        burst_type: command.burst_type,
                        bc_addr: command.bc_addr,
                        outcome: BroadcastOutcome::Rejected(rejection),
                    });
                }
            }
        }
    }

    fn held(&self, command: &BroadcastCommand) -> bool {
        self.holds
            .iter()
            .any(|hold| hold.burst_type == command.burst_type && hold.bc_addr == command.bc_addr)
    }

    fn build_train(
        &mut self,
        command: BroadcastCommand,
        delivery: BroadcastDelivery,
    ) -> Result<Train, (BroadcastCommand, BroadcastRejection)> {
        let request = broadcast_data_request(
            &command,
            self.msg_seq,
            self.overhead_mcc,
            self.overhead_imsi_11_12,
        );
        let Some(slots_needed) = slots_for(&request, self.gpm_bits, self.slot_payload_bits) else {
            return Err((command, BroadcastRejection::TooLong));
        };
        self.msg_seq = (self.msg_seq + 1) % MSG_SEQ_MODULUS;
        let started = match delivery {
            BroadcastDelivery::MultiSlot {
                max_slot_cycle_index,
            } => vec![false; max_paging_cycle_slots(max_slot_cycle_index) as usize],
            BroadcastDelivery::Periodic { .. } => Vec::new(),
        };
        Ok(Train {
            command,
            request,
            slots_needed,
            emissions: 0,
            busy_until: 0,
            started,
            delivery,
        })
    }
}

/// M = 16 × 2^`MAX_SLOT_CYCLE_INDEX` slots (C.S0005-E §2.6.2.1.1.3.3.1).
pub fn max_paging_cycle_slots(max_slot_cycle_index: u8) -> u64 {
    SLOTS_PER_CYCLE_UNIT << max_slot_cycle_index
}

/// B + 3 slots with B = 16 × 2^`BCAST_INDEX`.
pub fn broadcast_cycle_slots(bcast_index: u8) -> u64 {
    (SLOTS_PER_CYCLE_UNIT << bcast_index) + BROADCAST_CYCLE_EXTRA_SLOTS
}

/// Slots one copy of `request` occupies after the General Page Message, or
/// `None` when it does not fit in [`MAX_BROADCAST_SLOTS`].
fn slots_for(request: &DataRequest, gpm_bits: usize, slot_payload_bits: usize) -> Option<u64> {
    let pdu = Layer2Lac::assemble_pdu(request.clone()).ok()?;
    if pdu.e_pdu.len() > cdma_common::consts::MAX_PCH_MESSAGE_BITS {
        return None;
    }
    let slots = (gpm_bits + pdu.e_pdu.len()).div_ceil(slot_payload_bits) as u64;
    (slots <= MAX_BROADCAST_SLOTS).then_some(slots)
}

/// Whether `command` fits the three-slot limit at `data_rate_bps`.
pub fn fits(command: &BroadcastCommand, data_rate_bps: usize) -> bool {
    let request = broadcast_data_request(command, 0, 0, 0);
    slots_for(
        &request,
        empty_general_page_bits(),
        slot_payload_bits(data_rate_bps),
    )
    .is_some()
}

/// Payload bits in one paging slot at `data_rate_bps`, less each half frame's SCI bit.
pub fn slot_payload_bits(data_rate_bps: usize) -> usize {
    let half_frame_bits = data_rate_bps / HALF_FRAMES_PER_SECOND;
    HALF_FRAMES_PER_SLOT
        * half_frame_bits
            .saturating_sub(SCI_BITS_PER_HALF_FRAME)
            .max(1)
}

fn empty_general_page_bits() -> usize {
    use cdma_common::lac::paging_messages::{GeneralPageMessage, PagingChannelMessage};
    let gpm = PagingChannelMessage::GeneralPage(GeneralPageMessage::default());
    Layer2Lac::assemble_pdu(gpm.to_data_request()).map_or(0, |pdu| pdu.e_pdu.len())
}

/// A Data Burst addressed with ADDR_TYPE '101'. ACK_REQ is 0 for a broadcast
/// address (C.S0004-E §3.1.2.1.1.2, C.S0015-B §2.4.2.2).
pub(crate) fn broadcast_data_request(
    command: &BroadcastCommand,
    msg_seq: u8,
    overhead_mcc: u16,
    overhead_imsi_11_12: u8,
) -> DataRequest {
    let sdu = cdma_common::bits::Bitstream::new_bytes(&command.data_burst_sdu);
    DataRequest {
        mcsb: MessageControlStatusBlock {
            channel: ChannelType::FPch,
            length_bits: sdu.len(),
            mobile_p_rev: None,
            extended_encryption: false,
            message_id: MessageId::DataBurst,
            requested_tx_time: None,
            tx_deadline: None,
            address: Some(MsAddress::Broadcast {
                bc_addr: command.bc_addr.clone(),
            }),
            ack_seq: 0,
            msg_seq,
            ack_req: false,
            valid_ack: false,
            overhead_mcc,
            overhead_imsi_11_12,
        },
        sdu,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdma_common::lac::paging_messages::ForwardDataBurstMessage;

    const RATE_9600: usize = 9600;

    fn command(text_octets: usize) -> BroadcastCommand {
        let sdu = ForwardDataBurstMessage {
            msg_number: 1,
            burst_type: cdma_common::consts::BURST_TYPE_SMS,
            num_msgs: 1,
            fields: vec![0x41; text_octets],
        }
        .to_sdu();
        BroadcastCommand {
            burst_type: cdma_common::consts::BURST_TYPE_SMS,
            bc_addr: vec![0xC5, 0x00, 0x10, 0x01, 0x01],
            data_burst_sdu: sdu.to_packed_bytes(),
            correlation_id: Some(7),
        }
    }

    fn run(
        queue: &BroadcastQueue,
        delivery: BroadcastDelivery,
        slots: std::ops::Range<u64>,
    ) -> Vec<u64> {
        let mut scheduler = BroadcastScheduler::new(queue.clone(), RATE_9600, 0x3FF, 0x7F);
        slots
            .filter(|&slot| scheduler.begin_slot(slot, delivery).is_some())
            .collect()
    }

    const MULTI_SLOT_0: BroadcastDelivery = BroadcastDelivery::MultiSlot {
        max_slot_cycle_index: 0,
    };

    #[test]
    fn one_slot_message_starts_in_sixteen_consecutive_slots_after_qpch_settles() {
        let queue = BroadcastQueue::new();
        queue.push(command(20)).unwrap();
        let emitted = run(&queue, MULTI_SLOT_0, 100..140);
        let first = 100 + QPCH_SETTLED_SLOTS;
        assert_eq!(emitted, (first..first + 16).collect::<Vec<_>>());
        let reports = queue.drain_reports();
        assert_eq!(reports.len(), 1);
        assert!(matches!(
            reports[0].outcome,
            BroadcastOutcome::Completed {
                emissions: 16,
                slots_per_emission: 1,
                ..
            }
        ));
    }

    #[test]
    fn two_slot_message_starts_once_in_every_slot_index_without_overlap() {
        let queue = BroadcastQueue::new();
        queue.push(command(100)).unwrap();
        let emitted = run(&queue, MULTI_SLOT_0, 0..64);
        assert_eq!(emitted.len(), 16);
        let mut indexes: Vec<u64> = emitted.iter().map(|s| s % 16).collect();
        indexes.sort_unstable();
        assert_eq!(indexes, (0..16).collect::<Vec<_>>());
        assert!(emitted.windows(2).all(|w| w[1] - w[0] >= 2));
        assert!(*emitted.last().unwrap() < 34 + QPCH_SETTLED_SLOTS);
    }

    #[test]
    fn message_longer_than_three_slots_is_rejected() {
        let queue = BroadcastQueue::new();
        assert_eq!(queue.push(command(255)), Err(BroadcastRejection::TooLong));
        queue.commands.push(command(255)).unwrap();
        assert!(run(&queue, MULTI_SLOT_0, 0..64).is_empty());
        assert_eq!(
            queue.drain_reports()[0].outcome,
            BroadcastOutcome::Rejected(BroadcastRejection::TooLong)
        );
    }

    #[test]
    fn periodic_paging_emits_only_at_the_cycle_start() {
        let queue = BroadcastQueue::new();
        queue.push(command(20)).unwrap();
        let delivery = BroadcastDelivery::Periodic {
            bcast_index: 1,
            repeats: 2,
        };
        let emitted = run(&queue, delivery, 1..200);
        assert_eq!(emitted, vec![35, 70]);
    }

    #[test]
    fn periodic_repeat_of_one_address_waits_four_cycles() {
        let queue = BroadcastQueue::new();
        queue.push(command(20)).unwrap();
        queue.push(command(20)).unwrap();
        let delivery = BroadcastDelivery::Periodic {
            bcast_index: 1,
            repeats: 1,
        };
        let emitted = run(&queue, delivery, 1..400);
        assert_eq!(emitted, vec![35, 35 + 4 * 35]);
    }

    #[test]
    fn broadcast_request_uses_the_broadcast_address_without_ack() {
        let request = broadcast_data_request(&command(4), 3, 0x3FF, 0x7F);
        assert!(!request.mcsb.ack_req);
        assert_eq!(
            request.mcsb.address.as_ref().map(MsAddress::addr_type),
            Some(0b101)
        );
        assert_eq!(request.mcsb.address.as_ref().unwrap().addr_len(0, 0), 5);
    }

    #[test]
    fn fits_matches_the_scheduler_limit() {
        assert!(fits(&command(100), RATE_9600));
        assert!(!fits(&command(255), RATE_9600));
    }

    #[test]
    fn long_multi_slot_delivery_is_flagged_only_without_periodic_paging() {
        assert!(!multi_slot_broadcast_is_long(0, MAX_MULTI_SLOT_CYCLE_INDEX));
        assert!(multi_slot_broadcast_is_long(
            0,
            MAX_MULTI_SLOT_CYCLE_INDEX + 1
        ));
        assert!(!multi_slot_broadcast_is_long(
            1,
            MAX_MULTI_SLOT_CYCLE_INDEX + 1
        ));
    }

    #[test]
    fn delivery_follows_bcast_index() {
        assert_eq!(
            BroadcastDelivery::from_overhead(0, 2),
            BroadcastDelivery::MultiSlot {
                max_slot_cycle_index: 2
            }
        );
        assert!(matches!(
            BroadcastDelivery::from_overhead(3, 2),
            BroadcastDelivery::Periodic { bcast_index: 3, .. }
        ));
    }
}
