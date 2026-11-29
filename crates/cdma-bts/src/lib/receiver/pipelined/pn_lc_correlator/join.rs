//! Acquisition of a 64-ary Walsh traffic channel that is already transmitting.
//!
//! Without a preamble the despread signal is a different Walsh function every
//! symbol, so a coherent sum over the search window finds nothing. Each delay
//! is scored by how many Walsh symbols have one correlation far above the rest,
//! which also holds when a low-rate frame gates most of its power control
//! groups off.

use num_complex::Complex32;

use cdma_common::consts::{RC1_PN_CHIPS_PER_WALSH_CHIP, RC1_WALSH_CHIPS_PER_SYMBOL};

use super::PnLcCorrelator;
use super::config::TrafficJoinConfig;

const WALSH_SYMBOL_CHIPS: usize = RC1_PN_CHIPS_PER_WALSH_CHIP * RC1_WALSH_CHIPS_PER_SYMBOL;

/// A Walsh symbol counts toward a delay when its strongest correlation is
/// this many times the mean of the other 63. Noise alone exceeds it in about
/// one symbol per thousand.
const SYMBOL_HIT_RATIO: f32 = 11.0;
const MIN_SYMBOL_HITS: u32 = 8;
/// Factor by which the winning delay must lead the best delay more than a
/// chip away.
const HIT_DOMINANCE: u32 = 3;
/// Symbols after which an undecided count restarts, so stray noise hits never
/// add up to a detection.
const ACCUMULATION_SYMBOLS: u32 = 1024;
pub(super) const SCAN_INTERVAL_WINDOWS: u64 = 2;

pub(super) struct JoinScan {
    delays: Vec<i32>,
    hits: Vec<u32>,
    energy: Vec<f32>,
    symbols: u32,
    scratch: ScanScratch,
}

/// Per-window buffers, reused from one scan to the next.
#[derive(Default)]
struct ScanScratch {
    /// Sample phase, first chip and PN phase of each delay.
    geometry: Vec<(usize, usize, usize)>,
    /// One chip-rate stream per sample phase, real and imaginary parts apart.
    phase_re: Vec<Vec<f32>>,
    phase_im: Vec<Vec<f32>>,
    /// PN reference times long code sign, from the earliest chip any delay
    /// needs.
    code_re: Vec<f32>,
    code_im: Vec<f32>,
}

pub(super) struct JoinDetection {
    pub(super) delay_samples: i32,
    pub(super) hits: u32,
    pub(super) runner_up_hits: u32,
}

impl JoinScan {
    pub(super) fn new(join: TrafficJoinConfig, oversample: usize) -> Self {
        let step = (oversample / 2).max(1);
        let delays: Vec<i32> = (join.delay_min_samples..=join.delay_max_samples)
            .step_by(step)
            .collect();
        Self {
            hits: vec![0; delays.len()],
            energy: vec![0.0; delays.len()],
            delays,
            symbols: 0,
            scratch: ScanScratch::default(),
        }
    }

    fn reset(&mut self) {
        self.hits.fill(0);
        self.energy.fill(0.0);
        self.symbols = 0;
    }

    fn decide(&self, oversample: usize) -> Option<JoinDetection> {
        let best = (0..self.delays.len()).max_by(|&a, &b| {
            self.hits[a]
                .cmp(&self.hits[b])
                .then(self.energy[a].total_cmp(&self.energy[b]))
        })?;
        let runner_up_hits = self
            .delays
            .iter()
            .zip(&self.hits)
            .filter(|(delay, _)| (**delay - self.delays[best]).unsigned_abs() as usize > oversample)
            .map(|(_, hits)| *hits)
            .max()
            .unwrap_or(0);
        (self.hits[best] >= MIN_SYMBOL_HITS
            && self.hits[best] >= HIT_DOMINANCE * runner_up_hits.max(1))
        .then_some(JoinDetection {
            delay_samples: self.delays[best],
            hits: self.hits[best],
            runner_up_hits,
        })
    }
}

type WalshBins = [f32; RC1_WALSH_CHIPS_PER_SYMBOL];

