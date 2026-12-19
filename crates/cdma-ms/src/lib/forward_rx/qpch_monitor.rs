use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};

use cdma_bts::phy::walsh::WalshDecoder;
use cdma_bts::receiver::pipelined::{PipelineProcessor, SampleBlock};
use cdma_common::consts::SR1_CHIPS_PER_FRAME;
use cdma_common::paging::{
    QPCH_LEAD_FRAMES, QPCH_SLOT_FRAMES, QpchIndicatorRate, compute_pgslot,
    qpch_indicator_positions, qpch_power_level_db,
};
use num_complex::Complex32;
use parking_lot::Mutex;

pub(crate) const QPCH_EVENT: &str = "ms_qpch_event";

/// Walsh function 80 of length 128 is the first Quick Paging Channel
/// (C.S0002-E §3.1.3.1.10).
const QPCH_WALSH_CODE_128: usize = 80;
const QPCH_CHIPS_PER_SYMBOL: usize = 128;
const FRAME_CHIPS: u64 = SR1_CHIPS_PER_FRAME as u64;
const SLOT_CHIPS: u64 = FRAME_CHIPS * QPCH_SLOT_FRAMES;
/// Slot cycle index 0 repeats every 16 slots (C.S0005-E §2.6.2.1.1.3).
const SLOTS_PER_MIN_CYCLE: u64 = 16;
/// An indicator counts as ON above half its announced amplitude.
const ON_THRESHOLD_FRACTION: f32 = 0.5;

/// Paging indicators of this mobile in one QPCH slot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QpchObservation {
    /// Network system time, in chips, at the start of the QPCH slot.
    pub slot_start_chip: u64,
    pub r1: u16,
    pub r2: u16,
    /// Indicator amplitudes relative to the Forward Pilot Channel.
    pub r1_level: f32,
    pub r2_level: f32,
    /// A page may follow only when both indicators are ON
    /// (C.S0005-E §2.6.2.1.1.3.2).
    pub page_indicated: bool,
}

/// QPCH parameters from the Extended System Parameters Message and the time
/// anchor of the forward stream, shared between the receiver and the monitor.
#[derive(Default)]
pub(crate) struct QpchWatch {
    enabled: AtomicBool,
    imsi_s1: AtomicU32,
    imsi_s2: AtomicU32,
    rate_field: AtomicU8,
    power_level_page: AtomicU8,
    anchor_set: AtomicBool,
    stream_anchor_chip: AtomicI64,
    network_anchor_chip: AtomicU64,
    observations: Mutex<Vec<QpchObservation>>,
}

impl QpchWatch {
    pub(crate) fn configure(&self, rate_field: Option<u8>, power_level_page: Option<u8>) {
        self.rate_field
            .store(rate_field.unwrap_or(0), Ordering::Relaxed);
        self.power_level_page
            .store(power_level_page.unwrap_or(0), Ordering::Relaxed);
        self.enabled.store(true, Ordering::Release);
    }

    pub(crate) fn set_identity(&self, imsi_s1: u32, imsi_s2: u16) {
        self.imsi_s1.store(imsi_s1, Ordering::Relaxed);
        self.imsi_s2.store(u32::from(imsi_s2), Ordering::Relaxed);
    }

    pub(crate) fn disable(&self) {
        self.enabled.store(false, Ordering::Release);
    }

    pub(crate) fn set_anchor(&self, stream_chip: u64, network_chip: u64) {
        self.stream_anchor_chip
            .store(stream_chip as i64, Ordering::Relaxed);
        self.network_anchor_chip
            .store(network_chip, Ordering::Relaxed);
        self.anchor_set.store(true, Ordering::Release);
    }

    pub(crate) fn drain(&self) -> Vec<QpchObservation> {
        std::mem::take(&mut *self.observations.lock())
    }

    fn network_chip(&self, stream_chip: usize) -> Option<u64> {
        if !self.anchor_set.load(Ordering::Acquire) {
            return None;
        }
        let offset = stream_chip as i64 - self.stream_anchor_chip.load(Ordering::Relaxed);
        self.network_anchor_chip
            .load(Ordering::Relaxed)
            .checked_add_signed(offset)
    }
}

struct SlotWatch {
    slot_start_chip: u64,
    r1: u16,
    r2: u16,
    r1_sum: Complex32,
    r2_sum: Complex32,
    pilot_energy: f32,
    symbols_seen: usize,
}

/// Despreads this mobile's two paging indicators in every QPCH slot.
pub(crate) struct QpchMonitor {
    watch: Arc<QpchWatch>,
    qpch: WalshDecoder,
    pilot: WalshDecoder,
    buffer: Vec<Complex32>,
    next_chip: Option<usize>,
    slot: Option<SlotWatch>,
}

