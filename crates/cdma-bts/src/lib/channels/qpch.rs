//! Forward Quick Paging Channel (C.S0002-E 3.1.3.6).
//!
//! Emits one on-off keyed QPSK symbol per 128 chips (9600 sps). Each
//! indicator is repeated over one or two symbols. The indicators of a slot
//! come from plans the LAC thread commits ahead of time through a lock-free
//! queue, so the TX thread never waits on paging state.

use std::f32::consts::FRAC_1_SQRT_2;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cdma_common::paging::{QPCH_LEAD_FRAMES, QPCH_SLOT_FRAMES, QpchIndicatorRate};
use cdma_common::time::CdmaSystemTime;
use crossbeam_queue::ArrayQueue;
use num::complex::Complex32;
use parking_lot::Mutex;

use super::Channel;
use crate::bts::qpch_planner::QpchSlotPlan;

/// Chips per QPCH modulation symbol, the length of the Walsh cover.
pub const QPCH_CHIPS_PER_SYMBOL: u64 = 128;

pub struct QpchConfig {
    pub rate: QpchIndicatorRate,
    /// Amplitude of an ON paging indicator relative to the pilot amplitude.
    pub page_amplitude: f32,
    /// Amplitude of an ON configuration change indicator relative to the pilot.
    pub config_amplitude: f32,
    pub chip_rate_hz: u64,
}

pub struct ForwardQuickPagingChannel {
    plans: Arc<ArrayQueue<QpchSlotPlan>>,
    /// TX-thread-only state, uncontended by construction.
    state: Mutex<QpchTxState>,
    missed_plans: AtomicU64,
}

struct QpchTxState {
    config: QpchConfig,
    symbol_chip: u64,
    current: Option<QpchSlotPlan>,
    /// A plan popped early for a later slot.
    held: Option<QpchSlotPlan>,
}

enum Indicator {
    Paging(usize),
    Broadcast,
    ConfigChange,
}

impl ForwardQuickPagingChannel {
    pub fn new(config: QpchConfig, plans: Arc<ArrayQueue<QpchSlotPlan>>) -> Self {
        Self {
            plans,
            state: Mutex::new(QpchTxState {
                config,
                symbol_chip: 0,
                current: None,
                held: None,
            }),
            missed_plans: AtomicU64::new(0),
        }
    }

    /// Sets the chip of the first emitted symbol, a multiple of 128 chips.
    pub fn align_to_chip(&self, chip: u64) {
        debug_assert!(chip.is_multiple_of(QPCH_CHIPS_PER_SYMBOL));
        let mut state = self.state.lock();
        state.symbol_chip = chip;
        state.current = None;
    }

    /// Slots that started without a committed plan and were sent all ON.
    pub fn missed_plans(&self) -> u64 {
        self.missed_plans.load(Ordering::Relaxed)
    }

    fn next_plan(&self, held: &mut Option<QpchSlotPlan>, slot_start_chip: u64) -> QpchSlotPlan {
        while let Some(plan) = held.take().or_else(|| self.plans.pop()) {
            if plan.slot_start_chip == slot_start_chip {
                return plan;
            }
            if plan.slot_start_chip > slot_start_chip {
                *held = Some(plan);
                break;
            }
        }
        self.missed_plans.fetch_add(1, Ordering::Relaxed);
        QpchSlotPlan::all_on(slot_start_chip)
    }
}

fn classify(rate: QpchIndicatorRate, indicator: usize) -> Indicator {
    let n = rate.paging_positions() as usize;
    let c = rate.reserved_per_half() as usize;
    let offset = indicator % (n + c);
    if offset < n {
        Indicator::Paging(indicator)
    } else if offset - n < c / 2 {
        Indicator::Broadcast
    } else {
        Indicator::ConfigChange
    }
}

impl Channel for ForwardQuickPagingChannel {
    fn next_block(&self, num_samples: usize, system_time: CdmaSystemTime) -> Vec<Complex32> {
        let mut out = Vec::with_capacity(num_samples);
        self.next_block_into(&mut out, num_samples, system_time);
        out
    }

