//! Feature codes dialed as an origination (S.R0006-502 to 505, 509).
//!
//! The digit values are North American assignments, not taken from a
//! standard. Each code can be set to an empty string to disable it.

use cdma_hlr::model::ForwardingCondition;
use serde::{Deserialize, Serialize};

use crate::caller_identity::Presentation;

const FEATURE_CODE_PREFIX: char = '*';
const END_OF_DIGITS: char = '#';

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FeatureCodesConfig {
    pub enabled: bool,
    pub forward_all_on: String,
    pub forward_all_off: Vec<String>,
    pub forward_busy_on: String,
    pub forward_busy_off: Vec<String>,
    pub forward_no_answer_on: String,
    pub forward_no_answer_off: Vec<String>,
    /// Dialed after an activation code to forward to voicemail.
    pub voicemail_modifier: String,
    pub hide_caller_id_once: String,
    pub show_caller_id_once: String,
    pub voicemail_retrieve: String,
}

impl Default for FeatureCodesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            forward_all_on: "*72".into(),
            forward_all_off: vec!["*720".into(), "*73".into()],
            forward_busy_on: "*90".into(),
            forward_busy_off: vec!["*900".into()],
            forward_no_answer_on: "*92".into(),
            forward_no_answer_off: vec!["*920".into()],
            voicemail_modifier: "8".into(),
            hide_caller_id_once: "*67".into(),
            show_caller_id_once: "*82".into(),
            voicemail_retrieve: "*86".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ForwardTarget {
    Number(String),
    Voicemail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FeatureRequest {
    Register {
        condition: ForwardingCondition,
        target: ForwardTarget,
    },
    Activate {
        condition: ForwardingCondition,
    },
    Deactivate {
        condition: ForwardingCondition,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OriginationFeature {
    /// The call is placed to `digits` with the presentation changed.
    PrefixCall {
        presentation: Presentation,
        digits: String,
    },
    /// A profile change. No call is placed.
    Request(FeatureRequest),
    VoicemailRetrieve,
    /// A `*` code that matches nothing, which gets denial treatment.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Code {
    Activate(ForwardingCondition),
    Deactivate(ForwardingCondition),
    Prefix(Presentation),
    VoicemailRetrieve,
}

impl Code {
    fn takes_digits(&self) -> bool {
        matches!(self, Self::Activate(_) | Self::Prefix(_))
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OriginationRegistry {
    codes: Vec<(String, Code)>,
    voicemail_modifier: String,
}

impl OriginationRegistry {
    pub(crate) fn from_config(config: &FeatureCodesConfig) -> Self {
        if !config.enabled {
            return Self::default();
        }
        let mut codes = Vec::new();
        let mut add = |code: &str, kind: Code| {
            if !code.is_empty() {
                codes.push((code.to_string(), kind));
            }
        };
        for (activate, deactivate, condition) in [
            (
                &config.forward_all_on,
                &config.forward_all_off,
                ForwardingCondition::Unconditional,
            ),
            (
                &config.forward_busy_on,
                &config.forward_busy_off,
                ForwardingCondition::Busy,
            ),
            (
                &config.forward_no_answer_on,
                &config.forward_no_answer_off,
                ForwardingCondition::NoAnswer,
            ),
        ] {
            add(activate, Code::Activate(condition));
            for code in deactivate {
                add(code, Code::Deactivate(condition));
            }
        }
        add(
            &config.hide_caller_id_once,
            Code::Prefix(Presentation::Restricted),
        );
        add(
            &config.show_caller_id_once,
            Code::Prefix(Presentation::Allowed),
        );
        add(&config.voicemail_retrieve, Code::VoicemailRetrieve);
        codes.sort_by_key(|(code, _)| std::cmp::Reverse(code.len()));
        Self {
            codes,
            voicemail_modifier: config.voicemail_modifier.clone(),
        }
    }

    /// `None` when the digits are an ordinary number. A code that takes no
    /// digits matches only when nothing follows it, so `*7205551234` is
    /// `*72` with `05551234` while `*720` is a deactivation.
    pub(crate) fn match_origination(&self, dialed: &str) -> Option<OriginationFeature> {
        if self.codes.is_empty() || !dialed.starts_with(FEATURE_CODE_PREFIX) {
            return None;
        }
        let dialed = dialed.strip_suffix(END_OF_DIGITS).unwrap_or(dialed);
        let matched = self.codes.iter().find_map(|(code, kind)| {
            let rest = dialed.strip_prefix(code.as_str())?;
            (kind.takes_digits() || rest.is_empty()).then_some((kind, rest))
        });
        let Some((kind, rest)) = matched else {
            return Some(OriginationFeature::Unknown);
        };
        Some(match kind {
            Code::Prefix(_) if rest.is_empty() => OriginationFeature::Unknown,
            Code::Prefix(presentation) => OriginationFeature::PrefixCall {
                presentation: *presentation,
                digits: rest.to_string(),
            },
            Code::Activate(condition) if rest.is_empty() => {
                OriginationFeature::Request(FeatureRequest::Activate {
                    condition: *condition,
                })
            }
            Code::Activate(condition) => {
                let target =
                    if !self.voicemail_modifier.is_empty() && rest == self.voicemail_modifier {
                        ForwardTarget::Voicemail
                    } else if rest.chars().all(|ch| ch.is_ascii_digit()) {
                        ForwardTarget::Number(rest.to_string())
                    } else {
                        return Some(OriginationFeature::Unknown);
                    };
                OriginationFeature::Request(FeatureRequest::Register {
                    condition: *condition,
                    target,
                })
            }
            Code::Deactivate(condition) => {
                OriginationFeature::Request(FeatureRequest::Deactivate {
                    condition: *condition,
                })
            }
            Code::VoicemailRetrieve => OriginationFeature::VoicemailRetrieve,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> OriginationRegistry {
        OriginationRegistry::from_config(&FeatureCodesConfig::default())
    }

    #[test]
    fn forwarding_codes_register_activate_and_deactivate() {
        let registry = registry();
        assert_eq!(
            registry.match_origination("*725551234"),
            Some(OriginationFeature::Request(FeatureRequest::Register {
                condition: ForwardingCondition::Unconditional,
                target: ForwardTarget::Number("5551234".into()),
            }))
        );
        assert_eq!(
            registry.match_origination("*72"),
            Some(OriginationFeature::Request(FeatureRequest::Activate {
                condition: ForwardingCondition::Unconditional
            }))
        );
        assert_eq!(
            registry.match_origination("*720"),
            Some(OriginationFeature::Request(FeatureRequest::Deactivate {
                condition: ForwardingCondition::Unconditional
            }))
        );
        assert_eq!(
            registry.match_origination("*7205551234"),
            Some(OriginationFeature::Request(FeatureRequest::Register {
                condition: ForwardingCondition::Unconditional,
                target: ForwardTarget::Number("05551234".into()),
            }))
        );
        assert_eq!(
            registry.match_origination("*928#"),
            Some(OriginationFeature::Request(FeatureRequest::Register {
                condition: ForwardingCondition::NoAnswer,
                target: ForwardTarget::Voicemail,
            }))
        );
    }

    #[test]
    fn prefix_codes_retrieve_and_unknown_codes() {
        let registry = registry();
        assert_eq!(
            registry.match_origination("*675551234"),
            Some(OriginationFeature::PrefixCall {
                presentation: Presentation::Restricted,
                digits: "5551234".into(),
            })
        );
        assert_eq!(
            registry.match_origination("*86"),
            Some(OriginationFeature::VoicemailRetrieve)
        );
        assert_eq!(
            registry.match_origination("*55"),
            Some(OriginationFeature::Unknown)
        );
        assert_eq!(registry.match_origination("5551234"), None);
        let disabled = OriginationRegistry::from_config(&FeatureCodesConfig {
            enabled: false,
            ..FeatureCodesConfig::default()
        });
        assert_eq!(disabled.match_origination("*72"), None);
    }
}