impl QpchMonitor {
    pub(crate) fn new(watch: Arc<QpchWatch>) -> Self {
        Self {
            watch,
            qpch: WalshDecoder::new::<128>(QPCH_WALSH_CODE_128),
            pilot: WalshDecoder::new::<128>(0),
            buffer: Vec::with_capacity(QPCH_CHIPS_PER_SYMBOL),
            next_chip: None,
            slot: None,
        }
    }

    fn rate(&self) -> QpchIndicatorRate {
        QpchIndicatorRate::from_qpch_rate_field(self.watch.rate_field.load(Ordering::Relaxed))
            .unwrap_or(QpchIndicatorRate::Bps4800)
    }

    fn symbol(&mut self, network_chip: u64, chips: &[Complex32]) {
        let rate = self.rate();
        let slot_offset = (network_chip + QPCH_LEAD_FRAMES * FRAME_CHIPS) % SLOT_CHIPS;
        let slot_start_chip = network_chip - slot_offset;
        if self
            .slot
            .as_ref()
            .is_none_or(|slot| slot.slot_start_chip != slot_start_chip)
        {
            self.finish_slot();
            let (r1, r2) = qpch_indicator_positions(
                self.watch.imsi_s1.load(Ordering::Relaxed),
                self.watch.imsi_s2.load(Ordering::Relaxed) as u16,
                slot_start_chip / FRAME_CHIPS,
                rate,
            );
            self.slot = Some(SlotWatch {
                slot_start_chip,
                r1,
                r2,
                r1_sum: Complex32::default(),
                r2_sum: Complex32::default(),
                pilot_energy: 0.0,
                symbols_seen: 0,
            });
        }
        let pilot = self.pilot.process_symbol(chips);
        let value = self.qpch.process_symbol(chips) * pilot.conj();
        let indicator =
            (slot_offset as usize / QPCH_CHIPS_PER_SYMBOL) / rate.symbols_per_indicator();
        let slot = self.slot.as_mut().expect("slot set above");
        slot.symbols_seen += 1;
        if indicator == usize::from(slot.r1) {
            slot.r1_sum += value;
            slot.pilot_energy += pilot.norm_sqr();
        } else if indicator == usize::from(slot.r2) {
            slot.r2_sum += value;
        }
    }

    fn finish_slot(&mut self) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        let symbols_per_slot = SLOT_CHIPS as usize / QPCH_CHIPS_PER_SYMBOL;
        if slot.symbols_seen < symbols_per_slot || slot.pilot_energy <= 0.0 {
            return;
        }
        // Report only the QPCH slots ahead of a slot this mobile monitors at
        // SLOT_CYCLE_INDEX 0, which covers every longer slot cycle.
        let paging_slot = (slot.slot_start_chip + QPCH_LEAD_FRAMES * FRAME_CHIPS) / SLOT_CHIPS;
        let pgslot = compute_pgslot(
            self.watch.imsi_s1.load(Ordering::Relaxed),
            self.watch.imsi_s2.load(Ordering::Relaxed) as u16,
        );
        if paging_slot % SLOTS_PER_MIN_CYCLE != u64::from(pgslot) % SLOTS_PER_MIN_CYCLE {
            return;
        }
        let r1_level = slot.r1_sum.norm() / slot.pilot_energy;
        let r2_level = slot.r2_sum.norm() / slot.pilot_energy;
        let on_level = 10f32.powf(
            f32::from(qpch_power_level_db(
                self.watch.power_level_page.load(Ordering::Relaxed),
            )) / 20.0,
        );
        let threshold = on_level * ON_THRESHOLD_FRACTION;
        let observation = QpchObservation {
            slot_start_chip: slot.slot_start_chip,
            r1: slot.r1,
            r2: slot.r2,
            r1_level,
            r2_level,
            page_indicated: r1_level > threshold && r2_level > threshold,
        };
        self.watch.observations.lock().push(observation);
    }
}

