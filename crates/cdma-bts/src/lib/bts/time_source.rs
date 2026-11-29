//! CDMA system time sources and the BTS air clock.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use cdma_common::{error::Error, time};
use log::{debug, info, warn};
use sdr_hal::{RadioClock, RadioTx};
use serde::{Deserialize, Serialize};

use super::{realtime, timing::TxRxAnchor};

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const NANOS_PER_MICROSECOND: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TimeSourceKind {
    HostClock = 0,
    Gps = 1,
}

impl TimeSourceKind {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Gps,
            _ => Self::HostClock,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TimeLock {
    Locked = 0,
    Holdover = 1,
    Unlocked = 2,
}

impl TimeLock {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Locked,
            1 => Self::Holdover,
            _ => Self::Unlocked,
        }
    }
}

/// CDMA system time at one device tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeFix {
    pub device_tick: u64,
    /// System-time seconds since 1980-01-06T00:00:00 at `device_tick`.
    pub seconds: u64,
    pub subsecond_ns: u32,
    /// System time minus UTC in seconds, broadcast as LP_SEC (C.S0005-E §3.7.2.3.2.26).
    pub leap_seconds: u8,
    pub source: TimeSourceKind,
    pub lock: TimeLock,
    pub uncertainty_ns: u64,
}

impl TimeFix {
    fn time_ns(&self) -> i128 {
        i128::from(self.seconds) * NANOS_PER_SECOND + i128::from(self.subsecond_ns)
    }

    /// Absolute chip in progress at `tick`.
    pub fn chip_at_tick(&self, tick: u64, chip_rate: u64, tick_rate: u64) -> u64 {
        let chip_rate = i128::from(chip_rate);
        let tick_rate = i128::from(tick_rate.max(1));
        let delta_ticks = i128::from(tick) - i128::from(self.device_tick);
        // One division keeps whole-chip ticks exact. Converting through
        // nanoseconds first would round a chip boundary down.
        let numerator =
            self.time_ns() * chip_rate * tick_rate + delta_ticks * chip_rate * NANOS_PER_SECOND;
        let chips = numerator.div_euclid(NANOS_PER_SECOND * tick_rate);
        chips.clamp(0, i128::from(u64::MAX)) as u64
    }

    /// Device tick at which absolute chip `chip` starts, rounded to the nearest tick.
    ///
    /// Every BTS given the same fix computes the same tick for the same chip.
    /// Deriving the tick from a per-process clock read instead would offset
    /// co-located cells by up to one chip.
    pub fn tick_at_chip(&self, chip: u64, chip_rate: u64, tick_rate: u64) -> u64 {
        let chip_rate = i128::from(chip_rate.max(1));
        let chip_ns_scaled = i128::from(chip) * NANOS_PER_SECOND - self.time_ns() * chip_rate;
        let denominator = chip_rate * NANOS_PER_SECOND;
        let numerator = chip_ns_scaled * i128::from(tick_rate);
        let delta_ticks = (numerator + denominator / 2).div_euclid(denominator);
        (i128::from(self.device_tick) + delta_ticks).clamp(0, i128::from(u64::MAX)) as u64
    }
}

/// Supplies CDMA system time for a radio's device clock.
pub trait SystemTimeSource: Send {
    /// Returns the first fix. Blocks until the source is locked or `deadline` passes.
    fn prime(&mut self, radio: &mut dyn RadioTx, deadline: Instant) -> Result<TimeFix, Error>;

    /// Returns a newer fix, or `None` when the source has nothing to report.
    /// Called about once a second from a background thread, so it may block.
    fn observe(&mut self) -> Result<Option<TimeFix>, Error>;

    /// The oscillator of a radio whose clock is disciplined to the source.
    fn oscillator(&self) -> Option<OscillatorStatus> {
        None
    }

    /// The clock status of a radio disciplined to the source, with its receiver.
    fn clock_status(&self) -> Option<sdr_hal::ClockStatus> {
        None
    }

    /// Reports each poll of a `prime` that is still waiting for lock.
    fn set_wait_observer(&mut self, _observer: WaitObserver) {}
}

/// Receives the unlocked fix, the radio's clock status and the deadline while startup
/// waits for the time source.
pub type WaitObserver = Box<dyn Fn(&TimeFix, Option<sdr_hal::ClockStatus>, Instant) + Send>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OscillatorStatus {
    /// Oscillator rate error in parts per billion. Positive runs fast.
    pub rate_error_ppb: f64,
    /// How far the last reference pulse was from its expected time.
    pub pulse_offset_ns: f64,
}

const HOST_CLOCK_PRIME_READS: usize = 4;

/// Pairs host UTC with the device clock. Reports UTC seconds as system time
/// with zero leap seconds.
#[derive(Default)]
pub struct HostClockSource {
    clock: Option<Box<dyn RadioClock>>,
}

impl HostClockSource {
    pub fn new() -> Self {
        Self::default()
    }
}

struct HostClockReading {
    fix: TimeFix,
    round_trip: Duration,
}

fn read_host_clock(
    mut read_ticks: impl FnMut() -> Result<u64, Error>,
) -> Result<HostClockReading, Error> {
    let started = Instant::now();
    let device_tick = read_ticks()?;
    let round_trip = started.elapsed();
    let utc = chrono::Utc::now()
        - chrono::Duration::from_std(round_trip / 2).unwrap_or_else(|_| chrono::Duration::zero());
    let since_epoch = utc.signed_duration_since(time::cdma_epoch());
    let nanos = since_epoch.num_nanoseconds().unwrap_or(0).max(0) as u128;
    Ok(HostClockReading {
        fix: TimeFix {
            device_tick,
            seconds: (nanos / NANOS_PER_SECOND as u128) as u64,
            subsecond_ns: (nanos % NANOS_PER_SECOND as u128) as u32,
            leap_seconds: 0,
            source: TimeSourceKind::HostClock,
            lock: TimeLock::Locked,
            uncertainty_ns: (round_trip.as_nanos() / 2) as u64,
        },
        round_trip,
    })
}

