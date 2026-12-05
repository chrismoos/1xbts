//! Measures the TX-to-RX loop delay of a radio through `sdr-hal`.
//!
//! A chirp is scheduled on TX at a device time and found in the RX stream by
//! cross-correlation. The delay is the RX timestamp the chirp arrives at minus
//! the TX timestamp it was scheduled for, so it includes every stage between
//! the two timestamps: the driver, a radio daemon and its filters when the
//! config is a network radio, the converters and the RF path.
//!
//! The radio is opened from a BTS radio config, the way the BTS opens it. The
//! RF loop needs a cable with an attenuator, or TX-to-RX leakage over the air.
//!
//! ```sh
//! cargo run --release -p cdma-bts --bin calibrate_rx_delay -- \
//!   --config config/radio_uhd_b210_native.json
//! ```
//!
//! Through a radio daemon, with the device clock the direct config uses:
//! ```sh
//! cargo run --release -p cdma-bts --bin calibrate_rx_delay -- \
//!   --config config/radio_network.json --master-clock-rate 39321600
//! ```
//!
//! The delay at every device clock rate the sample rate divides, with a fit
//! of its fixed, per-clock-cycle and per-sample parts:
//! ```sh
//! cargo run --release -p cdma-bts --bin calibrate_rx_delay -- \
//!   --config config/radio_uhd_b210_native.json --sweep \
//!   --sweep-sample-rates 4915200,2457600
//! ```
//!
//! Timing of a continuous stream across a transmit underflow:
//! ```sh
//! cargo run --release -p cdma-bts --bin calibrate_rx_delay -- \
//!   --config config/radio_uhd_b210_native.json --stream-underflow-test
//! ```

use std::{path::PathBuf, thread, time::Duration};

use cdma_bts::bts::config::load_radio_from_path;
use clap::Parser;
use num_complex::Complex32;
use sdr_hal::loop_delay::{self, MeasureSettings};
use sdr_hal::{DeviceTime, RadioRx, RadioTx, Schedule, TxCapability, TxMetadata};

type CliResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Parser, Debug, Clone)]
#[command(
    author,
    version,
    about = "Measure the TX-to-RX loop delay of a radio through sdr-hal."
)]
struct Cli {
    /// BTS radio config JSON. Gains are not taken from it: the low
    /// `--tx-gain-db` and `--rx-gain-db` defaults apply, so a cabled loop
    /// cannot overload the receiver.
    #[arg(long, value_name = "PATH")]
    config: PathBuf,

    /// TX and RX center frequency in Hz.
    #[arg(long, default_value_t = 870_000_000)]
    tx_freq_hz: usize,

    /// Sample rate in Hz, for TX and RX.
    #[arg(long, default_value_t = 4_915_200)]
    sample_rate_hz: usize,

    /// Analog bandwidth in Hz.
    #[arg(long, default_value_t = 4_000_000)]
    bandwidth_hz: usize,

    /// TX gain in dB. A radio that does not let the client set it keeps its own.
    #[arg(long, default_value_t = 20.0)]
    tx_gain_db: f64,

    /// RX gain in dB. A radio that does not let the client set it keeps its own.
    #[arg(long, default_value_t = 20.0)]
    rx_gain_db: f64,

    /// Schedule each TX burst this many milliseconds in the future.
    #[arg(long, default_value_t = 50)]
    tx_lead_ms: u64,

    /// Listen for this many milliseconds after the scheduled TX time.
    #[arg(long, default_value_t = 50)]
    listen_ms: u64,

    /// Number of measurement rounds. The lowest and highest are dropped.
    #[arg(long, default_value_t = 8)]
    repeats: usize,

    /// Length of the calibration chirp in samples.
    #[arg(long, default_value_t = 8192)]
    chirp_len: usize,

    /// Silent samples sent after the chirp, so a USB radio flushes the burst.
    #[arg(long, default_value_t = 8192)]
    tx_pad_samples: usize,

    /// Required peak-to-noise ratio in dB to accept a round.
    #[arg(long, default_value_t = 6.0)]
    min_snr_db: f64,

    /// Emit machine-readable JSON instead of a human-readable summary.
    #[arg(long)]
    json: bool,

    /// Diagnostic: transmit the chirp in an untimed loop until Ctrl-C.
    #[arg(long)]
    tx_loop: bool,

    /// Diagnostic: transmit a continuous tone at this baseband frequency in
    /// Hz. Implies --tx-loop.
    #[arg(long)]
    tx_tone_hz: Option<f64>,

    /// Transmit a continuous timed stream the way the base station does and
    /// measure the delay in three phases: before a forced underflow, after
    /// it, and after the burst is ended and restarted. `--repeats` sets the
    /// measurements per phase.
    #[arg(long)]
    stream_underflow_test: bool,

    /// How far ahead of device time the continuous stream is written.
    #[arg(long, default_value_t = 30)]
    stream_lead_ms: u64,

    /// How long the continuous stream is starved to force the underflow.
    /// When omitted, the lead plus 5 ms is used.
    #[arg(long)]
    stall_ms: Option<u64>,

    /// Measure the delay at each device clock rate that is a whole multiple
    /// of the sample rate, then fit the delay as a fixed time plus a number
    /// of clock cycles plus a number of samples. The radio is reopened for
    /// each point.
    #[arg(long)]
    sweep: bool,

    /// Times the sweep measures every point. Each pass reopens the radio, so
    /// two or more show how far the delay moves from one open to the next.
    #[arg(long, default_value_t = 1)]
    sweep_passes: usize,

    /// Sample rates the sweep covers, in Hz. When omitted, `--sample-rate-hz`
    /// is the only one. Two or more are needed to separate the per-sample
    /// part of the delay from the fixed part.
    #[arg(long, value_delimiter = ',')]
    sweep_sample_rates: Vec<usize>,

    /// Clock rates the sweep covers, in Hz. When omitted, every whole
    /// multiple of the sample rate from `--sweep-min-clock-hz` to
    /// `--sweep-max-clock-hz` is used.
    #[arg(long, value_delimiter = ',')]
    sweep_clock_rates: Vec<u64>,