fn fast_walsh_transform(bins: &mut WalshBins) {
    let mut span = 1;
    while span < RC1_WALSH_CHIPS_PER_SYMBOL {
        for block in bins.chunks_exact_mut(span * 2) {
            let (low, high) = block.split_at_mut(span);
            for (low, high) in low.iter_mut().zip(high.iter_mut()) {
                let (a, b) = (*low, *high);
                *low = a + b;
                *high = a - b;
            }
        }
        span *= 2;
    }
}

/// Strongest of the 64 Walsh correlations of one symbol whose Walsh chip sums
/// are `re` and `im`, and its ratio to the mean of the other 63.
fn walsh_bins_peak(re: &mut WalshBins, im: &mut WalshBins) -> (f32, f32) {
    fast_walsh_transform(re);
    fast_walsh_transform(im);
    let (mut peak, mut total) = (0.0f32, 0.0f32);
    for (re, im) in re.iter().zip(im.iter()) {
        let energy = re * re + im * im;
        peak = peak.max(energy);
        total += energy;
    }
    let others = (total - peak) / (RC1_WALSH_CHIPS_PER_SYMBOL - 1) as f32;
    (peak, peak / others.max(f32::MIN_POSITIVE))
}

/// Strongest of the 64 Walsh correlations of one symbol, and its ratio to the
/// mean of the other 63.
fn walsh_symbol_peak(chips: &[Complex32]) -> (f32, f32) {
    debug_assert_eq!(chips.len(), WALSH_SYMBOL_CHIPS);
    let mut re = [0.0; RC1_WALSH_CHIPS_PER_SYMBOL];
    let mut im = [0.0; RC1_WALSH_CHIPS_PER_SYMBOL];
    for ((re, im), walsh_chip) in re
        .iter_mut()
        .zip(im.iter_mut())
        .zip(chips.chunks_exact(RC1_PN_CHIPS_PER_WALSH_CHIP))
    {
        let sum: Complex32 = walsh_chip.iter().sum();
        (*re, *im) = (sum.re, sum.im);
    }
    walsh_bins_peak(&mut re, &mut im)
}

/// Walsh symbol peaks of `samples` despread by `code`, both chip-aligned
/// split complex streams. The first symbol starts `lead` chips in.
fn split_walsh_symbol_peaks(
    samples: (&[f32], &[f32]),
    code: (&[f32], &[f32]),
    lead: usize,
    mut on_symbol: impl FnMut(f32, f32),
) -> u32 {
    let len = samples.0.len().min(code.0.len());
    let symbols = len.saturating_sub(lead) / WALSH_SYMBOL_CHIPS;
    for symbol in 0..symbols {
        let start = lead + symbol * WALSH_SYMBOL_CHIPS;
        let end = start + WALSH_SYMBOL_CHIPS;
        let (s_re, s_im) = (&samples.0[start..end], &samples.1[start..end]);
        let (c_re, c_im) = (&code.0[start..end], &code.1[start..end]);
        let mut re = [0.0; RC1_WALSH_CHIPS_PER_SYMBOL];
        let mut im = [0.0; RC1_WALSH_CHIPS_PER_SYMBOL];
        for (walsh_chip, (re, im)) in re.iter_mut().zip(im.iter_mut()).enumerate() {
            let chips = walsh_chip * RC1_PN_CHIPS_PER_WALSH_CHIP
                ..(walsh_chip + 1) * RC1_PN_CHIPS_PER_WALSH_CHIP;
            for chip in chips {
                *re += s_re[chip] * c_re[chip] - s_im[chip] * c_im[chip];
                *im += s_re[chip] * c_im[chip] + s_im[chip] * c_re[chip];
            }
        }
        let (peak, ratio) = walsh_bins_peak(&mut re, &mut im);
        on_symbol(peak, ratio);
    }
    symbols as u32
}