fn best_host_clock_fix(
    mut read_ticks: impl FnMut() -> Result<u64, Error>,
) -> Result<TimeFix, Error> {
    let mut best = read_host_clock(&mut read_ticks)?;
    for _ in 1..HOST_CLOCK_PRIME_READS {
        if let Ok(reading) = read_host_clock(&mut read_ticks)
            && reading.round_trip < best.round_trip
        {
            best = reading;
        }
    }
    Ok(best.fix)
}

impl SystemTimeSource for HostClockSource {
    fn prime(&mut self, radio: &mut dyn RadioTx, _deadline: Instant) -> Result<TimeFix, Error> {
        self.clock = radio.clock_reader();
        best_host_clock_fix(|| Ok(radio.get_hardware_time()?))
    }

    fn observe(&mut self) -> Result<Option<TimeFix>, Error> {
        let Some(clock) = self.clock.as_ref() else {
            return Ok(None);
        };
        best_host_clock_fix(|| Ok(clock.get_hardware_time()?)).map(Some)
    }
}

const RADIO_REFERENCE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const LOCK_WAIT_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Logs why startup is still waiting, since TX stays off until the source locks.
#[derive(Default)]
struct LockWait {
    last_report: Option<Instant>,
}

impl LockWait {
    fn report(
        &mut self,
        fix: &TimeFix,
        clock: Option<sdr_hal::ClockStatus>,
        deadline: Instant,
        observer: Option<&WaitObserver>,
    ) {
        if let Some(observer) = observer {
            observer(fix, clock, deadline);
        }
        if self
            .last_report
            .is_some_and(|last| last.elapsed() < LOCK_WAIT_LOG_INTERVAL)
        {
            return;
        }
        self.last_report = Some(Instant::now());
        let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
        let detail = match clock {
            Some(status) => {
                let satellites = status
                    .satellites
                    .map_or("an unknown number of".to_string(), |count| {
                        count.to_string()
                    });
                let fix = if status.receiver_fix {
                    "a fix"
                } else {
                    "no fix"
                };
                format!(
                    "the receiver has {fix} with {satellites} satellites, {} pulses tracked, {} rejected",
                    status.accepted_pulses, status.rejected_pulses
                )
            }
            None => "the radio reports no clock status".to_string(),
        };
        info!(
            "bts: TX is waiting for the time source to lock: source={:?} lock={:?}, {detail}. Startup fails in {remaining} s",
            fix.source, fix.lock
        );
    }
}

fn fix_from_reference(reference: sdr_hal::TimeReference) -> TimeFix {
    TimeFix {
        device_tick: reference.device_ticks,
        seconds: reference.seconds,
        subsecond_ns: reference.subsecond_ns,
        leap_seconds: reference.leap_seconds,
        source: match reference.source {
            sdr_hal::ReferenceSource::HostClock => TimeSourceKind::HostClock,
            sdr_hal::ReferenceSource::Gps => TimeSourceKind::Gps,
        },
        lock: match reference.lock {
            sdr_hal::ReferenceLock::Locked => TimeLock::Locked,
            sdr_hal::ReferenceLock::Holdover => TimeLock::Holdover,
            sdr_hal::ReferenceLock::Unlocked => TimeLock::Unlocked,
        },
        uncertainty_ns: reference.uncertainty_ns,
    }
}

/// Uses the time reference the radio reports. Every BTS on one shared radio
/// server receives the same reference, which puts their air clocks on one
/// time base.
#[derive(Default)]
pub struct RadioReferenceSource {
    clock: Option<Box<dyn RadioClock>>,
    observer: Option<WaitObserver>,
}

impl RadioReferenceSource {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SystemTimeSource for RadioReferenceSource {
    fn prime(&mut self, radio: &mut dyn RadioTx, deadline: Instant) -> Result<TimeFix, Error> {
        self.clock = radio.clock_reader();
        let mut waiting = LockWait::default();
        loop {
            let Some(reference) = radio.time_reference()? else {
                return Err(
                    "the radio reports no time reference. Set time.source to \"host\", or use a radio server that provides one"
                        .into(),
                );
            };
            let fix = fix_from_reference(reference);
            if fix.lock == TimeLock::Locked || Instant::now() >= deadline {
                return Ok(fix);
            }
            waiting.report(&fix, radio.clock_status(), deadline, self.observer.as_ref());
            thread::sleep(RADIO_REFERENCE_POLL_INTERVAL);
        }
    }

    fn observe(&mut self) -> Result<Option<TimeFix>, Error> {
        let Some(clock) = self.clock.as_ref() else {
            return Ok(None);
        };
        Ok(clock.time_reference()?.map(fix_from_reference))
    }

    fn oscillator(&self) -> Option<OscillatorStatus> {
        self.clock_status().map(oscillator_from_clock)
    }

    fn clock_status(&self) -> Option<sdr_hal::ClockStatus> {
        self.clock.as_ref()?.clock_status()
    }

    fn set_wait_observer(&mut self, observer: WaitObserver) {
        self.observer = Some(observer);
    }
}

fn oscillator_from_clock(status: sdr_hal::ClockStatus) -> OscillatorStatus {
    OscillatorStatus {
        rate_error_ppb: status.rate_error_ppb,
        pulse_offset_ns: status.phase_error_ns,
    }
}

/// Uses the GPS time reference of a radio whose clock is disciplined to its GPS
/// receiver. Fails where [`RadioReferenceSource`] would accept a host clock.
#[derive(Default)]
pub struct GpsReferenceSource {
    clock: Option<Box<dyn RadioClock>>,
    observer: Option<WaitObserver>,
}

impl GpsReferenceSource {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SystemTimeSource for GpsReferenceSource {
    fn prime(&mut self, radio: &mut dyn RadioTx, deadline: Instant) -> Result<TimeFix, Error> {
        self.clock = radio.clock_reader();
        let mut waiting = LockWait::default();
        loop {
            let reference = radio
                .time_reference()?
                .filter(|reference| reference.source == sdr_hal::ReferenceSource::Gps)
                .ok_or(
                    "the radio reports no GPS time. Set gps in the config of a radio with a GPS receiver, or set time.source to \"host\" or \"radio\"",
                )?;
            let fix = fix_from_reference(reference);
            if fix.lock == TimeLock::Locked || Instant::now() >= deadline {
                return Ok(fix);
            }
            waiting.report(&fix, radio.clock_status(), deadline, self.observer.as_ref());
            thread::sleep(RADIO_REFERENCE_POLL_INTERVAL);
        }
    }