    /// Lowest clock rate of the sweep. The default is the B200 minimum.
    #[arg(long, default_value_t = 5_000_000)]
    sweep_min_clock_hz: u64,

    /// Highest clock rate of the sweep. The default is the B200 maximum.
    #[arg(long, default_value_t = 61_440_000)]
    sweep_max_clock_hz: u64,

    /// Device clock rate in Hz. Sets `master_clock_rate` of a `uhd` config
    /// and `tick_rate` of a `network` config. When omitted, the config's
    /// value applies. The delay depends on it, so compare runs at one rate.
    #[arg(long)]
    master_clock_rate: Option<u64>,
}

const KIND_FIELD: &str = "kind";
const TX_GAIN_FIELD: &str = "tx_gain_db";
const RX_GAIN_FIELD: &str = "rx_gain_db";
/// Backends with whole-dB gain settings.
const INTEGER_GAIN_KINDS: [&str; 2] = ["lime", "blade_rf"];

fn clock_rate_field(kind: &str) -> Option<&'static str> {
    match kind {
        "uhd" => Some("master_clock_rate"),
        "network" => Some("tick_rate"),
        _ => None,
    }
}

/// Applies the command-line gains and clock rate to a serialized device
/// config. A gain is written only where the device config has the field.
fn override_device(
    mut device: serde_json::Value,
    tx_gain_db: f64,
    rx_gain_db: f64,
    clock_rate: Option<u64>,
) -> CliResult<serde_json::Value> {
    let kind = device[KIND_FIELD].as_str().unwrap_or_default().to_string();
    let gain = |gain_db: f64| {
        if INTEGER_GAIN_KINDS.contains(&kind.as_str()) {
            serde_json::json!(gain_db.round() as i64)
        } else {
            serde_json::json!(gain_db)
        }
    };
    let fields = device
        .as_object_mut()
        .ok_or("the radio config is not a JSON object")?;
    for (field, gain_db) in [(TX_GAIN_FIELD, tx_gain_db), (RX_GAIN_FIELD, rx_gain_db)] {
        if fields.contains_key(field) {
            fields.insert(field.to_string(), gain(gain_db));
        }
    }
    if let Some(clock_rate) = clock_rate {
        let field = clock_rate_field(&kind).ok_or_else(|| {
            format!("--master-clock-rate does not apply to a `{kind}` radio config")
        })?;
        fields.insert(field.to_string(), serde_json::json!(clock_rate));
    }
    Ok(device)
}

/// Cumulative transmit fault counts the radio reports.
#[derive(Clone, Copy, Default)]
struct TxFaults([u64; TX_FAULT_NAMES.len()]);

const TX_FAULT_NAMES: [&str; 5] = [
    "underflow",
    "late packet",
    "sequence error",
    "dropped packet",
    "other",
];

impl TxFaults {
    /// Faults counted since `earlier`, by name.
    fn since(&self, earlier: &Self) -> Vec<(&'static str, u64)> {
        TX_FAULT_NAMES
            .iter()
            .zip(self.0.iter().zip(earlier.0))
            .map(|(name, (now, before))| (*name, now.saturating_sub(before)))
            .filter(|(_, count)| *count > 0)
            .collect()
    }
}

struct Radio {
    tx: Box<dyn RadioTx>,
    rx: Box<dyn RadioRx>,
    ends_bursts: bool,
}

impl Radio {
    fn open(cli: &Cli) -> CliResult<Self> {
        let radio_config = load_radio_from_path(&cli.config)?;
        let mut config = radio_config.hardware_config()?;
        config.device = serde_json::from_value(override_device(
            serde_json::to_value(&config.device)?,
            cli.tx_gain_db,
            cli.rx_gain_db,
            cli.master_clock_rate,
        )?)?;
        config.tx_sample_rate_hz = cli.sample_rate_hz;
        config.tx_bandwidth_hz = Some(cli.bandwidth_hz);
        config.rx_sample_rate_hz = Some(cli.sample_rate_hz);
        config.rx_bandwidth_hz = Some(cli.bandwidth_hz);

        eprintln!(
            "Radio: {} ({})",
            radio_config.kind_name(),
            cli.config.display()
        );
        let mut radio = config.open()?;
        match radio.set_tx_gain(cli.tx_gain_db) {
            Ok(applied) => eprintln!("TX gain: {applied} dB"),
            Err(error) => eprintln!("TX gain: left as the radio has it ({error})"),
        }
        let (mut tx, rx) = radio.split()?;
        let mut rx = rx.ok_or("the radio config has no RX")?;
        tx.set_tx_frequency_hz(cli.tx_freq_hz as f64)?;
        rx.set_rx_frequency(cli.tx_freq_hz as f64)?;
        match rx.set_rx_gain(cli.rx_gain_db) {
            Ok(()) => eprintln!("RX gain: {} dB", cli.rx_gain_db),
            Err(error) => eprintln!("RX gain: left as the radio has it ({error})"),
        }
        if tx.tick_rate() != rx.tick_rate() {
            return Err(format!(
                "TX counts {} ticks/s and RX {} ticks/s, and the delay needs one clock",
                tx.tick_rate(),
                rx.tick_rate()
            )
            .into());
        }
        let capabilities = tx.capabilities();
        if !capabilities.supports(TxCapability::TimedSamples) {
            return Err("the radio cannot schedule TX samples by timestamp".into());
        }
        eprintln!(
            "Frequency: {} Hz  TX rate: {} Hz  RX rate: {} Hz  bandwidth: {} Hz",
            cli.tx_freq_hz,
            tx.tx_sample_rate_hz(),
            rx.rx_sample_rate_hz(),
            cli.bandwidth_hz
        );
        eprintln!("Tick rate: {} ticks/s", tx.tick_rate());
        if let Some(delay_ns) = tx.rx_to_tx_delay_ns() {
            eprintln!("Radio reports rx_to_tx_delay_ns={delay_ns} (not applied here)");
        }
        Ok(Self {
            tx,
            rx,
            ends_bursts: capabilities.supports(TxCapability::BurstEnd),
        })
    }