impl PipelineProcessor for QpchMonitor {
    fn process_block(&mut self, mut block: SampleBlock) -> Vec<SampleBlock> {
        if !self.watch.enabled.load(Ordering::Acquire) {
            self.buffer.clear();
            self.next_chip = None;
            self.slot = None;
            return vec![block];
        }
        let mut chip = block.chip_start;
        let mut samples: &[Complex32] = &block.samples;
        if self.next_chip != Some(chip) {
            self.buffer.clear();
            self.slot = None;
        }
        self.next_chip = Some(chip + samples.len());
        while !samples.is_empty() {
            let buffered_start = chip - self.buffer.len();
            let Some(network_chip) = self.watch.network_chip(buffered_start) else {
                self.buffer.clear();
                break;
            };
            if self.buffer.is_empty() {
                let misalignment = network_chip as usize % QPCH_CHIPS_PER_SYMBOL;
                if misalignment != 0 {
                    let skip = (QPCH_CHIPS_PER_SYMBOL - misalignment).min(samples.len());
                    samples = &samples[skip..];
                    chip += skip;
                    continue;
                }
            }
            let take = (QPCH_CHIPS_PER_SYMBOL - self.buffer.len()).min(samples.len());
            self.buffer.extend_from_slice(&samples[..take]);
            samples = &samples[take..];
            chip += take;
            if self.buffer.len() == QPCH_CHIPS_PER_SYMBOL {
                let symbol = std::mem::take(&mut self.buffer);
                self.symbol(network_chip, &symbol);
                self.buffer = symbol;
                self.buffer.clear();
                if self.slot.as_ref().is_some_and(|slot| {
                    slot.symbols_seen == SLOT_CHIPS as usize / QPCH_CHIPS_PER_SYMBOL
                }) {
                    self.finish_slot();
                    block.tags.insert(QPCH_EVENT, 1);
                }
            }
        }
        vec![block]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdma_bts::phy::walsh::WalshGenerator;

    const IMSI_S1: u32 = 0x12_3456;
    const IMSI_S2: u16 = 0x155;
    const SLOT_SYMBOLS: usize = SLOT_CHIPS as usize / QPCH_CHIPS_PER_SYMBOL;

    /// Chips of pilot plus a QPCH that keys ON the indicators in `on`.
    fn slot_chips(on: &[u16], level: f32) -> Vec<Complex32> {
        let rate = QpchIndicatorRate::Bps4800;
        let pilot = WalshGenerator::new::<128>(0, 1);
        let qpch = WalshGenerator::new::<128>(QPCH_WALSH_CODE_128, 1);
        let rotation = Complex32::from_polar(1.0, 0.7);
        let mut out = Vec::with_capacity(SLOT_CHIPS as usize);
        for symbol in 0..SLOT_SYMBOLS {
            let indicator = (symbol / rate.symbols_per_indicator()) as u16;
            let amplitude = if on.contains(&indicator) { level } else { 0.0 };
            let value = Complex32::new(amplitude, amplitude) * std::f32::consts::FRAC_1_SQRT_2;
            for chip in 0..QPCH_CHIPS_PER_SYMBOL {
                let p = f32::from(pilot.code()[chip]);
                let q = f32::from(qpch.code()[chip]);
                out.push((Complex32::new(p, 0.0) + value * q) * rotation);
            }
        }
        out
    }

    fn monitor_slot(on_both: bool, on_one: bool) -> QpchObservation {
        let watch = Arc::new(QpchWatch::default());
        watch.configure(Some(0), Some(2));
        watch.set_identity(IMSI_S1, IMSI_S2);
        let pgslot = u64::from(compute_pgslot(IMSI_S1, IMSI_S2));
        let slot_start_frame = (1_024 + pgslot % 16) * QPCH_SLOT_FRAMES - QPCH_LEAD_FRAMES;
        let slot_start_chip = slot_start_frame * FRAME_CHIPS;
        watch.set_anchor(0, slot_start_chip);
        let (r1, r2) = qpch_indicator_positions(
            IMSI_S1,
            IMSI_S2,
            slot_start_frame,
            QpchIndicatorRate::Bps4800,
        );
        let on: Vec<u16> = match (on_both, on_one) {
            (true, _) => vec![r1, r2],
            (false, true) => vec![r1],
            _ => vec![],
        };
        let level = 10f32.powf(-3.0 / 20.0);
        let mut monitor = QpchMonitor::new(watch.clone());
        let chips = slot_chips(&on, level);
        for (index, part) in chips.chunks(1_000).enumerate() {
            monitor.process_block(SampleBlock::new(part.to_vec(), index * 1_000));
        }
        let observations = watch.drain();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].slot_start_chip, slot_start_chip);
        assert_eq!((observations[0].r1, observations[0].r2), (r1, r2));
        observations[0]
    }

    #[test]
    fn both_indicators_on_announce_a_page() {
        let observation = monitor_slot(true, false);
        assert!(observation.page_indicated);
        assert!((observation.r1_level - 10f32.powf(-3.0 / 20.0)).abs() < 0.01);
    }

    #[test]
    fn one_indicator_on_does_not_announce_a_page() {
        assert!(!monitor_slot(false, true).page_indicated);
        assert!(!monitor_slot(false, false).page_indicated);
    }
}
