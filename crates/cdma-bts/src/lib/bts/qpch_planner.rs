//! Quick Paging Channel indicator planning (C.S0005-E 2.6.7.1, 3.6.2.1.2).
//!
//! The plan for a QPCH slot is committed on the LAC thread before the TX
//! thread reaches the slot and is handed over through a lock-free queue.

use std::sync::Arc;

use cdma_common::paging::{QPCH_LEAD_FRAMES, QPCH_SLOT_FRAMES, QpchIndicatorRate};
use crossbeam_queue::ArrayQueue;
use log::{debug, warn};

use super::settings::QuickPagingChannelSettings;

/// A plan is committed this many frames before its paging slot. That is the
/// five-frame QPCH lead plus two frames for the LAC thread to run.
pub const QPCH_COMMIT_LEAD_FRAMES: u64 = QPCH_LEAD_FRAMES + 2;
pub const QPCH_PLAN_QUEUE_CAPACITY: usize = 8;
const QPCH_BITMAP_WORDS: usize = 12;
const BITS_PER_WORD: usize = 64;
/// The configuration change indicators stay ON this long after a change
/// (C.S0005-E 3.6.2.1.2).
const CONFIG_CHANGE_INDICATOR_SECONDS: u64 = 600;
/// One slot cycle at slot cycle index 0 is 16 slots of 80 ms.
const SLOTS_PER_BASE_CYCLE: u64 = 16;

/// Indicators for one QPCH slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QpchSlotPlan {
    /// Chip at which the QPCH slot begins.
    pub slot_start_chip: u64,
    paging: [u64; QPCH_BITMAP_WORDS],
    pub config_change_on: bool,
}

impl QpchSlotPlan {
    pub fn new(slot_start_chip: u64) -> Self {
        Self {
            slot_start_chip,
            paging: [0; QPCH_BITMAP_WORDS],
            config_change_on: false,
        }
    }

    /// Every paging indicator ON, which makes every mobile read its paging
    /// slot as if there were no QPCH.
    pub fn all_on(slot_start_chip: u64) -> Self {
        Self {
            slot_start_chip,
            paging: [u64::MAX; QPCH_BITMAP_WORDS],
            config_change_on: false,
        }
    }

    pub fn set_paging(&mut self, position: u16) {
        let position = usize::from(position);
        self.paging[position / BITS_PER_WORD] |= 1 << (position % BITS_PER_WORD);
    }

    pub fn paging_on(&self, position: usize) -> bool {
        self.paging[position / BITS_PER_WORD] & (1 << (position % BITS_PER_WORD)) != 0
    }

    pub fn paging_count(&self) -> u32 {
        self.paging.iter().map(|word| word.count_ones()).sum()
    }
}

/// The mobiles addressed in one paging slot.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SlotAddresses {
    /// HASH_KEY of each mobile paged in the slot.
    pub hash_keys: Vec<u32>,
    /// An address that has no IMSI_S to hash, such as an ESN, is pending.
    pub unhashable: bool,
}

pub struct QpchPlanner {
    rate: QpchIndicatorRate,
    config_change_indicators: bool,
    chip_rate_hz: u64,
    max_slot_cycle_index: u8,
    plans: Arc<ArrayQueue<QpchSlotPlan>>,
    all_on_until_chip: u64,
    config_change_until_chip: u64,
    last_committed_slot: Option<u64>,
    started: bool,
}

impl QpchPlanner {
    /// Returns `None` when the QPCH is disabled.
    pub fn new(
        settings: &QuickPagingChannelSettings,
        max_slot_cycle_index: u8,
        chip_rate_hz: u64,
        plans: Arc<ArrayQueue<QpchSlotPlan>>,
    ) -> Option<Self> {
        if !settings.enabled {
            return None;
        }
        Some(Self {
            rate: settings.indicator_rate()?,
            config_change_indicators: settings.config_change_indicators,
            chip_rate_hz,
            max_slot_cycle_index,
            plans,
            all_on_until_chip: 0,
            config_change_until_chip: 0,
            last_committed_slot: None,
            started: false,
        })
    }

    fn frame_chips(&self) -> u64 {
        self.chip_rate_hz / 50
    }

    fn slot_chips(&self) -> u64 {
        self.frame_chips() * QPCH_SLOT_FRAMES
    }

    pub fn max_slot_cycle_index(&self) -> u8 {
        self.max_slot_cycle_index
    }

    /// The paging slot start whose plan is due in the frame at `frame_chip`,
    /// or `None`.
    pub fn commit_due(&mut self, frame_chip: u64) -> Option<u64> {
        if !self.started {
            self.started = true;
            self.note_config_change(frame_chip);
        }
        let target = frame_chip + QPCH_COMMIT_LEAD_FRAMES * self.frame_chips();
        let slot = target - target % self.slot_chips();
        if target - slot >= self.frame_chips() || self.last_committed_slot == Some(slot) {
            return None;
        }
        Some(slot)
    }

    /// Chip of the commit point for the paging slot at `paging_slot_start_chip`.
    pub fn commit_chip(&self, paging_slot_start_chip: u64) -> u64 {
        paging_slot_start_chip.saturating_sub(QPCH_COMMIT_LEAD_FRAMES * self.frame_chips())
    }