    fn observe(&mut self) -> Result<Option<TimeFix>, Error> {
        let Some(clock) = self.clock.as_ref() else {
            return Ok(None);
        };
        Ok(clock.time_reference()?.map(fix_from_reference))
    }

    fn clock_status(&self) -> Option<sdr_hal::ClockStatus> {
        self.clock.as_ref()?.clock_status()
    }

    fn set_wait_observer(&mut self, observer: WaitObserver) {
        self.observer = Some(observer);
    }

    fn oscillator(&self) -> Option<OscillatorStatus> {
        self.clock_status().map(oscillator_from_clock)
    }
}

/// Starts the cell at a fixed system time, for deterministic tests and simulation.
pub struct FixedTimeSource {
    start: time::CdmaSystemTime,
}

impl FixedTimeSource {
    pub fn new(start: time::CdmaSystemTime) -> Self {
        Self { start }
    }
}

impl SystemTimeSource for FixedTimeSource {
    fn prime(&mut self, radio: &mut dyn RadioTx, _deadline: Instant) -> Result<TimeFix, Error> {
        let since_epoch = self.start.signed_duration_since(time::cdma_epoch());
        let nanos = since_epoch.num_nanoseconds().unwrap_or(0).max(0) as u128;
        Ok(TimeFix {
            device_tick: radio.get_hardware_time()?,
            seconds: (nanos / NANOS_PER_SECOND as u128) as u64,
            subsecond_ns: (nanos % NANOS_PER_SECOND as u128) as u32,
            leap_seconds: 0,
            source: TimeSourceKind::HostClock,
            lock: TimeLock::Locked,
            uncertainty_ns: 0,
        })
    }

