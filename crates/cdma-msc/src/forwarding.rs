//! Call forwarding (S.R0006-503, 504, 505) and voicemail routing.

use cdma_common::lac::paging_messages::redirection_reason;
use cdma_hlr::model::{ForwardingCondition, ServiceProfile};
use serde::{Deserialize, Serialize};

use crate::caller_identity::Redirecting;
use crate::media_gateway::{Diversion, DiversionReason};

/// A call that has been forwarded this many times is not forwarded again.
pub(crate) const MAX_FORWARD_HOPS: u8 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ForwardingConfig {
    pub enabled: bool,
    /// No-answer time for a row without its own value.
    pub default_no_answer_seconds: u16,
    /// Pings an idle handset when unconditional forwarding diverts a call.
    pub reminder_ring: bool,
}

impl Default for ForwardingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_no_answer_seconds: 20,
            reminder_ring: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VoicemailConfig {
    pub enabled: bool,
    /// Number on the SIP trunk that takes a deposit. The voicemail system
    /// selects the mailbox from the Diversion header.
    pub deposit_number: String,
    /// Number on the SIP trunk for retrieval.
    pub access_number: String,
    /// A subscriber who dials their own number reaches `access_number`.
    pub dial_own_number_for_mailbox: bool,
}

impl Default for VoicemailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            deposit_number: String::new(),
            access_number: String::new(),
            dial_own_number_for_mailbox: true,
        }
    }
}

impl VoicemailConfig {
    pub(crate) fn deposit_number(&self) -> Option<&str> {
        (self.enabled && !self.deposit_number.is_empty()).then_some(self.deposit_number.as_str())
    }