    pub fn build_plan(
        &self,
        paging_slot_start_chip: u64,
        addresses: &SlotAddresses,
        force_all_on: bool,
    ) -> QpchSlotPlan {
        let slot_start_chip =
            cdma_common::paging::qpch_slot_start_chip(paging_slot_start_chip, self.chip_rate_hz);
        let mut plan = if addresses.unhashable
            || force_all_on
            || paging_slot_start_chip < self.all_on_until_chip
        {
            QpchSlotPlan::all_on(slot_start_chip)
        } else {
            let mut plan = QpchSlotPlan::new(slot_start_chip);
            let slot_start_frame = slot_start_chip / self.frame_chips();
            for &key in &addresses.hash_keys {
                let (r1, r2) = cdma_common::paging::qpch_indicator_positions_for_hash_key(
                    key,
                    slot_start_frame,
                    self.rate,
                );
                plan.set_paging(r1);
                plan.set_paging(r2);
            }
            plan
        };
        plan.config_change_on =
            self.config_change_indicators && paging_slot_start_chip < self.config_change_until_chip;
        plan
    }

    /// Queues the plan for the TX thread.
    pub fn commit(&mut self, paging_slot_start_chip: u64, plan: QpchSlotPlan) {
        self.last_committed_slot = Some(paging_slot_start_chip);
        if plan.paging_count() != 0 {
            debug!(
                "QPCH: slot at chip {} has {} paging indicators on",
                plan.slot_start_chip,
                plan.paging_count()
            );
        }
        if self.plans.force_push(plan).is_some() {
            warn!("QPCH: plan queue full, dropped the oldest plan");
        }
    }

    /// Turns every paging indicator ON for one full slot cycle, and the
    /// configuration change indicators ON for ten minutes when enabled
    /// (C.S0005-E 3.6.2.1.2).
    pub fn note_config_change(&mut self, now_chip: u64) {
        let cycle_slots = SLOTS_PER_BASE_CYCLE << self.max_slot_cycle_index;
        self.all_on_until_chip = now_chip + cycle_slots * self.slot_chips();
        if self.config_change_indicators {
            self.config_change_until_chip =
                now_chip + CONFIG_CHANGE_INDICATOR_SECONDS * self.chip_rate_hz;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHIP_RATE_HZ: u64 = 1_228_800;
    const FRAME: u64 = CHIP_RATE_HZ / 50;
    const SLOT: u64 = FRAME * 4;

    fn planner(config_change: bool) -> (QpchPlanner, Arc<ArrayQueue<QpchSlotPlan>>) {
        let plans = Arc::new(ArrayQueue::new(QPCH_PLAN_QUEUE_CAPACITY));
        let settings = QuickPagingChannelSettings {
            enabled: true,
            config_change_indicators: config_change,
            ..Default::default()
        };
        (
            QpchPlanner::new(&settings, 0, CHIP_RATE_HZ, plans.clone()).unwrap(),
            plans,
        )
    }

    #[test]
    fn commit_is_due_seven_frames_before_each_paging_slot() {
        let (mut planner, _) = planner(false);
        let due: Vec<u64> = (0..12)
            .filter_map(|frame| planner.commit_due(1000 * SLOT + frame * FRAME))
            .collect();
        assert_eq!(due, vec![1002 * SLOT, 1003 * SLOT, 1004 * SLOT]);
        assert_eq!(planner.commit_chip(1002 * SLOT), 1002 * SLOT - 7 * FRAME);
    }

    #[test]
    fn plan_sets_the_two_positions_of_each_address_after_the_start_up_cycle() {
        let (mut planner, plans) = planner(false);
        planner.commit_due(0);
        let slot = 100 * SLOT;
        let addresses = SlotAddresses {
            hash_keys: vec![cdma_common::paging::hash_key(0x12_3456, 0x155)],
            unhashable: false,
        };
        let plan = planner.build_plan(slot, &addresses, false);
        assert_eq!(plan.slot_start_chip, slot - 5 * FRAME);
        let (r1, r2) = cdma_common::paging::qpch_indicator_positions(
            0x12_3456,
            0x155,
            plan.slot_start_chip / FRAME,
            QpchIndicatorRate::Bps4800,
        );
        assert!(plan.paging_on(usize::from(r1)) && plan.paging_on(usize::from(r2)));
        assert_eq!(plan.paging_count(), 2);
        planner.commit(slot, plan);
        assert_eq!(plans.pop(), Some(plan));
        assert_eq!(planner.commit_due(slot - 7 * FRAME), None);
    }

    #[test]
    fn start_up_esn_pages_and_forced_slots_turn_every_indicator_on() {
        let (mut planner, _) = planner(false);
        planner.commit_due(0);
        let empty = SlotAddresses::default();
        assert!(planner.build_plan(15 * SLOT, &empty, false).paging_on(100));
        assert_eq!(
            planner.build_plan(17 * SLOT, &empty, false).paging_count(),
            0
        );
        let esn = SlotAddresses {
            hash_keys: Vec::new(),
            unhashable: true,
        };
        assert!(planner.build_plan(17 * SLOT, &esn, false).paging_on(7));
        assert!(planner.build_plan(17 * SLOT, &empty, true).paging_on(7));
    }

    #[test]
    fn configuration_change_indicators_follow_the_setting() {
        let (mut off, _) = planner(false);
        off.commit_due(0);
        assert!(
            !off.build_plan(20 * SLOT, &SlotAddresses::default(), false)
                .config_change_on
        );
        let (mut on, _) = planner(true);
        on.commit_due(0);
        assert!(
            on.build_plan(20 * SLOT, &SlotAddresses::default(), false)
                .config_change_on
        );
        assert!(
            !on.build_plan(601 * CHIP_RATE_HZ, &SlotAddresses::default(), false)
                .config_change_on
        );
    }
}
