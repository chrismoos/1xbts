//! One-way delay to a mobile from its reverse traffic receiver's timing.
//!
//! A receiver reports its tracked arrival delay once per power control group.
//! The window here averages those over one second, whatever radio
//! configuration the receiver decodes.

use cdma_common::consts::SR1_CHIP_RATE_HZ;

use crate::receiver::pipelined::pn_lc_correlator::MILLICHIPS_PER_CHIP;

/// Power control groups are 1.25 ms long.
const SR1_PCGS_PER_SECOND: u64 = 800;
const NANOSECONDS_PER_SECOND: f64 = 1e9;
/// The arrival delay is the round trip, out on the forward link and back.
const PATHS_PER_ROUND_TRIP: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrafficDelayMeasurement {
    pub timestamp_ms: u64,
    pub one_way_delay_ns: f32,
}

#[derive(Debug, Default)]
pub(crate) struct TrafficDelayWindow {
    second: u64,
    sum_millichips: i64,
    count: u32,
}

impl TrafficDelayWindow {
    /// Adds one reading. Returns the mean one-way delay of the previous second
    /// in nanoseconds when `abs_pcg` starts a new one.
    pub(crate) fn record(&mut self, abs_pcg: u64, arrival_delay_millichips: i64) -> Option<f32> {
        let second = abs_pcg / SR1_PCGS_PER_SECOND;
        let completed = (second != self.second && self.count > 0).then(|| {
            let mean_millichips = self.sum_millichips as f64 / f64::from(self.count);
            one_way_delay_ns(mean_millichips) as f32
        });
        if second != self.second {
            *self = Self {
                second,
                ..Self::default()
            };
        }
        self.sum_millichips += arrival_delay_millichips;
        self.count += 1;
        completed
    }
}

fn one_way_delay_ns(arrival_delay_millichips: f64) -> f64 {
    arrival_delay_millichips / MILLICHIPS_PER_CHIP as f64 / PATHS_PER_ROUND_TRIP
        * NANOSECONDS_PER_SECOND
        / SR1_CHIP_RATE_HZ as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_of_readings_is_reported_when_the_next_second_starts() {
        let mut window = TrafficDelayWindow::default();
        let first_pcg = 7 * SR1_PCGS_PER_SECOND;
        assert_eq!(window.record(first_pcg, 1000), None);
        assert_eq!(window.record(first_pcg + 1, 3000), None);
        // A mean of two chips of round trip is one chip each way.
        let one_chip_ns = (NANOSECONDS_PER_SECOND / SR1_CHIP_RATE_HZ as f64) as f32;
        assert_eq!(
            window.record(first_pcg + SR1_PCGS_PER_SECOND, 500),
            Some(one_chip_ns)
        );
        assert_eq!(
            window.record(first_pcg + SR1_PCGS_PER_SECOND + 1, 500),
            None
        );
    }

    #[test]
    fn a_mobile_transmitting_early_reads_negative() {
        let mut window = TrafficDelayWindow::default();
        assert_eq!(window.record(0, -200), None);
        let delay = window.record(SR1_PCGS_PER_SECOND, 0).unwrap();
        assert!(delay < 0.0);
    }
}
