use crate::proto::{Diversion, DiversionReason};

/// The From display name and URI of a call with withheld identity (RFC 3323 4.1.1.3).
pub(crate) const ANONYMOUS_DISPLAY: &str = "Anonymous";
pub(crate) const ANONYMOUS_URI: &str = "sip:anonymous@anonymous.invalid";

pub(crate) fn from_display_name(
    privacy: bool,
    caller_name: Option<&str>,
    caller_id: &str,
) -> String {
    if privacy {
        ANONYMOUS_DISPLAY.to_string()
    } else {
        caller_name.unwrap_or(caller_id).to_string()
    }
}

/// True when a Privacy header value asks for the identity to be withheld
/// (RFC 3323 4.2, RFC 3325 9.3).
pub(crate) fn privacy_requested(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        value.split([';', ',']).map(str::trim).any(|token| {
            ["id", "user", "header"]
                .iter()
                .any(|t| token.eq_ignore_ascii_case(t))
        })
    })
}

/// The user part of the first URI in a P-Asserted-Identity value, without a
/// leading `+` (RFC 3325 9.1).
pub(crate) fn asserted_user(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let start = ["sip:", "sips:", "tel:"]
        .iter()
        .filter_map(|scheme| lower.find(scheme).map(|at| at + scheme.len()))
        .min()?;
    let user: String = value[start..]
        .chars()
        .take_while(|ch| !matches!(ch, '@' | ';' | '>' | ',' | ' '))
        .collect();
    let user = user.trim_start_matches('+').to_string();
    (!user.is_empty()).then_some(user)
}

fn diversion_reason(reason: DiversionReason) -> &'static str {
    match reason {
        DiversionReason::Unknown => "unknown",
        DiversionReason::UserBusy => "user-busy",
        DiversionReason::NoAnswer => "no-answer",
        DiversionReason::Unconditional => "unconditional",
        DiversionReason::DoNotDisturb => "do-not-disturb",
        DiversionReason::Unavailable => "unavailable",
    }
}

/// Header lines for an outbound INVITE, each ending in CRLF. A private call
/// gets Privacy: id and the real caller in P-Asserted-Identity
/// (RFC 3325 9.1). A forwarded call gets a Diversion header (RFC 5806).
pub(crate) fn outbound_headers(
    caller_id: &str,
    from_domain: &str,
    privacy: bool,
    diversion: Option<&Diversion>,
) -> String {
    let mut headers = String::new();
    if privacy {
        headers.push_str("Privacy: id\r\n");
        headers.push_str(&format!(
            "P-Asserted-Identity: <sip:{caller_id}@{from_domain}>\r\n"
        ));
    }
    if let Some(diversion) = diversion.filter(|d| !d.number.is_empty()) {
        headers.push_str(&format!(
            "Diversion: <sip:{}@{from_domain}>;reason={};counter={}\r\n",
            diversion.number,
            diversion_reason(diversion.reason()),
            diversion.counter.max(1)
        ));
    }
    headers
}

/// The first entry of a Diversion header value (RFC 5806 4). A missing
/// counter is one.
pub(crate) fn parse_diversion(value: &str) -> Option<Diversion> {
    let entry = value.split(',').next()?;
    let number = asserted_user(entry)?;
    let mut reason = DiversionReason::Unknown;
    let mut counter = 1;
    let params = entry.rsplit_once('>').map_or(entry, |(_, params)| params);
    for param in params.split(';').map(str::trim) {
        let Some((name, value)) = param.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        match name.trim().to_ascii_lowercase().as_str() {
            "reason" => {
                reason = match value.to_ascii_lowercase().as_str() {
                    "user-busy" => DiversionReason::UserBusy,
                    "no-answer" => DiversionReason::NoAnswer,
                    "unconditional" => DiversionReason::Unconditional,
                    "do-not-disturb" => DiversionReason::DoNotDisturb,
                    "unavailable" => DiversionReason::Unavailable,
                    _ => DiversionReason::Unknown,
                }
            }
            "counter" => counter = value.parse().unwrap_or(1),
            _ => {}
        }
    }
    Some(Diversion {
        number,
        reason: reason as i32,
        counter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_display_name_prefers_the_caller_name_unless_private() {
        assert_eq!(
            from_display_name(false, Some("Front Desk"), "5551234"),
            "Front Desk"
        );
        assert_eq!(from_display_name(false, None, "5551234"), "5551234");
        assert_eq!(
            from_display_name(true, Some("Front Desk"), "5551234"),
            ANONYMOUS_DISPLAY
        );
    }

    #[test]
    fn privacy_tokens_are_recognized() {
        assert!(privacy_requested(Some("id")));
        assert!(privacy_requested(Some("user; critical")));
        assert!(privacy_requested(Some("Header")));
        assert!(!privacy_requested(Some("none")));
        assert!(!privacy_requested(None));
    }

    #[test]
    fn asserted_user_is_read_from_sip_and_tel_uris() {
        assert_eq!(
            asserted_user("\"Ada\" <sip:+15551212@example.invalid>").as_deref(),
            Some("15551212")
        );
        assert_eq!(
            asserted_user("<tel:+15551212>").as_deref(),
            Some("15551212")
        );
        assert_eq!(asserted_user("garbage"), None);
    }

    #[test]
    fn outbound_headers_include_privacy_and_diversion() {
        let diversion = Diversion {
            number: "5551000".into(),
            reason: DiversionReason::NoAnswer as i32,
            counter: 1,
        };
        assert_eq!(
            outbound_headers("5551212", "gw.invalid", true, Some(&diversion)),
            "Privacy: id\r\nP-Asserted-Identity: <sip:5551212@gw.invalid>\r\n\
             Diversion: <sip:5551000@gw.invalid>;reason=no-answer;counter=1\r\n"
        );
        assert_eq!(outbound_headers("5551212", "gw.invalid", false, None), "");
    }

    #[test]
    fn diversion_header_is_parsed() {
        assert_eq!(
            parse_diversion("<sip:+15551000@gw.invalid>;reason=user-busy;counter=2, <sip:1@x>"),
            Some(Diversion {
                number: "15551000".into(),
                reason: DiversionReason::UserBusy as i32,
                counter: 2,
            })
        );
        assert_eq!(
            parse_diversion("<tel:5551000>").map(|d| (d.reason, d.counter)),
            Some((DiversionReason::Unknown as i32, 1))
        );
        assert_eq!(parse_diversion("garbage"), None);
    }
}