/// Peak energy and peak ratio of every whole Walsh symbol in `pn_despread`,
/// whose first chip is transmit chip `first_tx_chip`. `lc_signs` starts at the
/// same chip.
pub(super) fn walsh_symbol_peaks<'a>(
    pn_despread: &'a [Complex32],
    lc_signs: &'a [f32],
    first_tx_chip: usize,
) -> impl Iterator<Item = (f32, f32)> + 'a {
    let lead = (WALSH_SYMBOL_CHIPS - first_tx_chip % WALSH_SYMBOL_CHIPS) % WALSH_SYMBOL_CHIPS;
    let usable = pn_despread.len().min(lc_signs.len());
    let symbols = usable.saturating_sub(lead) / WALSH_SYMBOL_CHIPS;
    (0..symbols).map(move |symbol| {
        let start = lead + symbol * WALSH_SYMBOL_CHIPS;
        let mut chips = [Complex32::new(0.0, 0.0); WALSH_SYMBOL_CHIPS];
        for (index, chip) in chips.iter_mut().enumerate() {
            *chip = pn_despread[start + index] * lc_signs[start + index];
        }
        walsh_symbol_peak(&chips)
    })
}

impl JoinScan {
    /// Scores every delay over one window and returns the Walsh symbols one
    /// delay spans, or `None` when the window cannot be scored.
    /// `on_symbol` receives each symbol's delay index, peak and ratio.
    ///
    /// Despreading delay `d` reads samples `k * os + d mod os` against the PN
    /// and long code at chip `expected_chip(d) + k`, and `expected_chip`
    /// moves one chip per chip of delay. So every delay reads a chip-rate
    /// stream of one sample phase against one shared code product, offset by
    /// whole chips.
    fn scan_window(
        &mut self,
        corr: &PnLcCorrelator,
        window: &[Complex32],
        window_offset: usize,
        mut on_symbol: impl FnMut(usize, f32, f32),
    ) -> Option<u32> {
        let n_chips = corr.cfg.coherent_chips;
        let os = corr.cfg.oversample;
        let period = corr.phase_period;
        let scratch = &mut self.scratch;

        scratch.geometry.clear();
        let mut code_start: Option<(usize, usize)> = None;
        for &delay in &self.delays {
            let geometry = corr.verify_geometry(delay, window_offset);
            let phase = geometry.verify_delay as usize;
            scratch
                .geometry
                .push((phase, geometry.expected_chip, geometry.base_phase));
            if code_start.is_none_or(|(chip, _)| geometry.expected_chip < chip) {
                code_start = Some((geometry.expected_chip, geometry.base_phase));
            }
        }
        let (first_chip, first_pn_phase) = code_start?;
        let last_chip = scratch.geometry.iter().map(|g| g.1).max()?;
        // The shared code product holds only when PN phase and chip move
        // together, which fails while expected_chip is clamped at zero.
        if scratch.geometry.iter().any(|&(_, chip, pn_phase)| {
            pn_phase != (first_pn_phase + (chip - first_chip) * os) % period
        }) {
            return None;
        }

        let code_len = last_chip - first_chip + n_chips;
        let lc_signs = corr.i_lc_signs_from(first_chip, code_len);
        scratch.code_re.clear();
        scratch.code_im.clear();
        let mut pn_index = first_pn_phase;
        for sign in &lc_signs {
            let pn = corr.pn_fft_seq[pn_index];
            scratch.code_re.push(pn.re * sign);
            scratch.code_im.push(pn.im * sign);
            pn_index += os;
            if pn_index >= period {
                pn_index -= period;
            }
        }

        scratch.phase_re.resize_with(os, Vec::new);
        scratch.phase_im.resize_with(os, Vec::new);
        for phase in 0..os {
            if !scratch.geometry.iter().any(|g| g.0 == phase) {
                continue;
            }
            let (re, im) = (&mut scratch.phase_re[phase], &mut scratch.phase_im[phase]);
            re.clear();
            im.clear();
            for sample in window.iter().skip(phase).step_by(os).take(n_chips) {
                re.push(sample.re);
                im.push(sample.im);
            }
        }

        let mut window_symbols = 0;
        for (index, &(phase, chip, _)) in scratch.geometry.iter().enumerate() {
            let offset = chip - first_chip;
            let lead = (WALSH_SYMBOL_CHIPS - chip % WALSH_SYMBOL_CHIPS) % WALSH_SYMBOL_CHIPS;
            let (hits, energy) = (&mut self.hits[index], &mut self.energy[index]);
            window_symbols = split_walsh_symbol_peaks(
                (&scratch.phase_re[phase], &scratch.phase_im[phase]),
                (&scratch.code_re[offset..], &scratch.code_im[offset..]),
                lead,
                |peak, ratio| {
                    on_symbol(index, peak, ratio);
                    if ratio >= SYMBOL_HIT_RATIO {
                        *hits += 1;
                        *energy += peak;
                    }
                },
            );
        }
        Some(window_symbols)
    }
}