    fn tick_rate(&self) -> u64 {
        self.tx.tick_rate()
    }

    fn activate_tx(&mut self) -> CliResult<()> {
        Ok(self.tx.enable_transmit(true)?)
    }

    fn activate_rx(&mut self) -> CliResult<()> {
        Ok(self.rx.rx_activate(None)?)
    }

    fn deactivate_tx(&mut self) -> CliResult<()> {
        Ok(self.tx.enable_transmit(false)?)
    }

    fn deactivate_rx(&mut self) -> CliResult<()> {
        Ok(self.rx.stop()?)
    }

    fn send_untimed(&mut self, samples: &[Complex32]) -> CliResult<()> {
        Ok(self.tx.transmit(samples)?)
    }

    /// Writes the next samples of a continuous timed stream.
    fn send_stream(&mut self, samples: &[Complex32], tick: u64) -> CliResult<()> {
        Ok(self.tx.write_all(
            samples,
            TxMetadata {
                schedule: Schedule::At(DeviceTime::from_ticks(tick)),
                end_of_burst: false,
            },
        )?)
    }

    fn end_stream(&mut self) -> CliResult<()> {
        if self.ends_bursts {
            self.tx.end_burst()?;
        }
        Ok(())
    }

    fn tx_faults(&mut self) -> CliResult<TxFaults> {
        let health = self.tx.tx_health()?;
        Ok(TxFaults([
            health.underflows,
            health.late_packets,
            health.sequence_errors,
            health.dropped_packets,
            health.unknown_events,
        ]))
    }

    /// Returns the samples read, the tick of the first one, and whether
    /// samples were lost before them.
    fn recv(&mut self, buf: &mut [Complex32], timeout_us: i64) -> CliResult<(usize, u64, bool)> {
        let read = self.rx.rx_read(buf, timeout_us)?;
        Ok((read.samples_read, read.time_ticks, read.overflow))
    }
}

const NANOS_PER_SECOND: f64 = 1e9;
const TX_LOOP_BLOCK_SAMPLES: usize = 16_384;
const TX_LOOP_TONE_AMPLITUDE: f64 = 0.7;

fn ms_to_ticks(ms: u64, tick_rate: u64) -> u64 {
    ms * tick_rate / 1000
}

/// Samples per write of the continuous stream, 5 ms at 4 samples per chip,
/// the size of a base station transmit batch.
const STREAM_BATCH_SAMPLES: usize = 24_576;
/// A chirp starts every this many batches, 100 ms apart.
const STREAM_CHIRP_INTERVAL_BATCHES: u64 = 20;
/// Chirps this soon after the stall or the restart are not measured, so each
/// phase reports the state the stream settles in.
const STREAM_SETTLE_BATCHES: u64 = 2 * STREAM_CHIRP_INTERVAL_BATCHES;
/// Samples searched on each side of where a chirp is scheduled to arrive.
const STREAM_SEARCH_GUARD_SAMPLES: usize = 2_048;
/// Margin before the first write of a burst, on top of the lead.
const STREAM_START_MARGIN_MS: u64 = 20;
const STREAM_RX_BLOCK_SAMPLES: usize = 8_192;
const STREAM_RX_TIMEOUT_US: i64 = 500_000;

/// Batches between reads of the radio's transmit fault counts.
const STREAM_FAULT_POLL_BATCHES: u64 = STREAM_CHIRP_INTERVAL_BATCHES / 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StreamPhase {
    Baseline,
    AfterUnderflow,
    AfterRestart,
}

impl StreamPhase {
    const ALL: [Self; 3] = [Self::Baseline, Self::AfterUnderflow, Self::AfterRestart];

    fn label(self) -> &'static str {
        match self {
            Self::Baseline => "before the underflow",
            Self::AfterUnderflow => "after the underflow",
            Self::AfterRestart => "after the burst restart",
        }
    }
}

/// Where each step of the test falls, in batches since the stream started.
struct StreamPlan {
    stall_batch: u64,
    restart_batch: u64,
    end_batch: u64,
}

impl StreamPlan {
    fn new(measurements_per_phase: u64) -> Self {
        let phase_batches = measurements_per_phase * STREAM_CHIRP_INTERVAL_BATCHES;
        // Half an interval past a chirp keeps the stall clear of a measurement.
        let stall_batch = phase_batches + STREAM_CHIRP_INTERVAL_BATCHES / 2;
        let restart_batch = stall_batch + STREAM_SETTLE_BATCHES + phase_batches;
        Self {
            stall_batch,
            restart_batch,
            end_batch: restart_batch + STREAM_SETTLE_BATCHES + phase_batches,
        }
    }

    /// The phase a chirp in `batch` is measured in, or `None` while the
    /// stream settles.
    fn phase(&self, batch: u64) -> Option<StreamPhase> {
        if batch < self.stall_batch {
            Some(StreamPhase::Baseline)
        } else if batch < self.stall_batch + STREAM_SETTLE_BATCHES {
            None
        } else if batch < self.restart_batch {
            Some(StreamPhase::AfterUnderflow)
        } else if batch < self.restart_batch + STREAM_SETTLE_BATCHES {
            None
        } else {
            Some(StreamPhase::AfterRestart)
        }
    }
}

/// Received samples around one scheduled chirp, kept for the search that
/// runs once the stream has stopped.
struct ChirpWindow {
    phase: StreamPhase,
    samples: Vec<Complex32>,
}

/// TX-to-RX delay of one chirp in samples, or `None` when it is not found.
fn chirp_delay_samples(
    window: &mut [Complex32],
    chirp: &[Complex32],
    min_snr_db: f64,
) -> Option<f64> {
    let peak = loop_delay::locate_chirp(window, chirp)?;
    (peak.snr_db >= min_snr_db).then_some(peak.offset_samples - STREAM_SEARCH_GUARD_SAMPLES as f64)
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied()
}

