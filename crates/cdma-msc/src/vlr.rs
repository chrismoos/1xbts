use std::time::Duration;

use cdma_hlr::model::RegistrationBinding;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// C.S0005-E 2.6.5.1.3: a timer-based registration every 2^(REG_PRD/4) x 80 ms.
const REG_PRD_TICK_SECS: f64 = 0.08;
const REG_PRD_DOUBLINGS_PER_STEP: f64 = 4.0;
/// Allowance for access-probe delay on top of the missed periods.
const REGISTRATION_GRACE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VlrConfig {
    /// 0 disables the check.
    pub missed_registrations: u32,
    /// For base stations that do not report REG_PRD. 0 disables.
    pub inactive_after_secs: u64,
}

impl Default for VlrConfig {
    fn default() -> Self {
        Self {
            missed_registrations: 2,
            inactive_after_secs: 0,
        }
    }
}

/// How often mobiles served by a base station register on their own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RegistrationPeriod {
    /// REG_PRD 0. Mobiles do not register on a timer.
    Untimed,
    Every(Duration),
    Unknown,
}

impl RegistrationPeriod {
    pub fn from_reg_prd(reg_prd: u8) -> Self {
        if reg_prd == 0 {
            return Self::Untimed;
        }
        let ticks = 2f64.powf(f64::from(reg_prd) / REG_PRD_DOUBLINGS_PER_STEP);
        Self::Every(Duration::from_secs_f64(ticks * REG_PRD_TICK_SECS))
    }

    /// The period of a base station from its cells' REG_PRD. A mobile can
    /// register on any of them, so the longest period applies, and one cell
    /// without timer registration makes the whole base station untimed.
    pub fn of_cells(reg_prds: impl IntoIterator<Item = Option<u8>>) -> Self {
        let mut longest: Option<Duration> = None;
        let mut unknown = false;
        for reg_prd in reg_prds {
            match reg_prd.map(Self::from_reg_prd) {
                Some(Self::Untimed) => return Self::Untimed,
                Some(Self::Every(period)) => {
                    longest = Some(longest.map_or(period, |current| current.max(period)));
                }
                Some(Self::Unknown) | None => unknown = true,
            }
        }
        match longest {
            Some(period) if !unknown => Self::Every(period),
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Presence {
    Online,
    Inactive { silent_for: Duration },
}

impl VlrConfig {
    fn inactive_after(&self, period: RegistrationPeriod) -> Option<Duration> {
        match period {
            RegistrationPeriod::Untimed => None,
            RegistrationPeriod::Every(_) if self.missed_registrations == 0 => None,
            RegistrationPeriod::Every(period) => {
                Some(period * self.missed_registrations + REGISTRATION_GRACE)
            }
            RegistrationPeriod::Unknown => (self.inactive_after_secs > 0)
                .then(|| Duration::from_secs(self.inactive_after_secs)),
        }
    }

    pub(crate) fn presence(
        &self,
        binding: &RegistrationBinding,
        period: RegistrationPeriod,
        now: DateTime<Utc>,
    ) -> Presence {
        let Some(limit) = self.inactive_after(period) else {
            return Presence::Online;
        };
        let last_heard = binding.last_registered_at.max(binding.last_seen_at);
        let silent_for = (now - last_heard).to_std().unwrap_or_default();
        if silent_for > limit {
            Presence::Inactive { silent_for }
        } else {
            Presence::Online
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdma_hlr::model::RegistrationState;

    fn binding(last_heard: DateTime<Utc>) -> RegistrationBinding {
        RegistrationBinding {
            subscriber_id: uuid::Uuid::nil(),
            serving_bs_id: "bts-1".into(),
            state: RegistrationState::Registered,
            imsi: None,
            esn: None,
            meid: None,
            mob_p_rev: None,
            pgslot: None,
            slot_cycle_index: None,
            last_msg_seq: None,
            last_registered_at: last_heard,
            last_seen_at: last_heard,
            updated_at: last_heard,
        }
    }

    fn silent(seconds: i64) -> (RegistrationBinding, DateTime<Utc>) {
        let now = Utc::now();
        (binding(now - chrono::Duration::seconds(seconds)), now)
    }

    #[test]
    fn reg_prd_follows_the_c_s0005_formula() {
        let RegistrationPeriod::Every(period) = RegistrationPeriod::from_reg_prd(35) else {
            panic!("REG_PRD 35 is timed");
        };
        assert_eq!(period.as_millis(), 34_443);
        assert_eq!(
            RegistrationPeriod::from_reg_prd(0),
            RegistrationPeriod::Untimed
        );
    }

    #[test]
    fn the_longest_cell_period_applies() {
        assert_eq!(
            RegistrationPeriod::of_cells([Some(35), Some(39)]),
            RegistrationPeriod::from_reg_prd(39)
        );
        assert_eq!(
            RegistrationPeriod::of_cells([Some(35), Some(0), None]),
            RegistrationPeriod::Untimed
        );
        assert_eq!(
            RegistrationPeriod::of_cells([Some(35), None]),
            RegistrationPeriod::Unknown
        );
        assert_eq!(
            RegistrationPeriod::of_cells([]),
            RegistrationPeriod::Unknown
        );
    }

    #[test]
    fn a_mobile_is_inactive_after_the_missed_registrations() {
        let config = VlrConfig::default();
        let period = RegistrationPeriod::from_reg_prd(35);
        let (heard, now) = silent(70);
        assert_eq!(config.presence(&heard, period, now), Presence::Online);
        let (quiet, now) = silent(80);
        assert_eq!(
            config.presence(&quiet, period, now),
            Presence::Inactive {
                silent_for: Duration::from_secs(80)
            }
        );
    }

    #[test]
    fn the_latest_access_counts() {
        let now = Utc::now();
        let mut binding = binding(now - chrono::Duration::seconds(600));
        binding.last_seen_at = now - chrono::Duration::seconds(10);
        assert_eq!(
            VlrConfig::default().presence(&binding, RegistrationPeriod::from_reg_prd(35), now),
            Presence::Online
        );
    }

    #[test]
    fn untimed_cells_and_zero_settings_never_expire() {
        let (binding, now) = silent(86_400);
        let config = VlrConfig::default();
        assert_eq!(
            config.presence(&binding, RegistrationPeriod::Untimed, now),
            Presence::Online
        );
        assert_eq!(
            config.presence(&binding, RegistrationPeriod::Unknown, now),
            Presence::Online
        );
        let off = VlrConfig {
            missed_registrations: 0,
            ..config
        };
        assert_eq!(
            off.presence(&binding, RegistrationPeriod::from_reg_prd(35), now),
            Presence::Online
        );
    }

    #[test]
    fn the_fallback_applies_without_a_reported_period() {
        let config = VlrConfig {
            inactive_after_secs: 120,
            ..VlrConfig::default()
        };
        let (binding, now) = silent(200);
        assert_eq!(
            config.presence(&binding, RegistrationPeriod::Unknown, now),
            Presence::Inactive {
                silent_for: Duration::from_secs(200)
            }
        );
    }
}