    fn next_block_into(
        &self,
        out: &mut Vec<Complex32>,
        num_samples: usize,
        _system_time: CdmaSystemTime,
    ) {
        let mut state = self.state.lock();
        let frame_chips = state.config.chip_rate_hz / 50;
        let slot_chips = frame_chips * QPCH_SLOT_FRAMES;
        // QPCH slots start QPCH_LEAD_FRAMES before a paging slot, which is
        // one frame before a paging slot boundary modulo 80 ms.
        let phase_chips = (QPCH_LEAD_FRAMES * frame_chips) % slot_chips;
        out.reserve(num_samples);
        for _ in 0..num_samples {
            let slot_offset = (state.symbol_chip + phase_chips) % slot_chips;
            if slot_offset == 0 {
                let slot_start_chip = state.symbol_chip;
                let plan = self.next_plan(&mut state.held, slot_start_chip);
                state.current = Some(plan);
            }
            let rate = state.config.rate;
            let indicator =
                (slot_offset / QPCH_CHIPS_PER_SYMBOL) as usize / rate.symbols_per_indicator();
            let amplitude = match (state.current.as_ref(), classify(rate, indicator)) {
                (None, Indicator::Paging(_)) => state.config.page_amplitude,
                (Some(plan), Indicator::Paging(position)) if plan.paging_on(position) => {
                    state.config.page_amplitude
                }
                (Some(plan), Indicator::ConfigChange) if plan.config_change_on => {
                    state.config.config_amplitude
                }
                _ => 0.0,
            };
            let a = amplitude * FRAC_1_SQRT_2;
            out.push(Complex32::new(a, a));
            state.symbol_chip += QPCH_CHIPS_PER_SYMBOL;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHIP_RATE_HZ: u64 = 1_228_800;
    const FRAME: u64 = CHIP_RATE_HZ / 50;
    const SLOT: u64 = FRAME * 4;
    const SYMBOLS_PER_SLOT: usize = (SLOT / QPCH_CHIPS_PER_SYMBOL) as usize;

    fn channel(plans: Arc<ArrayQueue<QpchSlotPlan>>) -> ForwardQuickPagingChannel {
        ForwardQuickPagingChannel::new(
            QpchConfig {
                rate: QpchIndicatorRate::Bps4800,
                page_amplitude: 1.0,
                config_amplitude: 0.5,
                chip_rate_hz: CHIP_RATE_HZ,
            },
            plans,
        )
    }

    fn on_symbols(block: &[Complex32]) -> Vec<usize> {
        block
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (s.norm() > 0.0).then_some(i))
            .collect()
    }

    #[test]
    fn planned_indicators_are_the_only_energy_in_the_slot() {
        let plans = Arc::new(ArrayQueue::new(4));
        let qpch_slot = 10 * SLOT + 3 * FRAME;
        let mut plan = QpchSlotPlan::new(qpch_slot);
        plan.set_paging(5);
        plan.set_paging(200);
        plans.push(plan).unwrap();
        let channel = channel(plans);
        channel.align_to_chip(qpch_slot);
        let block = channel.next_block(SYMBOLS_PER_SLOT, chrono::Utc::now());
        assert_eq!(on_symbols(&block), vec![10, 11, 400, 401]);
        assert_eq!(channel.missed_plans(), 0);
        assert!((block[10].norm() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_missing_plan_sends_every_paging_indicator_on() {
        let plans = Arc::new(ArrayQueue::new(4));
        let qpch_slot = 10 * SLOT + 3 * FRAME;
        let channel = channel(plans);
        channel.align_to_chip(qpch_slot);
        let block = channel.next_block(SYMBOLS_PER_SLOT, chrono::Utc::now());
        assert_eq!(on_symbols(&block).len(), 2 * 188 * 2);
        assert_eq!(channel.missed_plans(), 1);
    }

    #[test]
    fn configuration_change_indicators_end_each_half() {
        let plans = Arc::new(ArrayQueue::new(4));
        let qpch_slot = 10 * SLOT + 3 * FRAME;
        let mut plan = QpchSlotPlan::new(qpch_slot);
        plan.config_change_on = true;
        plans.push(plan).unwrap();
        let channel = channel(plans);
        channel.align_to_chip(qpch_slot);
        let block = channel.next_block(SYMBOLS_PER_SLOT, chrono::Utc::now());
        assert_eq!(
            on_symbols(&block),
            vec![380, 381, 382, 383, 764, 765, 766, 767]
        );
        assert!((block[380].norm() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn stale_plans_are_discarded() {
        let plans = Arc::new(ArrayQueue::new(4));
        let qpch_slot = 10 * SLOT + 3 * FRAME;
        plans.push(QpchSlotPlan::all_on(qpch_slot - SLOT)).unwrap();
        plans.push(QpchSlotPlan::new(qpch_slot)).unwrap();
        let channel = channel(plans);
        channel.align_to_chip(qpch_slot);
        let block = channel.next_block(SYMBOLS_PER_SLOT, chrono::Utc::now());
        assert!(on_symbols(&block).is_empty());
        assert_eq!(channel.missed_plans(), 0);
    }
}