    fn observe(&mut self) -> Result<Option<TimeFix>, Error> {
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeSourceSetting {
    /// GPS when the radio reports GPS time, otherwise the host clock.
    #[default]
    Auto,
    Host,
    Radio,
    /// GPS time from the radio's own receiver. Startup fails without a GPS fix.
    Gps,
}

/// Uses the radio's GPS time when the radio reports it, and the host clock otherwise.
/// A radio that reports GPS time without a fix fails startup at the deadline instead
/// of coming up on the host clock.
#[derive(Default)]
pub struct AutoSource {
    chosen: Option<Box<dyn SystemTimeSource>>,
    observer: Option<WaitObserver>,
}

impl AutoSource {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SystemTimeSource for AutoSource {
    fn prime(&mut self, radio: &mut dyn RadioTx, deadline: Instant) -> Result<TimeFix, Error> {
        let gps = radio
            .time_reference()?
            .is_some_and(|reference| reference.source == sdr_hal::ReferenceSource::Gps);
        let mut source: Box<dyn SystemTimeSource> = if gps {
            info!("bts: the radio reports GPS time, using it as the system time source");
            Box::new(GpsReferenceSource::new())
        } else {
            info!(
                "bts: the radio reports no GPS time, using the host clock as the system time source"
            );
            Box::new(HostClockSource::new())
        };
        if let Some(observer) = self.observer.take() {
            source.set_wait_observer(observer);
        }
        let fix = source.prime(radio, deadline)?;
        self.chosen = Some(source);
        Ok(fix)
    }

    fn observe(&mut self) -> Result<Option<TimeFix>, Error> {
        match self.chosen.as_mut() {
            Some(source) => source.observe(),
            None => Ok(None),
        }
    }

    fn oscillator(&self) -> Option<OscillatorStatus> {
        self.chosen.as_ref()?.oscillator()
    }

    fn clock_status(&self) -> Option<sdr_hal::ClockStatus> {
        self.chosen.as_ref()?.clock_status()
    }

    fn set_wait_observer(&mut self, observer: WaitObserver) {
        self.observer = Some(observer);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TimeConfig {
    pub source: TimeSourceSetting,
    /// Seconds TX startup waits for the source to report a locked fix.
    pub lock_timeout_s: u64,
    /// Offset from a GPS source that logs a warning. C.S0010-E §4.2.1.1
    /// recommends pilot time alignment within 3 µs.
    pub warn_offset_us: u64,
    /// Offset from a GPS source that mutes TX. Zero disables muting.
    /// C.S0010-E §4.2.1.1 requires pilot time alignment within 10 µs.
    pub mute_offset_us: u64,
}

/// Long enough for a GPS receiver that starts without a fix.
const DEFAULT_LOCK_TIMEOUT_S: u64 = 600;
const DEFAULT_WARN_OFFSET_US: u64 = 3;
const DEFAULT_MUTE_OFFSET_US: u64 = 10;

impl Default for TimeConfig {
    fn default() -> Self {
        Self {
            source: TimeSourceSetting::Auto,
            lock_timeout_s: DEFAULT_LOCK_TIMEOUT_S,
            warn_offset_us: DEFAULT_WARN_OFFSET_US,
            mute_offset_us: DEFAULT_MUTE_OFFSET_US,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TimeVerdict {
    Nominal,
    /// The source lost lock. The cell keeps running on the device oscillator.
    Holdover,
    Warn,
    Mute,
}

/// Limits apply to GPS sources only. A host clock read jitters by more than
/// the limits and does not indicate a timing fault.
///
/// A source that is not locked cannot show its own drift as an offset, so its
/// stated uncertainty counts toward the limits.
pub(super) fn evaluate_observation(
    config: &TimeConfig,
    source: TimeSourceKind,
    lock: TimeLock,
    offset_ns: i64,
    uncertainty_ns: u64,
) -> TimeVerdict {
    if source != TimeSourceKind::Gps {
        return TimeVerdict::Nominal;
    }
    if lock == TimeLock::Unlocked && config.mute_offset_us > 0 {
        return TimeVerdict::Mute;
    }
    let drift_ns = if lock == TimeLock::Locked {
        0
    } else {
        uncertainty_ns
    };
    let offset_ns = offset_ns.unsigned_abs().saturating_add(drift_ns);
    if config.mute_offset_us > 0
        && offset_ns > config.mute_offset_us.saturating_mul(NANOS_PER_MICROSECOND)
    {
        return TimeVerdict::Mute;
    }
    if offset_ns > config.warn_offset_us.saturating_mul(NANOS_PER_MICROSECOND) {
        return TimeVerdict::Warn;
    }
    if lock != TimeLock::Locked {
        return TimeVerdict::Holdover;
    }
    TimeVerdict::Nominal
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimeStatus {
    pub source: TimeSourceKind,
    pub lock: TimeLock,
    pub leap_seconds: u8,
    /// Air clock minus the source at the last observation. `None` before the
    /// first observation.
    pub offset_ns: Option<i64>,
    pub tx_muted: bool,
    /// Present when the radio clock is disciplined to the source.
    pub oscillator: Option<OscillatorStatus>,
    /// Stated uncertainty of the source at the last observation.
    pub uncertainty_ns: Option<u64>,
    /// Present when the radio reports the state of a GPS-disciplined clock.
    pub gps: Option<GpsStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpsStatus {
    pub clock: sdr_hal::ClockStatus,
    /// When the lock state last changed, in Unix milliseconds.
    pub lock_changed_unix_ms: u64,
    /// When startup stops waiting for lock, in Unix milliseconds. Present only while
    /// it waits.
    pub lock_deadline_unix_ms: Option<u64>,
    pub warn_offset_ns: u64,
    pub mute_offset_ns: u64,
}

struct AirClockState {
    epoch: Instant,
    chip_rate: u64,
    chip_at_epoch: AtomicI64,
    is_running: AtomicBool,
    source: AtomicU8,
    lock: AtomicU8,
    leap_seconds: AtomicU8,
    offset_ns: AtomicI64,
    has_offset: AtomicBool,
    tx_muted: AtomicBool,
    has_oscillator: AtomicBool,
    oscillator_rate_bits: AtomicU64,
    oscillator_pulse_bits: AtomicU64,
    uncertainty_ns: AtomicU64,
    lock_changed_unix_ms: AtomicU64,
    /// Zero when startup is not waiting for lock.
    lock_deadline_unix_ms: AtomicU64,
    warn_offset_ns: AtomicU64,
    mute_offset_ns: AtomicU64,
    /// Written by the time tracker and read by the management service. The TX loop
    /// never takes this lock.
    gps_clock: parking_lot::Mutex<Option<sdr_hal::ClockStatus>>,
}

fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// The cell's on-air CDMA system time, readable from any thread.
///
/// The TX loop publishes the chip-to-host-time mapping. Readers extrapolate
/// with the host monotonic clock, which is accurate to well under one 20 ms
/// frame between publications.
#[derive(Clone)]
pub struct AirClock {
    state: Arc<AirClockState>,
}

impl AirClock {
    pub fn new(chip_rate: u64) -> Self {
        Self {
            state: Arc::new(AirClockState {
                epoch: Instant::now(),
                chip_rate,
                chip_at_epoch: AtomicI64::new(0),
                is_running: AtomicBool::new(false),
                source: AtomicU8::new(TimeSourceKind::HostClock as u8),
                lock: AtomicU8::new(TimeLock::Unlocked as u8),
                leap_seconds: AtomicU8::new(0),
                offset_ns: AtomicI64::new(0),
                has_offset: AtomicBool::new(false),
                tx_muted: AtomicBool::new(false),
                has_oscillator: AtomicBool::new(false),
                oscillator_rate_bits: AtomicU64::new(0),
                oscillator_pulse_bits: AtomicU64::new(0),
                uncertainty_ns: AtomicU64::new(0),
                lock_changed_unix_ms: AtomicU64::new(unix_ms_now()),
                lock_deadline_unix_ms: AtomicU64::new(0),
                warn_offset_ns: AtomicU64::new(0),
                mute_offset_ns: AtomicU64::new(0),
                gps_clock: parking_lot::Mutex::new(None),
            }),
        }
    }

    pub(super) fn publish(&self, chip: u64, at: Instant) {
        let elapsed_chips = self.elapsed_chips(at);
        // Readers tolerate a one-publication-old mapping, so no ordering between
        // the two stores is required.
        self.state
            .chip_at_epoch
            .store(chip as i64 - elapsed_chips, Ordering::Relaxed);
        self.state.is_running.store(true, Ordering::Release);
    }

    fn elapsed_chips(&self, at: Instant) -> i64 {
        let elapsed_ns = at.saturating_duration_since(self.state.epoch).as_nanos() as i128;
        (elapsed_ns * i128::from(self.state.chip_rate) / NANOS_PER_SECOND) as i64
    }

    /// Absolute chip on air now, or `None` before TX has an anchor.
    pub fn now_chip(&self) -> Option<u64> {
        if !self.state.is_running.load(Ordering::Acquire) {
            return None;
        }
        // Relaxed: see `publish`.
        let chip =
            self.state.chip_at_epoch.load(Ordering::Relaxed) + self.elapsed_chips(Instant::now());
        Some(chip.max(0) as u64)
    }

    /// Absolute chip on air now. Before TX has an anchor this is the host
    /// clock's estimate, which is what the anchor will be seeded from.
    pub fn now_chip_or_host(&self) -> u64 {
        self.now_chip().unwrap_or_else(|| {
            time::chips_since_epoch(time::system_time_now(), self.state.chip_rate)
        })
    }

    pub(super) fn record_fix(&self, fix: &TimeFix) {
        // Status fields are independent values read for display and LP_SEC, so
        // Relaxed is sufficient.
        self.state.source.store(fix.source as u8, Ordering::Relaxed);
        let previous = self.state.lock.swap(fix.lock as u8, Ordering::Relaxed);
        if previous != fix.lock as u8 {
            self.state
                .lock_changed_unix_ms
                .store(unix_ms_now(), Ordering::Relaxed);
        }
        if fix.lock == TimeLock::Locked {
            self.state.lock_deadline_unix_ms.store(0, Ordering::Relaxed);
        }
        self.state
            .leap_seconds
            .store(fix.leap_seconds, Ordering::Relaxed);
    }

    fn record_offset(&self, offset_ns: i64, uncertainty_ns: u64) {
        self.state.offset_ns.store(offset_ns, Ordering::Relaxed);
        self.state
            .uncertainty_ns
            .store(uncertainty_ns, Ordering::Relaxed);
        self.state.has_offset.store(true, Ordering::Relaxed);
    }

    fn record_oscillator(&self, oscillator: Option<OscillatorStatus>) {
        if let Some(oscillator) = oscillator {
            self.state
                .oscillator_rate_bits
                .store(oscillator.rate_error_ppb.to_bits(), Ordering::Relaxed);
            self.state
                .oscillator_pulse_bits
                .store(oscillator.pulse_offset_ns.to_bits(), Ordering::Relaxed);
        }
        self.state
            .has_oscillator
            .store(oscillator.is_some(), Ordering::Relaxed);
    }

    fn record_gps(&self, clock: Option<sdr_hal::ClockStatus>, config: &TimeConfig) {
        self.state.warn_offset_ns.store(
            config.warn_offset_us * NANOS_PER_MICROSECOND,
            Ordering::Relaxed,
        );
        self.state.mute_offset_ns.store(
            config.mute_offset_us * NANOS_PER_MICROSECOND,
            Ordering::Relaxed,
        );
        *self.state.gps_clock.lock() = clock;
    }

    pub(super) fn record_waiting(
        &self,
        fix: &TimeFix,
        clock: Option<sdr_hal::ClockStatus>,
        deadline: Instant,
    ) {
        self.record_fix(fix);
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.state.lock_deadline_unix_ms.store(
            unix_ms_now() + remaining.as_millis() as u64,
            Ordering::Relaxed,
        );
        *self.state.gps_clock.lock() = clock;
    }

    fn set_tx_muted(&self, muted: bool) -> bool {
        self.state.tx_muted.swap(muted, Ordering::Relaxed)
    }

    pub fn is_tx_muted(&self) -> bool {
        self.state.tx_muted.load(Ordering::Relaxed)
    }

    pub fn leap_seconds(&self) -> u8 {
        self.state.leap_seconds.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> TimeStatus {
        TimeStatus {
            source: TimeSourceKind::from_u8(self.state.source.load(Ordering::Relaxed)),
            lock: TimeLock::from_u8(self.state.lock.load(Ordering::Relaxed)),
            leap_seconds: self.leap_seconds(),
            offset_ns: self
                .state
                .has_offset
                .load(Ordering::Relaxed)
                .then(|| self.state.offset_ns.load(Ordering::Relaxed)),
            tx_muted: self.is_tx_muted(),
            oscillator: self.state.has_oscillator.load(Ordering::Relaxed).then(|| {
                OscillatorStatus {
                    rate_error_ppb: f64::from_bits(
                        self.state.oscillator_rate_bits.load(Ordering::Relaxed),
                    ),
                    pulse_offset_ns: f64::from_bits(
                        self.state.oscillator_pulse_bits.load(Ordering::Relaxed),
                    ),
                }
            }),
            uncertainty_ns: self
                .state
                .has_offset
                .load(Ordering::Relaxed)
                .then(|| self.state.uncertainty_ns.load(Ordering::Relaxed)),
            gps: (*self.state.gps_clock.lock()).map(|clock| {
                let deadline = self.state.lock_deadline_unix_ms.load(Ordering::Relaxed);
                GpsStatus {
                    clock,
                    lock_changed_unix_ms: self.state.lock_changed_unix_ms.load(Ordering::Relaxed),
                    lock_deadline_unix_ms: (deadline != 0).then_some(deadline),
                    warn_offset_ns: self.state.warn_offset_ns.load(Ordering::Relaxed),
                    mute_offset_ns: self.state.mute_offset_ns.load(Ordering::Relaxed),
                }
            }),
        }
    }
}

const TRACKER_INTERVAL: Duration = Duration::from_secs(1);
const TRACKER_LOG_EVERY: u64 = 60;

/// Air clock minus the source at the fix's device tick, in nanoseconds.
pub(super) fn air_offset_ns(
    fix: &TimeFix,
    anchor_tick: u64,
    anchor_chip: u64,
    chip_rate: u64,
    tick_rate: u64,
) -> i64 {
    let delta_ticks = i128::from(fix.device_tick) - i128::from(anchor_tick);
    let air_ns = i128::from(anchor_chip) * NANOS_PER_SECOND / i128::from(chip_rate.max(1))
        + delta_ticks * NANOS_PER_SECOND / i128::from(tick_rate.max(1));
    (air_ns - fix.time_ns()).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

pub(super) struct TimeTracker {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TimeTracker {
    pub(super) fn spawn(
        mut source: Box<dyn SystemTimeSource>,
        config: TimeConfig,
        air_clock: AirClock,
        anchor: Arc<TxRxAnchor>,
        chip_rate: u64,
        tick_rate: u64,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("bts-time".into())
            .spawn(move || {
                realtime::apply_background("bts-time");
                let mut observations = 0u64;
                let mut last_verdict = TimeVerdict::Nominal;
                loop {
                    thread::park_timeout(TRACKER_INTERVAL);
                    // Relaxed: a late stop only costs one more observation.
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let fix = match source.observe() {
                        Ok(Some(fix)) => fix,
                        Ok(None) => continue,
                        Err(error) => {
                            warn!("bts_time: source observation failed: {error}");
                            continue;
                        }
                    };
                    let Some((anchor_tick, anchor_chip)) = anchor.try_load() else {
                        continue;
                    };
                    let offset_ns =
                        air_offset_ns(&fix, anchor_tick, anchor_chip, chip_rate, tick_rate);
                    air_clock.record_fix(&fix);
                    air_clock.record_offset(offset_ns, fix.uncertainty_ns);
                    air_clock.record_oscillator(source.oscillator());
                    air_clock.record_gps(source.clock_status(), &config);
                    let verdict = evaluate_observation(
                        &config,
                        fix.source,
                        fix.lock,
                        offset_ns,
                        fix.uncertainty_ns,
                    );
                    let was_muted = air_clock.set_tx_muted(verdict == TimeVerdict::Mute);
                    log_observation(
                        &fix,
                        offset_ns,
                        verdict,
                        last_verdict,
                        was_muted,
                        observations,
                    );
                    last_verdict = verdict;
                    observations += 1;
                }
            })
            .expect("failed to spawn BTS time thread");
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

fn log_observation(
    fix: &TimeFix,
    offset_ns: i64,
    verdict: TimeVerdict,
    last_verdict: TimeVerdict,
    was_muted: bool,
    observations: u64,
) {
    let changed = verdict != last_verdict;
    match verdict {
        TimeVerdict::Mute if !was_muted => warn!(
            "bts_time: TX muted, air clock is {offset_ns} ns from the {:?} source (lock={:?})",
            fix.source, fix.lock
        ),
        TimeVerdict::Warn if changed => warn!(
            "bts_time: air clock is {offset_ns} ns from the {:?} source (lock={:?})",
            fix.source, fix.lock
        ),
        TimeVerdict::Holdover if changed => warn!(
            "bts_time: {:?} source lost lock (lock={:?}), holding over on the device clock, offset_ns={offset_ns}",
            fix.source, fix.lock
        ),
        TimeVerdict::Nominal if changed => info!(
            "bts_time: {:?} source nominal, offset_ns={offset_ns} lock={:?}",
            fix.source, fix.lock
        ),
        _ if observations % TRACKER_LOG_EVERY == 0 => info!(
            "bts_time: source={:?} lock={:?} leap_seconds={} offset_ns={offset_ns} uncertainty_ns={}",
            fix.source, fix.lock, fix.leap_seconds, fix.uncertainty_ns
        ),
        _ => debug!(
            "bts_time: source={:?} lock={:?} offset_ns={offset_ns}",
            fix.source, fix.lock
        ),
    }
}

impl Drop for TimeTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

pub(super) fn prime_time_source(
    source: &mut dyn SystemTimeSource,
    radio: &mut dyn RadioTx,
    lock_timeout: Duration,
) -> Result<TimeFix, Error> {
    let fix = source.prime(radio, Instant::now() + lock_timeout)?;
    if fix.lock != TimeLock::Locked {
        return Err(format!(
            "time source {:?} is not locked after {lock_timeout:?} (lock={:?})",
            fix.source, fix.lock
        )
        .into());
    }
    Ok(fix)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHIP_RATE: u64 = 1_228_800;
    const TICK_RATE: u64 = 39_321_600;

    fn fix_at(device_tick: u64, seconds: u64, subsecond_ns: u32) -> TimeFix {
        TimeFix {
            device_tick,
            seconds,
            subsecond_ns,
            leap_seconds: 0,
            source: TimeSourceKind::HostClock,
            lock: TimeLock::Locked,
            uncertainty_ns: 0,
        }
    }

    #[test]
    fn tick_at_chip_inverts_chip_at_tick_on_whole_chips() {
        let fix = fix_at(1_000_000, 1_500_000_000, 0);
        let chip = fix.chip_at_tick(1_000_000 + 32 * 5_000, CHIP_RATE, TICK_RATE);
        assert_eq!(chip, 1_500_000_000 * CHIP_RATE + 5_000);
        assert_eq!(
            fix.tick_at_chip(chip, CHIP_RATE, TICK_RATE),
            1_000_000 + 32 * 5_000
        );
    }

    #[test]
    fn tick_at_chip_does_not_depend_on_when_it_is_asked() {
        // Two cells share one reference and read the device clock at different
        // moments. Both must place the same chip on the same tick.
        let fix = fix_at(777, 1_500_000_000, 123_456_789);
        let chip = fix.chip_at_tick(50_000_000, CHIP_RATE, TICK_RATE) + 98_304;
        let later = fix.chip_at_tick(50_000_123, CHIP_RATE, TICK_RATE);
        assert!(later <= chip);
        assert_eq!(
            fix.tick_at_chip(chip, CHIP_RATE, TICK_RATE),
            fix.tick_at_chip(chip, CHIP_RATE, TICK_RATE)
        );
        let equivalent = fix_at(777 + TICK_RATE, 1_500_000_001, 123_456_789);
        assert_eq!(
            fix.tick_at_chip(chip, CHIP_RATE, TICK_RATE),
            equivalent.tick_at_chip(chip, CHIP_RATE, TICK_RATE)
        );
    }

    #[test]
    fn tick_at_chip_handles_chips_before_the_fix() {
        let fix = fix_at(10 * TICK_RATE, 100, 0);
        assert_eq!(
            fix.tick_at_chip(99 * CHIP_RATE, CHIP_RATE, TICK_RATE),
            9 * TICK_RATE
        );
    }

    #[test]
    fn air_offset_is_zero_for_an_anchor_derived_from_the_fix() {
        let fix = fix_at(4_000, 1_500_000_000, 0);
        let chip = 1_500_000_000 * CHIP_RATE + 98_304;
        let tick = fix.tick_at_chip(chip, CHIP_RATE, TICK_RATE);
        assert_eq!(air_offset_ns(&fix, tick, chip, CHIP_RATE, TICK_RATE), 0);
    }

    #[test]
    fn air_offset_reports_a_late_air_clock_as_negative() {
        let fix = fix_at(4_000, 1_500_000_000, 0);
        let chip = 1_500_000_000 * CHIP_RATE;
        // One tick late on air is one tick of time behind the source.
        let offset = air_offset_ns(&fix, 4_001, chip, CHIP_RATE, TICK_RATE);
        assert_eq!(offset, -(1_000_000_000 / TICK_RATE as i64));
    }

    #[test]
    fn host_clock_offsets_never_warn_or_mute() {
        let config = TimeConfig::default();
        assert_eq!(
            evaluate_observation(
                &config,
                TimeSourceKind::HostClock,
                TimeLock::Unlocked,
                5_000_000,
                0
            ),
            TimeVerdict::Nominal
        );
    }

    #[test]
    fn gps_offsets_follow_the_configured_limits() {
        let config = TimeConfig::default();
        let verdict = |lock, offset_ns| {
            evaluate_observation(&config, TimeSourceKind::Gps, lock, offset_ns, 0)
        };
        assert_eq!(verdict(TimeLock::Locked, 2_999), TimeVerdict::Nominal);
        assert_eq!(verdict(TimeLock::Locked, -3_001), TimeVerdict::Warn);
        assert_eq!(verdict(TimeLock::Locked, 10_001), TimeVerdict::Mute);
        assert_eq!(verdict(TimeLock::Holdover, 0), TimeVerdict::Holdover);
        assert_eq!(verdict(TimeLock::Holdover, -10_001), TimeVerdict::Mute);
    }

    #[test]
    fn holdover_uncertainty_counts_toward_the_limits() {
        let config = TimeConfig::default();
        let verdict = |lock, uncertainty_ns| {
            evaluate_observation(&config, TimeSourceKind::Gps, lock, 0, uncertainty_ns)
        };
        assert_eq!(verdict(TimeLock::Holdover, 2_999), TimeVerdict::Holdover);
        assert_eq!(verdict(TimeLock::Holdover, 3_001), TimeVerdict::Warn);
        assert_eq!(verdict(TimeLock::Holdover, 10_001), TimeVerdict::Mute);
        // A locked source shows its error as an offset, so its uncertainty is not added.
        assert_eq!(verdict(TimeLock::Locked, 10_001), TimeVerdict::Nominal);
    }

    #[test]
    fn a_gps_source_that_lost_its_reference_mutes_tx() {
        let config = TimeConfig::default();
        assert_eq!(
            evaluate_observation(&config, TimeSourceKind::Gps, TimeLock::Unlocked, 0, 0),
            TimeVerdict::Mute
        );
    }

    #[test]
    fn zero_mute_limit_disables_muting() {
        let config = TimeConfig {
            mute_offset_us: 0,
            ..TimeConfig::default()
        };
        assert_eq!(
            evaluate_observation(&config, TimeSourceKind::Gps, TimeLock::Locked, 1_000_000, 0),
            TimeVerdict::Warn
        );
    }

    #[test]
    fn air_clock_extrapolates_from_the_published_chip() {
        let clock = AirClock::new(CHIP_RATE);
        assert_eq!(clock.now_chip(), None);
        let published_at = Instant::now();
        clock.publish(10_000_000, published_at);
        thread::sleep(Duration::from_millis(20));
        let expected =
            10_000_000 + (published_at.elapsed().as_nanos() as u64 * CHIP_RATE / 1_000_000_000);
        let now = clock.now_chip().expect("clock is running");
        assert!(
            now.abs_diff(expected) < CHIP_RATE / 1_000,
            "now={now} expected={expected}"
        );
    }

    #[test]
    fn host_clock_fix_reports_utc_seconds_with_zero_leap() {
        let fix = best_host_clock_fix(|| Ok(42)).unwrap();
        let utc_seconds = chrono::Utc::now()
            .signed_duration_since(time::cdma_epoch())
            .num_seconds() as u64;
        assert_eq!(fix.device_tick, 42);
        assert!(fix.seconds.abs_diff(utc_seconds) <= 1);
        assert_eq!(fix.leap_seconds, 0);
        assert_eq!(fix.source, TimeSourceKind::HostClock);
        assert_eq!(fix.lock, TimeLock::Locked);
    }

    #[test]
    fn radio_reference_becomes_a_fix_with_the_same_time_and_state() {
        let fix = fix_from_reference(sdr_hal::TimeReference {
            device_ticks: 39_321_600_123,
            seconds: 1_479_000_000,
            subsecond_ns: 5,
            leap_seconds: 18,
            source: sdr_hal::ReferenceSource::Gps,
            lock: sdr_hal::ReferenceLock::Holdover,
            uncertainty_ns: 40,
        });
        assert_eq!(
            fix,
            TimeFix {
                device_tick: 39_321_600_123,
                seconds: 1_479_000_000,
                subsecond_ns: 5,
                leap_seconds: 18,
                source: TimeSourceKind::Gps,
                lock: TimeLock::Holdover,
                uncertainty_ns: 40,
            }
        );
    }

    #[test]
    fn radio_source_fails_on_a_radio_without_a_time_reference() {
        use sdr_hal::Radio;
        let radio: Box<dyn Radio> = Box::new(sdr_hal::NoopRadio::new(4_915_200));
        let (mut tx, _rx) = radio.split().unwrap();
        let error = RadioReferenceSource::new()
            .prime(&mut *tx, Instant::now())
            .unwrap_err();
        assert!(error.to_string().contains("no time reference"), "{error}");
    }

    struct ReferenceRadio {
        reference: sdr_hal::TimeReference,
    }

    impl RadioTx for ReferenceRadio {
        fn time_reference(&self) -> Result<Option<sdr_hal::TimeReference>, sdr_hal::error::Error> {
            Ok(Some(self.reference))
        }
        fn tx_sample_rate_hz(&self) -> f64 {
            4_915_200.0
        }
        fn tick_rate(&self) -> u64 {
            TICK_RATE
        }
        fn get_hardware_time(&self) -> Result<u64, sdr_hal::error::Error> {
            Ok(self.reference.device_ticks)
        }
        fn transmit(
            &mut self,
            _samples: &[num::complex::Complex32],
        ) -> Result<(), sdr_hal::error::Error> {
            Ok(())
        }
        fn enable_transmit(&mut self, _enable: bool) -> Result<(), sdr_hal::error::Error> {
            Ok(())
        }
    }

    fn reference(
        source: sdr_hal::ReferenceSource,
        lock: sdr_hal::ReferenceLock,
    ) -> sdr_hal::TimeReference {
        sdr_hal::TimeReference {
            device_ticks: 39_321_600_123,
            seconds: 1_479_000_000,
            subsecond_ns: 5,
            leap_seconds: 0,
            source,
            lock,
            uncertainty_ns: 60,
        }
    }

    #[test]
    fn gps_source_fails_on_a_radio_without_a_time_reference() {
        use sdr_hal::Radio;
        let radio: Box<dyn Radio> = Box::new(sdr_hal::NoopRadio::new(4_915_200));
        let (mut tx, _rx) = radio.split().unwrap();
        let error = GpsReferenceSource::new()
            .prime(&mut *tx, Instant::now())
            .unwrap_err();
        assert!(error.to_string().contains("no GPS time"), "{error}");
    }

    #[test]
    fn gps_source_does_not_accept_a_host_clock_reference() {
        let mut radio = ReferenceRadio {
            reference: reference(
                sdr_hal::ReferenceSource::HostClock,
                sdr_hal::ReferenceLock::Locked,
            ),
        };
        let error = GpsReferenceSource::new()
            .prime(&mut radio, Instant::now())
            .unwrap_err();
        assert!(error.to_string().contains("no GPS time"), "{error}");
    }

    #[test]
    fn gps_source_returns_a_locked_gps_fix() {
        let mut radio = ReferenceRadio {
            reference: reference(
                sdr_hal::ReferenceSource::Gps,
                sdr_hal::ReferenceLock::Locked,
            ),
        };
        let fix = prime_time_source(
            &mut GpsReferenceSource::new(),
            &mut radio,
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(fix.source, TimeSourceKind::Gps);
        assert_eq!(fix.lock, TimeLock::Locked);
        assert_eq!(fix.seconds, 1_479_000_000);
    }

    #[test]
    fn startup_fails_when_gps_has_no_fix_by_the_deadline() {
        let mut radio = ReferenceRadio {
            reference: reference(
                sdr_hal::ReferenceSource::Gps,
                sdr_hal::ReferenceLock::Unlocked,
            ),
        };
        let error = prime_time_source(
            &mut GpsReferenceSource::new(),
            &mut radio,
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert!(error.to_string().contains("not locked"), "{error}");
    }

    fn gps_clock(receiver_fix: bool) -> sdr_hal::ClockStatus {
        sdr_hal::ClockStatus {
            lock: sdr_hal::ReferenceLock::Unlocked,
            rate_error_ppb: 0.0,
            phase_error_ns: 0.0,
            accepted_pulses: 0,
            rejected_pulses: 0,
            receiver_fix,
            satellites: Some(3),
            receiver_unix_seconds: None,
            position: None,
            hdop: None,
            settled: false,
            rate_stability_ppb: None,
        }
    }

    #[test]
    fn a_source_startup_waits_on_is_reported_with_its_deadline() {
        let air_clock = AirClock::new(CHIP_RATE);
        assert_eq!(air_clock.status().gps, None);
        let waiting = fix_from_reference(reference(
            sdr_hal::ReferenceSource::Gps,
            sdr_hal::ReferenceLock::Unlocked,
        ));
        air_clock.record_waiting(
            &waiting,
            Some(gps_clock(false)),
            Instant::now() + Duration::from_secs(600),
        );
        let status = air_clock.status();
        assert_eq!(status.source, TimeSourceKind::Gps);
        assert_eq!(status.lock, TimeLock::Unlocked);
        let gps = status.gps.unwrap();
        assert_eq!(gps.clock.satellites, Some(3));
        let deadline = gps.lock_deadline_unix_ms.unwrap();
        assert!(deadline > unix_ms_now() + 590_000 && deadline <= unix_ms_now() + 600_000);

        let locked = fix_from_reference(reference(
            sdr_hal::ReferenceSource::Gps,
            sdr_hal::ReferenceLock::Locked,
        ));
        air_clock.record_fix(&locked);
        let gps = air_clock.status().gps.unwrap();
        assert_eq!(gps.lock_deadline_unix_ms, None);
        assert!(gps.lock_changed_unix_ms <= unix_ms_now());
    }

    #[test]
    fn auto_passes_its_wait_observer_to_the_source_it_chooses() {
        let mut radio = ReferenceRadio {
            reference: reference(
                sdr_hal::ReferenceSource::Gps,
                sdr_hal::ReferenceLock::Unlocked,
            ),
        };
        let polls = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let mut source = AutoSource::new();
        source.set_wait_observer(Box::new({
            let polls = std::sync::Arc::clone(&polls);
            move |fix, _clock, _deadline| {
                assert_eq!(fix.lock, TimeLock::Unlocked);
                polls.fetch_add(1, Ordering::Relaxed);
            }
        }));
        let fix = source
            .prime(&mut radio, Instant::now() + Duration::from_millis(700))
            .unwrap();
        assert_eq!(fix.lock, TimeLock::Unlocked);
        assert!(polls.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn the_time_source_defaults_to_auto() {
        assert_eq!(TimeConfig::default().source, TimeSourceSetting::Auto);
        let parsed: TimeConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed.source, TimeSourceSetting::Auto);
    }

    #[test]
    fn auto_uses_gps_when_the_radio_reports_it() {
        let mut radio = ReferenceRadio {
            reference: reference(
                sdr_hal::ReferenceSource::Gps,
                sdr_hal::ReferenceLock::Locked,
            ),
        };
        let fix =
            prime_time_source(&mut AutoSource::new(), &mut radio, Duration::from_secs(1)).unwrap();
        assert_eq!(fix.source, TimeSourceKind::Gps);
        assert_eq!(fix.seconds, 1_479_000_000);
    }

    #[test]
    fn auto_uses_the_host_clock_when_the_radio_reports_no_gps_time() {
        let mut shared = ReferenceRadio {
            reference: reference(
                sdr_hal::ReferenceSource::HostClock,
                sdr_hal::ReferenceLock::Locked,
            ),
        };
        let fix =
            prime_time_source(&mut AutoSource::new(), &mut shared, Duration::from_secs(1)).unwrap();
        assert_eq!(fix.source, TimeSourceKind::HostClock);

        use sdr_hal::Radio;
        let radio: Box<dyn Radio> = Box::new(sdr_hal::NoopRadio::new(4_915_200));
        let (mut tx, _rx) = radio.split().unwrap();
        let fix =
            prime_time_source(&mut AutoSource::new(), &mut *tx, Duration::from_secs(1)).unwrap();
        assert_eq!(fix.source, TimeSourceKind::HostClock);
    }

    #[test]
    fn auto_does_not_fall_back_when_gps_has_no_fix() {
        let mut radio = ReferenceRadio {
            reference: reference(
                sdr_hal::ReferenceSource::Gps,
                sdr_hal::ReferenceLock::Unlocked,
            ),
        };
        let error = prime_time_source(
            &mut AutoSource::new(),
            &mut radio,
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert!(error.to_string().contains("not locked"), "{error}");
    }
}
