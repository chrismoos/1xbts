use std::sync::Arc;

use cdma_common::lac::InfoRecordList;
use cdma_common::lac::paging_messages::{
    CallingPartyNumberRecord, InfoRecordType, InformationRecord, display_tag,
    presentation_indicator, screening_indicator,
};
use cdma_hlr::model::{CnirMode, ServiceProfile};
use cdma_hlr::repository::HlrRepository;
use cdma_ios::MsInformationRecords;
use log::warn;

/// The longest Calling Party Number the MSC presents, the E.164 maximum.
const MAX_CALLER_DIGITS: usize = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presentation {
    Allowed,
    Restricted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirecting {
    pub number: String,
    /// C.S0005-E Table 3.7.5.11-1 REDIRECTION_REASON.
    pub reason: u8,
    /// Forwarding hops so far, bounded by `MAX_FORWARD_HOPS`.
    pub hops: u8,
}

/// The identity a terminating mobile is offered for its caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallerIdentity {
    pub number: Option<String>,
    /// When unset, the caller ID name or display name is used.
    pub name: Option<String>,
    /// A per-call or network choice. When unset, the caller's CNIR mode
    /// decides.
    pub presentation: Option<Presentation>,
    pub redirecting: Option<Redirecting>,
}

impl CallerIdentity {
    pub fn number(number: Option<String>) -> Self {
        Self {
            number: number.filter(|digits| !digits.is_empty()),
            ..Self::default()
        }
    }
}

/// The presentation of an originating subscriber for one call (S.R0006-509).
/// A permanent restriction cannot be lifted per call.
pub fn resolve_presentation(mode: CnirMode, per_call: Option<Presentation>) -> Presentation {
    match (mode, per_call) {
        (CnirMode::PermanentlyRestricted, _) => Presentation::Restricted,
        (CnirMode::NotAuthorized, _) => Presentation::Allowed,
        (_, Some(choice)) => choice,
        (CnirMode::RestrictedDefault, None) => Presentation::Restricted,
        (CnirMode::AllowedDefault, None) => Presentation::Allowed,
    }
}

fn caller_digits(number: &str) -> String {
    number
        .chars()
        .filter(char::is_ascii_digit)
        .take(MAX_CALLER_DIGITS)
        .collect()
}

/// The alert records for a terminating mobile with `callee` as its profile
/// (A.S0014-D 4.2.55, C.S0005-E 3.7.5). The Calling Party Number record is
/// included when the callee has CNIP. A restricted number is sent with
/// PI restricted and no digits. The name is included as an Extended Display
/// calling party name when the callee has CNAP and the number is presented.
pub async fn alert_records(
    caller: Option<&CallerIdentity>,
    callee: &ServiceProfile,
    hlr_repo: &Arc<dyn HlrRepository>,
) -> Option<MsInformationRecords> {
    let caller = caller?;
    let digits = caller
        .number
        .as_deref()
        .map(caller_digits)
        .unwrap_or_default();
    let subscriber = if digits.is_empty() {
        None
    } else {
        match hlr_repo.get_subscriber_by_phone_number(&digits).await {
            Ok(found) => found,
            Err(error) => {
                warn!("MSC: HLR lookup for caller {digits:?} failed: {error}");
                None
            }
        }
    };
    let caller_profile = match &subscriber {
        Some(resolved) => {
            match hlr_repo
                .get_service_profile(resolved.subscriber.subscriber_id)
                .await
            {
                Ok(profile) => Some(profile),
                Err(error) => {
                    warn!("MSC: service profile lookup for caller {digits:?} failed: {error}");
                    None
                }
            }
        }
        None => None,
    };
    // A caller outside the HLR keeps the presentation the network sent.
    let cnir_mode = caller_profile
        .as_ref()
        .map_or(CnirMode::AllowedDefault, |profile| profile.cnir_mode);
    let presentation = resolve_presentation(cnir_mode, caller.presentation);
    let mut records = InfoRecordList::default();
    if callee.cnip_authorized && (!digits.is_empty() || presentation == Presentation::Restricted) {
        let (number_type, number_plan, screening) = match &subscriber {
            Some(resolved) => (
                resolved.subscriber.number_type.to_wire(),
                resolved.subscriber.number_plan.to_wire(),
                screening_indicator::NETWORK_PROVIDED,
            ),
            None => (
                Default::default(),
                Default::default(),
                screening_indicator::USER_PASSED,
            ),
        };
        let record = match presentation {
            Presentation::Allowed => CallingPartyNumberRecord {
                number_type,
                number_plan,
                presentation_indicator: presentation_indicator::ALLOWED,
                screening_indicator: screening,
                digits: digits.clone(),
            },
            Presentation::Restricted => CallingPartyNumberRecord {
                number_type: 0,
                number_plan: 0,
                presentation_indicator: presentation_indicator::RESTRICTED,
                screening_indicator: screening,
                digits: String::new(),
            },
        };
        records.0.push(InformationRecord {
            record_type: InfoRecordType::CallingPartyNumber as u8,
            data: record.encode_content_bytes(),
        });
    }
    let name = caller
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            caller_profile
                .as_ref()
                .and_then(|profile| profile.caller_id_name.clone())
        })
        .or_else(|| {
            subscriber
                .as_ref()
                .map(|resolved| resolved.subscriber.display_name.clone())
                .filter(|name| !name.trim().is_empty())
        });
    if callee.cnap_authorized && presentation == Presentation::Allowed {
        if let Some(name) = name {
            match InformationRecord::extended_display_text(display_tag::CALLING_PARTY_NAME, &name) {
                Ok(record) => records.0.push(record),
                Err(error) => warn!("MSC: caller name {name:?} not sent: {error}"),
            }
        }
    }
    cdma_ios::info_records::ms_information_records(&records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation_follows_the_cnir_mode() {
        use CnirMode::*;
        use Presentation::*;
        assert_eq!(resolve_presentation(AllowedDefault, None), Allowed);
        assert_eq!(
            resolve_presentation(AllowedDefault, Some(Restricted)),
            Restricted
        );
        assert_eq!(resolve_presentation(RestrictedDefault, None), Restricted);
        assert_eq!(
            resolve_presentation(RestrictedDefault, Some(Allowed)),
            Allowed
        );
        assert_eq!(
            resolve_presentation(PermanentlyRestricted, Some(Allowed)),
            Restricted
        );
        assert_eq!(
            resolve_presentation(NotAuthorized, Some(Restricted)),
            Allowed
        );
    }
}