impl PnLcCorrelator {
    /// Adds the window at `range` of the sample buffer to the per-delay symbol
    /// counts and returns a delay once it clearly leads.
    pub(super) fn run_join_scan(
        &mut self,
        range: std::ops::Range<usize>,
        window_offset: usize,
    ) -> Option<JoinDetection> {
        let mut scan = self.join_scan.take()?;
        let window_symbols =
            scan.scan_window(self, &self.buffer[range], window_offset, |_, _, _| {});
        let detection = window_symbols.and_then(|symbols| {
            scan.symbols += symbols;
            let detection = scan.decide(self.cfg.oversample);
            if detection.is_some() || scan.symbols >= ACCUMULATION_SYMBOLS {
                scan.reset();
            }
            detection
        });
        self.join_scan = Some(scan);
        detection
    }

    /// Sum of Walsh symbol peak energies over the window, as a fraction of the
    /// window's energy after long code removal.
    pub(super) fn walsh_symbol_score(
        &self,
        pn_despread: &[Complex32],
        first_tx_chip: usize,
    ) -> f32 {
        let lc_signs = self.i_lc_signs_from(first_tx_chip, pn_despread.len());
        let peak_sum: f32 = walsh_symbol_peaks(pn_despread, &lc_signs, first_tx_chip)
            .map(|(peak, _)| peak)
            .sum();
        let energy: f32 = pn_despread.iter().map(Complex32::norm_sqr).sum();
        peak_sum / (energy * WALSH_SYMBOL_CHIPS as f32).max(f32::MIN_POSITIVE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clean_walsh_symbol_puts_all_its_energy_in_one_correlation() {
        let walsh = crate::phy::walsh::WalshGenerator::new::<RC1_WALSH_CHIPS_PER_SYMBOL>(37, 1);
        let chips: Vec<Complex32> = walsh
            .code()
            .iter()
            .flat_map(|&chip| {
                let level = f32::from(chip);
                [Complex32::new(level, 0.5 * level); RC1_PN_CHIPS_PER_WALSH_CHIP]
            })
            .collect();
        let (peak, ratio) = walsh_symbol_peak(&chips);
        let expected = Complex32::new(1.0, 0.5).norm_sqr() * (WALSH_SYMBOL_CHIPS as f32).powi(2);
        assert!((peak - expected).abs() / expected < 1e-4, "peak {peak}");
        assert!(ratio > 1e6, "ratio {ratio}");
    }

    #[test]
    fn symbols_start_on_a_multiple_of_the_symbol_length() {
        let lead = 100;
        let first_tx_chip = WALSH_SYMBOL_CHIPS * 7 - lead;
        let mut despread = vec![Complex32::new(0.0, 0.0); lead];
        despread.extend(std::iter::repeat_n(
            Complex32::new(1.0, 0.0),
            WALSH_SYMBOL_CHIPS * 2 + 50,
        ));
        let signs = vec![1.0; despread.len()];
        let peaks: Vec<_> = walsh_symbol_peaks(&despread, &signs, first_tx_chip).collect();
        assert_eq!(peaks.len(), 2);
        for (peak, _) in peaks {
            assert_eq!(peak, (WALSH_SYMBOL_CHIPS as f32).powi(2));
        }
    }

    fn join_correlator(join: TrafficJoinConfig) -> PnLcCorrelator {
        let mut corr = PnLcCorrelator::new(
            super::super::config::PnLcConfig::default_4x().with_traffic_join(Some(join)),
            super::super::LongCodeGenerator::new_access_channel_with_state(
                0,
                0,
                0,
                0,
                0x2A5_5A5A_5A5A,
            ),
            Box::new(Vec::new),
        );
        corr.absolute_origin_sample = Some(987_654_321);
        corr
    }

    fn test_window(len: usize) -> Vec<Complex32> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let re = (state & 0xFFFF) as f32 / 32768.0 - 1.0;
                let im = ((state >> 16) & 0xFFFF) as f32 / 32768.0 - 1.0;
                Complex32::new(re, im)
            })
            .collect()
    }

    /// The per-delay despread of the general verify path, followed by
    /// `walsh_symbol_peaks`.
    fn reference_symbol_stats(
        corr: &PnLcCorrelator,
        delays: &[i32],
        window: &[Complex32],
        window_offset: usize,
    ) -> Vec<Vec<(f32, f32)>> {
        let n_chips = corr.cfg.coherent_chips;
        delays
            .iter()
            .map(|&delay| {
                let geometry = corr.verify_geometry(delay, window_offset);
                let despread = corr.pn_despread_with_reference(
                    &corr.pn_fft_seq,
                    window,
                    geometry.verify_delay,
                    geometry.base_phase,
                    n_chips,
                );
                let signs = corr.i_lc_signs_from(geometry.expected_chip, n_chips);
                walsh_symbol_peaks(&despread, &signs, geometry.expected_chip).collect()
            })
            .collect()
    }

    #[test]
    fn the_scan_matches_the_general_despread_at_every_delay() {
        let join = TrafficJoinConfig {
            delay_min_samples: 400,
            delay_max_samples: 656,
        };
        let corr = join_correlator(join);
        let os = corr.cfg.oversample;
        let window = test_window(corr.cfg.coherent_chips * os);
        let mut scan = JoinScan::new(join, os);
        for window_offset in [0, 8192 * 3 + 1, 8192 * 7 + 3] {
            let expected = reference_symbol_stats(&corr, &scan.delays, &window, window_offset);
            let mut got = vec![Vec::new(); scan.delays.len()];
            scan.scan_window(&corr, &window, window_offset, |index, peak, ratio| {
                got[index].push((peak, ratio));
            })
            .expect("window can be scored");
            for (delay, (got, expected)) in scan.delays.iter().zip(got.iter().zip(&expected)) {
                assert_eq!(got.len(), expected.len(), "delay {delay}");
                for ((peak, ratio), (want_peak, want_ratio)) in got.iter().zip(expected) {
                    assert!(
                        (peak - want_peak).abs() <= 1e-3 * want_peak.max(1.0),
                        "delay {delay} offset {window_offset}: peak {peak} vs {want_peak}"
                    );
                    assert!(
                        (ratio - want_ratio).abs() <= 1e-3 * want_ratio,
                        "delay {delay} offset {window_offset}: ratio {ratio} vs {want_ratio}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn join_scan_cost() {
        let join = TrafficJoinConfig {
            delay_min_samples: 400,
            delay_max_samples: 400 + 64 * 4,
        };
        let corr = join_correlator(join);
        let os = corr.cfg.oversample;
        let window = test_window(corr.cfg.coherent_chips * os);
        let mut scan = JoinScan::new(join, os);
        let scans_per_second = cdma_common::consts::SR1_CHIP_RATE_HZ as usize
            / corr.cfg.coherent_chips
            / SCAN_INTERVAL_WINDOWS as usize;
        let started = std::time::Instant::now();
        for scan_index in 0..scans_per_second {
            scan.scan_window(&corr, &window, scan_index * 8192, |_, _, _| {});
        }
        let elapsed = started.elapsed().as_secs_f64();
        println!(
            "join scan: {} delays, {scans_per_second} scans in {elapsed:.3} s = {:.1}% of one core",
            scan.delays.len(),
            elapsed * 100.0
        );
    }

    #[test]
    fn the_winner_must_lead_delays_more_than_a_chip_away() {
        let join = TrafficJoinConfig {
            delay_min_samples: 0,
            delay_max_samples: 40,
        };
        let mut scan = JoinScan::new(join, 4);
        let at =
            |scan: &JoinScan, delay: i32| scan.delays.iter().position(|d| *d == delay).unwrap();
        let (winner, neighbor, far) = (at(&scan, 20), at(&scan, 22), at(&scan, 32));
        scan.hits[winner] = MIN_SYMBOL_HITS;
        scan.hits[neighbor] = MIN_SYMBOL_HITS - 1;
        assert_eq!(scan.decide(4).map(|d| d.delay_samples), Some(20));
        scan.hits[far] = MIN_SYMBOL_HITS / 2;
        assert!(scan.decide(4).is_none());
    }
}
