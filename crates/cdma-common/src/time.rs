use std::sync::atomic::{AtomicU8, Ordering};

use chrono::{DateTime, Duration, Utc};

pub type CdmaSystemTime = DateTime<Utc>;

const CDMA_EPOCH_UNIX_SECONDS: i64 = 315_964_800; // 1980-01-06T00:00:00Z
const NANOS_PER_SECOND: i128 = 1_000_000_000;
const NANOS_PER_20MS: i128 = 20_000_000;

pub fn cdma_epoch() -> CdmaSystemTime {
    DateTime::from_timestamp(CDMA_EPOCH_UNIX_SECONDS, 0)
        .expect("CDMA epoch timestamp must be representable")
}

static SYSTEM_TIME_LEAP_SECONDS: AtomicU8 = AtomicU8::new(0);

/// Sets the seconds [`system_time_now`] adds to host UTC. It must equal the
/// leap seconds the cells' time source reports: zero for a host-clock source,
/// GPS minus UTC for a GPS source. A mismatch offsets every system-time
/// calculation in this process from the cells' air time.
pub fn set_system_time_leap_seconds(leap_seconds: u8) {
    SYSTEM_TIME_LEAP_SECONDS.store(leap_seconds, Ordering::Relaxed);
}

pub fn system_time_leap_seconds() -> u8 {
    SYSTEM_TIME_LEAP_SECONDS.load(Ordering::Relaxed)
}

/// CDMA system time estimated from the host clock. Accurate to the host's
/// clock synchronization, which is enough to choose slots, frames and action
/// times a few frames ahead. It is not the cell's air clock.
pub fn system_time_now() -> CdmaSystemTime {
    Utc::now() + Duration::seconds(i64::from(system_time_leap_seconds()))
}

pub fn utc_from_system_time(system_time: CdmaSystemTime) -> DateTime<Utc> {
    system_time - Duration::seconds(i64::from(system_time_leap_seconds()))
}

pub fn chips_since_epoch(system_time: CdmaSystemTime, chip_rate_hz: u64) -> u64 {
    let epoch = cdma_epoch();
    let delta = system_time.signed_duration_since(epoch);
    let nanos = delta.num_nanoseconds().unwrap_or(0).max(0) as i128;
    ((nanos * chip_rate_hz as i128) / NANOS_PER_SECOND) as u64
}

pub fn system_time_from_chips(chips: u64, chip_rate_hz: u64) -> CdmaSystemTime {
    let epoch = cdma_epoch();
    let seconds = (chips / chip_rate_hz) as i64;
    let rem_chips = chips % chip_rate_hz;
    let nanos = ((rem_chips as i128) * NANOS_PER_SECOND / chip_rate_hz as i128) as i64;
    epoch + Duration::seconds(seconds) + Duration::nanoseconds(nanos)
}

pub fn system_time_20ms_frames(system_time: CdmaSystemTime) -> u64 {
    let epoch = cdma_epoch();
    let delta = system_time.signed_duration_since(epoch);
    let nanos = delta.num_nanoseconds().unwrap_or(0).max(0) as i128;
    (nanos / NANOS_PER_20MS) as u64
}