    pub(crate) fn access_number(&self) -> Option<&str> {
        (self.enabled && !self.access_number.is_empty()).then_some(self.access_number.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForwardReason {
    Unconditional,
    Busy,
    NoAnswer,
    /// Not registered or not answering the page. Uses the no-answer row
    /// (S.R0006-504).
    NotReachable,
}

impl ForwardReason {
    pub(crate) fn condition(self) -> ForwardingCondition {
        match self {
            Self::Unconditional => ForwardingCondition::Unconditional,
            Self::Busy => ForwardingCondition::Busy,
            Self::NoAnswer | Self::NotReachable => ForwardingCondition::NoAnswer,
        }
    }

    /// C.S0005-E Table 3.7.5.11-1.
    fn redirection_reason(self) -> u8 {
        match self {
            Self::Unconditional => redirection_reason::UNCONDITIONAL,
            Self::Busy => redirection_reason::BUSY,
            Self::NoAnswer => redirection_reason::NO_REPLY,
            Self::NotReachable => redirection_reason::UNKNOWN,
        }
    }

    fn diversion_reason(self) -> DiversionReason {
        match self {
            Self::Unconditional => DiversionReason::Unconditional,
            Self::Busy => DiversionReason::Busy,
            Self::NoAnswer => DiversionReason::NoAnswer,
            Self::NotReachable => DiversionReason::Unavailable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForwardDecision {
    pub target: String,
    pub to_voicemail: bool,
    pub redirecting: Redirecting,
    pub reason: ForwardReason,
}

impl ForwardDecision {
    pub(crate) fn diversion(&self) -> Diversion {
        Diversion {
            number: self.redirecting.number.clone(),
            reason: self.reason.diversion_reason(),
            counter: self.redirecting.hops,
        }
    }
}

/// The redirecting party of a call forwarded to this MSC over SIP.
pub(crate) fn redirecting_from_diversion(diversion: &Diversion) -> Redirecting {
    Redirecting {
        number: diversion.number.clone(),
        reason: match diversion.reason {
            DiversionReason::Unconditional => redirection_reason::UNCONDITIONAL,
            DiversionReason::Busy => redirection_reason::BUSY,
            DiversionReason::NoAnswer => redirection_reason::NO_REPLY,
            _ => redirection_reason::UNKNOWN,
        },
        hops: diversion.counter.max(1),
    }
}

/// The forward for `reason`, or `None` when the call is not forwarded. A
/// forward back to the called number or past `MAX_FORWARD_HOPS` is not taken.
pub(crate) fn decide_forward(
    policy: &ForwardingConfig,
    voicemail: &VoicemailConfig,
    called_number: &str,
    profile: &ServiceProfile,
    reason: ForwardReason,
    prior_hops: u8,
) -> Option<ForwardDecision> {
    if !policy.enabled {
        return None;
    }
    let row = profile.forwarding_for(reason.condition());
    if !row.authorized || !row.active {
        return None;
    }
    let target = if row.to_voicemail {
        voicemail.deposit_number()?.to_string()
    } else {
        row.forward_to.filter(|number| !number.is_empty())?
    };
    let hops = prior_hops.saturating_add(1);
    if hops > MAX_FORWARD_HOPS || target == called_number {
        return None;
    }
    Some(ForwardDecision {
        target,
        to_voicemail: row.to_voicemail,
        redirecting: Redirecting {
            number: called_number.to_string(),
            reason: reason.redirection_reason(),
            hops,
        },
        reason,
    })
}

/// Seconds a call alerts before no-answer forwarding, or `None` when the
/// subscriber has no active no-answer forward.
pub(crate) fn no_answer_seconds(
    policy: &ForwardingConfig,
    voicemail: &VoicemailConfig,
    profile: &ServiceProfile,
) -> Option<u16> {
    if !policy.enabled {
        return None;
    }
    let row = profile.forwarding_for(ForwardingCondition::NoAnswer);
    let routable = if row.to_voicemail {
        voicemail.deposit_number().is_some()
    } else {
        row.forward_to
            .as_deref()
            .is_some_and(|number| !number.is_empty())
    };
    (row.authorized && row.active && routable).then(|| {
        row.no_answer_seconds
            .unwrap_or(policy.default_no_answer_seconds)
    })
}

/// The inbound SIP session of a call that is being routed.
#[derive(Debug, Clone)]
pub(crate) struct InboundLeg {
    pub session_id: String,
    pub codec: String,
    /// The gateway handle when the session was already registered.
    pub handle: Option<crate::media_gateway::CallHandle>,
}

/// An inbound SIP call forwarded to an external number. The MSC relays media
/// between the two gateway legs.
#[derive(Debug, Clone)]
pub(crate) struct Hairpin {
    pub session_id: String,
    pub codec: String,
    pub inbound: crate::media_gateway::CallHandle,
    pub outbound: crate::media_gateway::CallHandle,
    pub progress_sent: bool,
    pub answered: bool,
}

/// The tone a mobile caller hears before its call is cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallerTreatment {
    Confirm,
    Reorder,
    Busy,
}

impl CallerTreatment {
    pub(crate) fn feature(accepted: bool) -> Self {
        if accepted {
            Self::Confirm
        } else {
            Self::Reorder
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ForwardingState {
    /// Alerting calls with an active no-answer forward, by terminating call.
    pub no_answer: std::collections::HashMap<crate::call_control::CallId, std::time::Instant>,
    /// Mobile callers that hear a treatment tone once assigned, then clear.
    pub feature_treatments: std::collections::HashMap<crate::call_control::CallId, CallerTreatment>,
    pub hairpins: Vec<Hairpin>,
}

impl ForwardingState {
    pub(crate) fn hairpin_index(&self, handle: crate::media_gateway::CallHandle) -> Option<usize> {
        self.hairpins
            .iter()
            .position(|hairpin| hairpin.inbound == handle || hairpin.outbound == handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdma_hlr::model::CallForwarding;

    fn profile(condition: ForwardingCondition, target: &str) -> ServiceProfile {
        ServiceProfile {
            forwarding: vec![CallForwarding {
                condition,
                authorized: true,
                active: true,
                forward_to: Some(target.to_string()),
                to_voicemail: false,
                no_answer_seconds: Some(12),
            }],
            ..ServiceProfile::default()
        }
    }

    #[test]
    fn default_profile_forwards_busy_and_no_answer_only_when_voicemail_is_configured() {
        let policy = ForwardingConfig::default();
        let profile = ServiceProfile::default();
        let off = VoicemailConfig::default();
        for reason in [
            ForwardReason::Busy,
            ForwardReason::NoAnswer,
            ForwardReason::NotReachable,
        ] {
            assert!(decide_forward(&policy, &off, "5551000", &profile, reason, 0).is_none());
        }
        assert_eq!(no_answer_seconds(&policy, &off, &profile), None);

        let on = VoicemailConfig {
            enabled: true,
            deposit_number: "8000".into(),
            ..VoicemailConfig::default()
        };
        for reason in [
            ForwardReason::Busy,
            ForwardReason::NoAnswer,
            ForwardReason::NotReachable,
        ] {
            let decision = decide_forward(&policy, &on, "5551000", &profile, reason, 0).unwrap();
            assert_eq!(decision.target, "8000");
            assert!(decision.to_voicemail);
        }
        assert!(
            decide_forward(
                &policy,
                &on,
                "5551000",
                &profile,
                ForwardReason::Unconditional,
                0
            )
            .is_none()
        );
        assert_eq!(
            no_answer_seconds(&policy, &on, &profile),
            Some(policy.default_no_answer_seconds)
        );
    }

    #[test]
    fn active_rows_forward_with_the_redirecting_number() {
        let policy = ForwardingConfig::default();
        let voicemail = VoicemailConfig::default();
        let profile = profile(ForwardingCondition::Unconditional, "5552000");
        let decision = decide_forward(
            &policy,
            &voicemail,
            "5551000",
            &profile,
            ForwardReason::Unconditional,
            0,
        )
        .unwrap();
        assert_eq!(decision.target, "5552000");
        assert_eq!(decision.redirecting.number, "5551000");
        assert_eq!(
            decision.redirecting.reason,
            redirection_reason::UNCONDITIONAL
        );
        assert_eq!(decision.diversion().counter, 1);
        assert!(
            decide_forward(
                &policy,
                &voicemail,
                "5551000",
                &profile,
                ForwardReason::Busy,
                0
            )
            .is_none()
        );
    }

    #[test]
    fn hop_limit_loops_and_voicemail_without_a_number_are_refused() {
        let policy = ForwardingConfig::default();
        let voicemail = VoicemailConfig::default();
        let profile = profile(ForwardingCondition::Busy, "5552000");
        assert!(
            decide_forward(
                &policy,
                &voicemail,
                "5551000",
                &profile,
                ForwardReason::Busy,
                3
            )
            .is_none()
        );
        assert!(
            decide_forward(
                &policy,
                &voicemail,
                "5552000",
                &profile,
                ForwardReason::Busy,
                0
            )
            .is_none()
        );
        let mut to_voicemail = profile.clone();
        to_voicemail.forwarding[0].to_voicemail = true;
        assert!(
            decide_forward(
                &policy,
                &voicemail,
                "5551000",
                &to_voicemail,
                ForwardReason::Busy,
                0
            )
            .is_none()
        );
        let voicemail = VoicemailConfig {
            enabled: true,
            deposit_number: "5559999".into(),
            ..VoicemailConfig::default()
        };
        let decision = decide_forward(
            &policy,
            &voicemail,
            "5551000",
            &to_voicemail,
            ForwardReason::Busy,
            0,
        )
        .unwrap();
        assert_eq!(decision.target, "5559999");
        assert!(decision.to_voicemail);
    }

    #[test]
    fn not_reachable_uses_the_no_answer_row() {
        let policy = ForwardingConfig::default();
        let voicemail = VoicemailConfig::default();
        let profile = profile(ForwardingCondition::NoAnswer, "5552000");
        assert!(
            decide_forward(
                &policy,
                &voicemail,
                "5551000",
                &profile,
                ForwardReason::NotReachable,
                0
            )
            .is_some()
        );
        assert_eq!(no_answer_seconds(&policy, &voicemail, &profile), Some(12));
    }
}