/// Streams continuous timed batches with a chirp every
/// `STREAM_CHIRP_INTERVAL_BATCHES`, starves the stream once so the radio
/// underflows, then ends and restarts the burst. The chirps are found in the
/// received samples afterwards, so the search does not stall the stream.
fn run_stream_underflow_test(cli: &Cli, radio: &mut Radio) -> CliResult<()> {
    let tick_rate = radio.tick_rate();
    let sample_rate_hz = cli.sample_rate_hz as u64;
    if !tick_rate.is_multiple_of(sample_rate_hz) {
        return Err(format!(
            "the clock rate {tick_rate} Hz must be a whole multiple of the sample rate {sample_rate_hz} Hz"
        )
        .into());
    }
    if cli.chirp_len > STREAM_BATCH_SAMPLES {
        return Err(format!("--chirp-len must be at most {STREAM_BATCH_SAMPLES}").into());
    }
    let ticks_per_sample = tick_rate / sample_rate_hz;
    let batch_ticks = STREAM_BATCH_SAMPLES as u64 * ticks_per_sample;
    let lead_ticks = ms_to_ticks(cli.stream_lead_ms, tick_rate);
    let stall_ms = cli.stall_ms.unwrap_or(cli.stream_lead_ms + 5);
    let stall_ticks = ms_to_ticks(stall_ms, tick_rate);
    let start_margin_ticks = ms_to_ticks(STREAM_START_MARGIN_MS, tick_rate);
    let guard_ticks = STREAM_SEARCH_GUARD_SAMPLES as u64 * ticks_per_sample;
    let window_samples = cli.chirp_len + 2 * STREAM_SEARCH_GUARD_SAMPLES;
    let plan = StreamPlan::new(cli.repeats.max(1) as u64);

    let chirp = loop_delay::chirp(cli.chirp_len, cli.sample_rate_hz as f64);
    let silence = vec![Complex32::new(0.0, 0.0); STREAM_BATCH_SAMPLES];
    let mut chirp_batch = silence.clone();
    chirp_batch[..chirp.len()].copy_from_slice(&chirp);

    radio.activate_rx()?;
    let mut rx_buf = vec![Complex32::new(0.0, 0.0); STREAM_RX_BLOCK_SAMPLES];
    for _ in 0..4 {
        let _ = radio.recv(&mut rx_buf, 200_000);
    }
    radio.activate_tx()?;

    eprintln!(
        "Continuous stream: {STREAM_BATCH_SAMPLES} samples per write, lead {} ms, stall {stall_ms} ms, {} measurements per phase",
        cli.stream_lead_ms,
        cli.repeats.max(1)
    );

    let mut capture: std::collections::VecDeque<Complex32> = std::collections::VecDeque::new();
    let mut capture_start_tick = 0u64;
    let mut pending: std::collections::VecDeque<(u64, StreamPhase)> =
        std::collections::VecDeque::new();
    let mut windows: Vec<ChirpWindow> = Vec::new();
    let mut lost_chirps = 0usize;
    let mut rx_gaps = 0usize;
    let mut tx_events: Vec<(Option<StreamPhase>, &'static str, u64)> = Vec::new();
    let mut faults = radio.tx_faults()?;
    let mut faults_read_batch = 0u64;

    let mut batch = 0u64;
    let mut next_tx_tick: Option<u64> = None;
    let mut hold_until: Option<u64> = None;
    let mut stalled = false;
    let mut restarted = false;
    let mut drain_until: Option<u64> = None;

    loop {
        let (n, block_tick, overflow) = radio.recv(&mut rx_buf, STREAM_RX_TIMEOUT_US)?;
        if overflow {
            rx_gaps += 1;
            capture.clear();
            continue;
        }
        if n == 0 {
            continue;
        }
        let expected_tick = capture_start_tick + capture.len() as u64 * ticks_per_sample;
        if capture.is_empty() || block_tick.abs_diff(expected_tick) >= ticks_per_sample {
            if !capture.is_empty() {
                rx_gaps += 1;
                capture.clear();
            }
            capture_start_tick = block_tick;
        }
        capture.extend(&rx_buf[..n]);
        let now = capture_start_tick + capture.len() as u64 * ticks_per_sample;

        if batch >= faults_read_batch + STREAM_FAULT_POLL_BATCHES || drain_until.is_some() {
            faults_read_batch = batch;
            let now_faults = radio.tx_faults()?;
            for (name, count) in now_faults.since(&faults) {
                eprintln!("  radio reported: {name} x{count} (batch {batch})");
                tx_events.push((plan.phase(batch), name, count));
            }
            faults = now_faults;
        }

        // Cut out the window of each chirp the capture now covers.
        while let Some(&(chirp_tick, phase)) = pending.front() {
            let window_start_tick = chirp_tick - guard_ticks;
            if window_start_tick < capture_start_tick {
                lost_chirps += 1;
                pending.pop_front();
                continue;
            }
            let start = ((window_start_tick - capture_start_tick) / ticks_per_sample) as usize;
            if capture.len() < start + window_samples {
                break;
            }
            windows.push(ChirpWindow {
                phase,
                samples: capture
                    .range(start..start + window_samples)
                    .copied()
                    .collect(),
            });
            pending.pop_front();
        }
        // Keep only what the next chirp's window can still need.
        let keep_from_tick = pending
            .front()
            .map_or(now.saturating_sub(guard_ticks), |&(tick, _)| {
                tick - guard_ticks
            });
        if keep_from_tick > capture_start_tick {
            let drop = (((keep_from_tick - capture_start_tick) / ticks_per_sample) as usize)
                .min(capture.len());
            capture.drain(..drop);
            capture_start_tick += drop as u64 * ticks_per_sample;
        }

        if let Some(until) = drain_until {
            if now >= until && pending.is_empty() {
                break;
            }
            continue;
        }
        if hold_until.is_some_and(|until| now < until) {
            continue;
        }
        hold_until = None;

        let mut tx_tick = *next_tx_tick.get_or_insert(now + lead_ticks + start_margin_ticks);
        while tx_tick < now + lead_ticks {
            if batch == plan.stall_batch && !stalled {
                stalled = true;
                hold_until = Some(now + stall_ticks);
                eprintln!("Starving the stream for {stall_ms} ms (batch {batch})");
                break;
            }
            if batch == plan.restart_batch && !restarted {
                restarted = true;
                radio.end_stream()?;
                tx_tick = now + lead_ticks + start_margin_ticks;
                eprintln!("Ended the burst and starting a new one (batch {batch})");
            }
            if batch == plan.end_batch {
                radio.end_stream()?;
                drain_until = Some(tx_tick + guard_ticks + cli.chirp_len as u64 * ticks_per_sample);
                break;
            }
            let has_chirp = batch.is_multiple_of(STREAM_CHIRP_INTERVAL_BATCHES);
            let samples = if has_chirp { &chirp_batch } else { &silence };
            radio.send_stream(samples, tx_tick)?;
            if has_chirp && let Some(phase) = plan.phase(batch) {
                pending.push_back((tx_tick, phase));
            }
            tx_tick += batch_ticks;
            batch += 1;
        }
        next_tx_tick = Some(tx_tick);
    }

    radio.deactivate_rx()?;

    let samples_per_chip = cli.sample_rate_hz as f64 / cdma_common::consts::SR1_CHIP_RATE_HZ as f64;
    let ns_per_sample = 1e9 / cli.sample_rate_hz as f64;
    let mut medians: Vec<(StreamPhase, Option<f64>, usize)> = Vec::new();
    println!();
    for phase in StreamPhase::ALL {
        let mut delays: Vec<f64> = windows
            .iter_mut()
            .filter(|window| window.phase == phase)
            .filter_map(|window| chirp_delay_samples(&mut window.samples, &chirp, cli.min_snr_db))
            .collect();
        let events: u64 = tx_events
            .iter()
            .filter(|(event_phase, ..)| *event_phase == Some(phase))
            .map(|(_, _, count)| count)
            .sum();
        let listed: Vec<String> = delays.iter().map(|delay| format!("{delay:.2}")).collect();
        println!(
            "{}: delays in samples [{}], transmit faults {events}",
            phase.label(),
            listed.join(", ")
        );
        let count = delays.len();
        medians.push((phase, median(&mut delays), count));
    }
    let settle_events = tx_events
        .iter()
        .filter(|(phase, ..)| phase.is_none())
        .map(|(_, name, count)| format!("{name} x{count}"))
        .collect::<Vec<_>>();
    println!(
        "transmit faults around the stall and the restart: [{}]",
        settle_events.join(", ")
    );
    if lost_chirps > 0 || rx_gaps > 0 {
        println!("chirps lost to receive gaps: {lost_chirps} (receive gaps: {rx_gaps})");
    }

    println!();
    let baseline = medians[0].1;
    for (phase, median, count) in &medians {
        let Some(median) = median else {
            println!("{}: no chirp found", phase.label());
            continue;
        };
        let shift = baseline
            .filter(|_| *phase != StreamPhase::Baseline)
            .map(|baseline| median - baseline)
            .map_or(String::new(), |shift| {
                format!(
                    "  shift {shift:+.2} samples ({:+.2} chips, {:+.0} ns)",
                    shift / samples_per_chip,
                    shift * ns_per_sample
                )
            });
        println!(
            "{}: median {median:.2} samples over {count}{shift}",
            phase.label()
        );
    }
    Ok(())
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    if let Err(error) = run(&Cli::parse()) {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
}

fn run(cli: &Cli) -> CliResult<()> {
    if cli.sweep {
        return run_sweep(cli);
    }
    let mut radio = Radio::open(cli)?;

    if cli.tx_loop || cli.tx_tone_hz.is_some() {
        let block: Vec<Complex32> = if let Some(tone_hz) = cli.tx_tone_hz {
            eprintln!(
                "tx-loop mode: tone at RF {} Hz (baseband {tone_hz:+} Hz). Ctrl-C to stop.",
                cli.tx_freq_hz as f64 + tone_hz
            );
            (0..TX_LOOP_BLOCK_SAMPLES)
                .map(|n| {
                    let phase =
                        std::f64::consts::TAU * tone_hz * (n as f64 / cli.sample_rate_hz as f64);
                    Complex32::new(
                        (TX_LOOP_TONE_AMPLITUDE * phase.cos()) as f32,
                        (TX_LOOP_TONE_AMPLITUDE * phase.sin()) as f32,
                    )
                })
                .collect()
        } else {
            eprintln!(
                "tx-loop mode: transmitting the chirp at {} Hz. Ctrl-C to stop.",
                cli.tx_freq_hz
            );
            let mut burst = loop_delay::chirp(cli.chirp_len, cli.sample_rate_hz as f64);
            burst.resize(cli.chirp_len + cli.tx_pad_samples, Complex32::new(0.0, 0.0));
            burst
        };
        radio.activate_tx()?;
        loop {
            radio.send_untimed(&block)?;
        }
    }

    if cli.stream_underflow_test {
        return run_stream_underflow_test(cli, &mut radio);
    }

    let stats = measure_delay(cli, &mut radio)?;
    let samples_per_ns = cli.sample_rate_hz as f64 / NANOS_PER_SECOND;
    let mean_samples = stats.mean_ns * samples_per_ns;
    let sample_delay = mean_samples.round() as i64;
    if cli.json {
        println!(
            "{{\"rx_delay_ns\":{:.1},\"median_ns\":{:.1},\"stddev_ns\":{:.1},\"rx_delay_samples\":{mean_samples:.3},\"rx_sample_delay\":{sample_delay},\"rounds\":{}}}",
            stats.mean_ns, stats.median_ns, stats.stddev_ns, stats.rounds
        );
    } else {
        println!();
        println!(
            "TX-to-RX delay: mean {:.1} ns ({mean_samples:.3} samples)  median {:.1} ns  stddev {:.1} ns  rounds: {}",
            stats.mean_ns, stats.median_ns, stats.stddev_ns, stats.rounds
        );
        println!("Add to your radio config:");
        println!("    \"rx_sample_delay\": {sample_delay}");
    }
    Ok(())
}

struct DelayStats {
    mean_ns: f64,
    median_ns: f64,
    stddev_ns: f64,
    rounds: usize,
}

fn measure_delay(cli: &Cli, radio: &mut Radio) -> CliResult<DelayStats> {
    let mut settings = MeasureSettings::default();
    settings.rounds = cli.repeats;
    settings.chirp_samples = cli.chirp_len;
    settings.pad_samples = cli.tx_pad_samples;
    settings.lead = Duration::from_millis(cli.tx_lead_ms);
    settings.listen = Duration::from_millis(cli.listen_ms);
    settings.min_snr_db = cli.min_snr_db;
    let measured = loop_delay::measure(radio.tx.as_mut(), radio.rx.as_mut(), &settings);
    radio.deactivate_tx()?;
    let delay = measured?;
    let samples_per_ns = cli.sample_rate_hz as f64 / NANOS_PER_SECOND;
    for (round, (delay_ns, snr_db)) in delay.rounds.iter().enumerate() {
        eprintln!(
            "round {round}: SNR {snr_db:.1} dB, delay = {delay_ns:.1} ns ({:.3} samples)",
            delay_ns * samples_per_ns
        );
    }
    if delay.rounds.len() < cli.repeats {
        eprintln!(
            "{} of {} rounds did not find the chirp",
            cli.repeats - delay.rounds.len(),
            cli.repeats
        );
    }
    Ok(DelayStats {
        mean_ns: delay.delay_ns,
        median_ns: delay.median_ns,
        stddev_ns: delay.stddev_ns,
        rounds: delay.kept_rounds,
    })
}

/// One measured point of a sweep.
#[derive(Clone, Copy)]
struct SweepPoint {
    sample_rate_hz: u64,
    clock_hz: u64,
    delay_ns: f64,
    stddev_ns: f64,
    /// Highest minus lowest delay across the passes.
    reopen_spread_ns: f64,
}

/// Clock rates from `min_hz` to `max_hz` that are whole multiples of the
/// sample rate.
fn sweep_clocks(sample_rate_hz: u64, min_hz: u64, max_hz: u64) -> Vec<u64> {
    (1..=max_hz / sample_rate_hz)
        .map(|ratio| ratio * sample_rate_hz)
        .filter(|clock| *clock >= min_hz)
        .collect()
}

/// Least-squares solution of `rows * x = values`, or `None` when the rows do
/// not determine every unknown.
fn least_squares<const N: usize>(rows: &[[f64; N]], values: &[f64]) -> Option<[f64; N]> {
    const SINGULAR_PIVOT: f64 = 1e-12;
    // Each unknown is scaled to unit size so the pivots are comparable.
    let mut scale = [0f64; N];
    for row in rows {
        for (scale, term) in scale.iter_mut().zip(row) {
            *scale = scale.max(term.abs());
        }
    }
    if scale.contains(&0.0) {
        return None;
    }
    let mut normal = [[0f64; N]; N];
    let mut rhs = [0f64; N];
    for (row, value) in rows.iter().zip(values) {
        for i in 0..N {
            rhs[i] += row[i] / scale[i] * value;
            for j in 0..N {
                normal[i][j] += row[i] / scale[i] * row[j] / scale[j];
            }
        }
    }
    for column in 0..N {
        let pivot = (column..N).max_by(|a, b| {
            normal[*a][column]
                .abs()
                .total_cmp(&normal[*b][column].abs())
        })?;
        if normal[pivot][column].abs() < SINGULAR_PIVOT * rows.len() as f64 {
            return None;
        }
        normal.swap(column, pivot);
        rhs.swap(column, pivot);
        for row in column + 1..N {
            let factor = normal[row][column] / normal[column][column];
            for k in column..N {
                normal[row][k] -= factor * normal[column][k];
            }
            rhs[row] -= factor * rhs[column];
        }
    }
    let mut solution = [0f64; N];
    for row in (0..N).rev() {
        let known: f64 = (row + 1..N).map(|k| normal[row][k] * solution[k]).sum();
        solution[row] = (rhs[row] - known) / normal[row][row];
    }
    for (value, scale) in solution.iter_mut().zip(scale) {
        *value /= scale;
    }
    Some(solution)
}

/// The delay as a fixed time plus clock cycles plus samples.
struct DelayModel {
    fixed_ns: f64,
    clock_cycles: f64,
    /// `None` when the sweep has one sample rate, which leaves the per-sample
    /// part inside `fixed_ns`.
    samples: Option<f64>,
}

impl DelayModel {
    fn fit(points: &[SweepPoint]) -> Option<Self> {
        let clock_period_ns = |point: &SweepPoint| NANOS_PER_SECOND / point.clock_hz as f64;
        let sample_period_ns = |point: &SweepPoint| NANOS_PER_SECOND / point.sample_rate_hz as f64;
        let delays: Vec<f64> = points.iter().map(|point| point.delay_ns).collect();
        let several_rates = points
            .iter()
            .any(|point| point.sample_rate_hz != points[0].sample_rate_hz);
        if several_rates {
            let rows: Vec<[f64; 3]> = points
                .iter()
                .map(|point| [1.0, clock_period_ns(point), sample_period_ns(point)])
                .collect();
            let [fixed_ns, clock_cycles, samples] = least_squares(&rows, &delays)?;
            Some(Self {
                fixed_ns,
                clock_cycles,
                samples: Some(samples),
            })
        } else {
            let rows: Vec<[f64; 2]> = points
                .iter()
                .map(|point| [1.0, clock_period_ns(point)])
                .collect();
            let [fixed_ns, clock_cycles] = least_squares(&rows, &delays)?;
            Some(Self {
                fixed_ns,
                clock_cycles,
                samples: None,
            })
        }
    }

    fn delay_ns(&self, point: &SweepPoint) -> f64 {
        self.fixed_ns
            + self.clock_cycles * NANOS_PER_SECOND / point.clock_hz as f64
            + self.samples.unwrap_or(0.0) * NANOS_PER_SECOND / point.sample_rate_hz as f64
    }
}

/// Pause between closing the radio and opening it at the next point.
const SWEEP_REOPEN_PAUSE: Duration = Duration::from_millis(500);

fn run_sweep(cli: &Cli) -> CliResult<()> {
    let sample_rates = if cli.sweep_sample_rates.is_empty() {
        vec![cli.sample_rate_hz]
    } else {
        cli.sweep_sample_rates.clone()
    };
    let mut configs: Vec<(usize, u64)> = Vec::new();
    for sample_rate_hz in sample_rates {
        let clocks = if cli.sweep_clock_rates.is_empty() {
            sweep_clocks(
                sample_rate_hz as u64,
                cli.sweep_min_clock_hz,
                cli.sweep_max_clock_hz,
            )
        } else {
            cli.sweep_clock_rates.clone()
        };
        configs.extend(
            clocks
                .into_iter()
                .map(|clock_hz| (sample_rate_hz, clock_hz)),
        );
    }
    let passes = cli.sweep_passes.max(1);
    let mut measured: Vec<Vec<DelayStats>> = configs.iter().map(|_| Vec::new()).collect();
    let mut failed: Vec<String> = Vec::new();
    for pass in 0..passes {
        for (index, (sample_rate_hz, clock_hz)) in configs.iter().enumerate() {
            let mut point_cli = cli.clone();
            point_cli.sample_rate_hz = *sample_rate_hz;
            point_cli.master_clock_rate = Some(*clock_hz);
            eprintln!(
                "\nSweep pass {} of {passes}: sample rate {sample_rate_hz} Hz, clock {clock_hz} Hz",
                pass + 1
            );
            let stats = Radio::open(&point_cli).and_then(|mut radio| {
                if radio.tick_rate() != *clock_hz {
                    return Err(format!("the radio applied {} ticks/s", radio.tick_rate()).into());
                }
                measure_delay(&point_cli, &mut radio)
            });
            match stats {
                Ok(stats) => measured[index].push(stats),
                Err(error) => {
                    eprintln!("Sweep: skipped ({error})");
                    failed.push(format!("{sample_rate_hz} Hz at {clock_hz} Hz: {error}"));
                }
            }
            thread::sleep(SWEEP_REOPEN_PAUSE);
        }
    }
    let points: Vec<SweepPoint> = configs
        .iter()
        .zip(&measured)
        .filter(|(_, stats)| !stats.is_empty())
        .map(|((sample_rate_hz, clock_hz), stats)| {
            let delays = stats.iter().map(|stats| stats.mean_ns);
            SweepPoint {
                sample_rate_hz: *sample_rate_hz as u64,
                clock_hz: *clock_hz,
                delay_ns: delays.clone().sum::<f64>() / stats.len() as f64,
                stddev_ns: stats
                    .iter()
                    .map(|stats| stats.stddev_ns)
                    .fold(0.0, f64::max),
                reopen_spread_ns: delays.clone().fold(f64::MIN, f64::max)
                    - delays.fold(f64::MAX, f64::min),
            }
        })
        .collect();
    if points.is_empty() {
        return Err("no sweep point was measured".into());
    }

    let model = DelayModel::fit(&points);
    if cli.json {
        let rows: Vec<String> = points
            .iter()
            .map(|point| {
                format!(
                    "{{\"sample_rate_hz\":{},\"clock_hz\":{},\"delay_ns\":{:.1},\"stddev_ns\":{:.1},\"reopen_spread_ns\":{:.1}}}",
                    point.sample_rate_hz,
                    point.clock_hz,
                    point.delay_ns,
                    point.stddev_ns,
                    point.reopen_spread_ns
                )
            })
            .collect();
        println!("[{}]", rows.join(","));
        return Ok(());
    }

    println!();
    println!(
        "{:>12} {:>12} {:>6} {:>11} {:>8} {:>10} {:>9} {:>9} {:>9}",
        "rate Hz",
        "clock Hz",
        "ratio",
        "delay ns",
        "sd ns",
        "reopen ns",
        "samples",
        "cycles",
        "fit err"
    );
    for point in &points {
        let residual = model.as_ref().map_or(String::from("-"), |model| {
            format!("{:+.1}", point.delay_ns - model.delay_ns(point))
        });
        println!(
            "{:>12} {:>12} {:>6} {:>11.1} {:>8.1} {:>10.1} {:>9.3} {:>9.2} {:>9}",
            point.sample_rate_hz,
            point.clock_hz,
            point.clock_hz / point.sample_rate_hz,
            point.delay_ns,
            point.stddev_ns,
            point.reopen_spread_ns,
            point.delay_ns * point.sample_rate_hz as f64 / NANOS_PER_SECOND,
            point.delay_ns * point.clock_hz as f64 / NANOS_PER_SECOND,
            residual
        );
    }
    for line in &failed {
        println!("not measured: {line}");
    }
    println!();
    match model {
        Some(model) => {
            let rms = (points
                .iter()
                .map(|point| (point.delay_ns - model.delay_ns(point)).powi(2))
                .sum::<f64>()
                / points.len() as f64)
                .sqrt();
            match model.samples {
                Some(samples) => println!(
                    "Fit: delay = {:.1} ns + {:.2} clock cycles + {samples:.2} samples",
                    model.fixed_ns, model.clock_cycles
                ),
                None => println!(
                    "Fit: delay = {:.1} ns + {:.2} clock cycles (one sample rate, so the per-sample part is inside the fixed term)",
                    model.fixed_ns, model.clock_cycles
                ),
            }
            println!("Fit error: {rms:.1} ns RMS over {} points", points.len());
        }
        None => println!("Fit: not enough distinct points"),
    }
    Ok(())
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    const SAMPLE_RATE_HZ: f64 = 4_915_200.0;
    const CHIRP_LEN: usize = 8_192;

    #[test]
    fn a_chirp_is_found_at_its_delay_from_the_scheduled_sample() {
        const DELAY_SAMPLES: usize = 69;
        let chirp = loop_delay::chirp(CHIRP_LEN, SAMPLE_RATE_HZ);
        let mut window =
            vec![Complex32::new(0.0, 0.0); CHIRP_LEN + 2 * STREAM_SEARCH_GUARD_SAMPLES];
        let start = STREAM_SEARCH_GUARD_SAMPLES + DELAY_SAMPLES;
        window[start..start + CHIRP_LEN].copy_from_slice(&chirp);
        let delay = chirp_delay_samples(&mut window, &chirp, 6.0).unwrap();
        assert!((delay - DELAY_SAMPLES as f64).abs() < 0.05, "delay {delay}");
    }

    #[test]
    fn gains_and_the_clock_rate_are_written_where_the_device_has_them() {
        let uhd = serde_json::json!({"kind": "uhd", "tx_gain_db": 75.0, "rx_gain_db": 60.0});
        let uhd = override_device(uhd, 20.0, 15.0, Some(39_321_600)).unwrap();
        assert_eq!(uhd["tx_gain_db"], 20.0);
        assert_eq!(uhd["rx_gain_db"], 15.0);
        assert_eq!(uhd["master_clock_rate"], 39_321_600);

        let network = serde_json::json!({"kind": "network", "rx_gain_db": null});
        let network = override_device(network, 20.0, 15.0, Some(39_321_600)).unwrap();
        assert!(network.get("tx_gain_db").is_none());
        assert_eq!(network["rx_gain_db"], 15.0);
        assert_eq!(network["tick_rate"], 39_321_600);

        let lime = serde_json::json!({"kind": "lime", "tx_gain_db": 60});
        assert_eq!(
            override_device(lime.clone(), 20.4, 15.0, None).unwrap()["tx_gain_db"],
            20
        );
        assert!(override_device(lime, 20.0, 15.0, Some(1)).is_err());
    }

    fn point(sample_rate_hz: u64, clock_hz: u64, model: &DelayModel) -> SweepPoint {
        let mut point = SweepPoint {
            sample_rate_hz,
            clock_hz,
            delay_ns: 0.0,
            stddev_ns: 0.0,
            reopen_spread_ns: 0.0,
        };
        point.delay_ns = model.delay_ns(&point);
        point
    }

    #[test]
    fn the_sweep_covers_whole_multiples_of_the_sample_rate_within_the_clock_range() {
        let clocks = sweep_clocks(4_915_200, 5_000_000, 61_440_000);
        assert_eq!(clocks.first(), Some(&9_830_400));
        assert_eq!(clocks.last(), Some(&58_982_400));
        assert_eq!(clocks.len(), 11);
    }

    #[test]
    fn a_sweep_over_two_sample_rates_separates_the_three_parts_of_the_delay() {
        let truth = DelayModel {
            fixed_ns: 3_210.0,
            clock_cycles: 147.0,
            samples: Some(21.5),
        };
        let points: Vec<SweepPoint> = [4_915_200u64, 2_457_600]
            .into_iter()
            .flat_map(|rate| {
                sweep_clocks(rate, 5_000_000, 61_440_000)
                    .into_iter()
                    .map(move |clock| (rate, clock))
            })
            .map(|(rate, clock)| point(rate, clock, &truth))
            .collect();
        let fitted = DelayModel::fit(&points).unwrap();
        assert!(
            (fitted.fixed_ns - truth.fixed_ns).abs() < 1e-3,
            "{}",
            fitted.fixed_ns
        );
        assert!((fitted.clock_cycles - truth.clock_cycles).abs() < 1e-4);
        assert!((fitted.samples.unwrap() - 21.5).abs() < 1e-4);
    }

    #[test]
    fn a_sweep_at_one_sample_rate_fits_only_the_fixed_and_clock_parts() {
        let truth = DelayModel {
            fixed_ns: 6_964.0,
            clock_cycles: 278.0,
            samples: None,
        };
        let points: Vec<SweepPoint> = sweep_clocks(4_915_200, 5_000_000, 61_440_000)
            .into_iter()
            .map(|clock| point(4_915_200, clock, &truth))
            .collect();
        let fitted = DelayModel::fit(&points).unwrap();
        assert!(fitted.samples.is_none());
        assert!((fitted.fixed_ns - truth.fixed_ns).abs() < 1e-3);
        assert!((fitted.clock_cycles - truth.clock_cycles).abs() < 1e-4);
        assert!(DelayModel::fit(&points[..1]).is_none());
    }

    #[test]
    fn transmit_faults_are_reported_as_the_change_since_the_last_read() {
        let earlier = TxFaults([1, 4, 0, 0, 0]);
        let now = TxFaults([2, 4, 0, 3, 0]);
        assert_eq!(
            now.since(&earlier),
            vec![("underflow", 1), ("dropped packet", 3)]
        );
        assert!(earlier.since(&earlier).is_empty());
    }

    #[test]
    fn each_phase_measures_the_requested_chirps_and_skips_the_settling_ones() {
        const MEASUREMENTS: u64 = 4;
        let plan = StreamPlan::new(MEASUREMENTS);
        let measured = |phase| {
            (0..plan.end_batch)
                .filter(|batch| batch.is_multiple_of(STREAM_CHIRP_INTERVAL_BATCHES))
                .filter(|batch| plan.phase(*batch) == Some(phase))
                .count() as u64
        };
        assert_eq!(measured(StreamPhase::Baseline), MEASUREMENTS + 1);
        assert_eq!(measured(StreamPhase::AfterUnderflow), MEASUREMENTS);
        assert_eq!(measured(StreamPhase::AfterRestart), MEASUREMENTS);
        assert_eq!(plan.phase(plan.stall_batch), None);
        assert_eq!(plan.phase(plan.restart_batch), None);
    }
}
