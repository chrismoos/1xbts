use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;

use parking_lot::Mutex;

use super::{SipBackendEvent, SipBackendEventSender};

const SIP_STATUS_OK: u16 = 200;
const SIP_STATUS_BAD_REQUEST: u16 = 400;
const SIP_STATUS_FORBIDDEN: u16 = 403;

/// RFC 3842 message-summary body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MessageSummary {
    pub messages_waiting: bool,
    pub account_user: Option<String>,
    pub new_messages: u32,
    pub old_messages: u32,
}

/// RFC 3842 section 5.2. `None` without the mandatory `Messages-Waiting` line.
pub(crate) fn parse_message_summary(body: &str) -> Option<MessageSummary> {
    let mut summary = MessageSummary::default();
    let mut has_status = false;
    for line in body.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "messages-waiting" => {
                summary.messages_waiting = value.eq_ignore_ascii_case("yes");
                has_status = true;
            }
            "message-account" => summary.account_user = uri_user(value),
            "voice-message" => {
                if let Some((new, old)) = voice_message_counts(value) {
                    summary.new_messages = new;
                    summary.old_messages = old;
                }
            }
            _ => {}
        }
    }
    has_status.then_some(summary)
}

/// `new/old`, optionally followed by `(urgent_new/urgent_old)`.
fn voice_message_counts(value: &str) -> Option<(u32, u32)> {
    let counts = value.split_whitespace().next()?;
    let (new, old) = counts.split_once('/')?;
    Some((new.trim().parse().ok()?, old.trim().parse().ok()?))
}

fn uri_user(value: &str) -> Option<String> {
    let value = value.trim().trim_start_matches('<').trim_end_matches('>');
    let rest = value
        .strip_prefix("sip:")
        .or_else(|| value.strip_prefix("sips:"))
        .or_else(|| value.strip_prefix("tel:"))
        .unwrap_or(value);
    let user = rest.split(['@', ';', '>']).next()?.trim();
    (!user.is_empty()).then(|| user.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MailboxCount {
    pub new_messages: u32,
    pub old_messages: u32,
    pub acknowledged: bool,
}

/// A NOTIFY is sent only on change, so the latest counts are replayed to a
/// reconnecting MSC and resent until acked.
pub(crate) type MailboxCounts = Arc<Mutex<BTreeMap<String, MailboxCount>>>;

fn events_where(
    counts: &MailboxCounts,
    include: impl Fn(&MailboxCount) -> bool,
) -> Vec<SipBackendEvent> {
    counts
        .lock()
        .iter()
        .filter(|(_, count)| include(count))
        .map(|(mailbox, count)| SipBackendEvent::MessageWaiting {
            mailbox: mailbox.clone(),
            new_messages: count.new_messages,
            old_messages: count.old_messages,
        })
        .collect()
}

pub(crate) fn mailbox_events(counts: &MailboxCounts) -> Vec<SipBackendEvent> {
    events_where(counts, |_| true)
}

pub(crate) fn unacknowledged_events(counts: &MailboxCounts) -> Vec<SipBackendEvent> {
    events_where(counts, |count| !count.acknowledged)
}

/// A stale ack is ignored, so the newer count is still resent.
pub(crate) fn acknowledge(counts: &MailboxCounts, mailbox: &str, new_messages: u32) {
    if let Some(count) = counts.lock().get_mut(mailbox)
        && count.new_messages == new_messages
    {
        count.acknowledged = true;
    }
}

pub(crate) struct MessageSummaryDispatcher {
    pub events: Arc<Mutex<Option<SipBackendEventSender>>>,
    pub counts: MailboxCounts,
    pub allowed_sources: Vec<IpAddr>,
}

impl MessageSummaryDispatcher {
    fn source_allowed(&self, source: Option<&str>) -> bool {
        if self.allowed_sources.is_empty() {
            return true;
        }
        source
            .and_then(|source| source.parse::<IpAddr>().ok())
            .is_some_and(|source| self.allowed_sources.contains(&source))
    }
}

impl libre::MessageSummaryHandler for MessageSummaryDispatcher {
    fn on_message_summary(&self, msg: &libre::InboundSipMessage) -> u16 {
        let source = msg.source_ip();
        if !self.source_allowed(source.as_deref()) {
            log::warn!(
                "rejecting message-summary NOTIFY from {} (not in sip.message_waiting.allowed_sources)",
                source.as_deref().unwrap_or("unknown")
            );
            return SIP_STATUS_FORBIDDEN;
        }
        let body = String::from_utf8_lossy(&msg.body()).into_owned();
        let Some(summary) = parse_message_summary(&body) else {
            log::warn!("rejecting message-summary NOTIFY without Messages-Waiting");
            return SIP_STATUS_BAD_REQUEST;
        };
        let Some(mailbox) = summary
            .account_user
            .clone()
            .or_else(|| msg.to_user())
            .or_else(|| msg.request_uri_user())
        else {
            log::warn!("rejecting message-summary NOTIFY without a mailbox");
            return SIP_STATUS_BAD_REQUEST;
        };
        // A body that says no messages are waiting is authoritative even when
        // it lists old messages.
        let new_messages = if summary.messages_waiting {
            summary.new_messages
        } else {
            0
        };
        log::info!(
            "message-summary NOTIFY mailbox={mailbox} waiting={} new={new_messages} old={} from={}",
            summary.messages_waiting,
            summary.old_messages,
            source.as_deref().unwrap_or("unknown")
        );
        self.counts.lock().insert(
            mailbox.clone(),
            MailboxCount {
                new_messages,
                old_messages: summary.old_messages,
                acknowledged: false,
            },
        );
        let Some(events) = self.events.lock().clone() else {
            log::info!("message-summary for {mailbox} held until an MSC connects");
            return SIP_STATUS_OK;
        };
        let _ = events.send(SipBackendEvent::MessageWaiting {
            mailbox,
            new_messages,
            old_messages: summary.old_messages,
        });
        SIP_STATUS_OK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3842_body() {
        let body = "Messages-Waiting: yes\r\nMessage-Account: sip:1004@vm.example.com\r\nVoice-Message: 2/8 (0/2)\r\n";
        assert_eq!(
            parse_message_summary(body),
            Some(MessageSummary {
                messages_waiting: true,
                account_user: Some("1004".into()),
                new_messages: 2,
                old_messages: 8,
            })
        );
    }

    #[test]
    fn parses_body_without_account_or_counts() {
        assert_eq!(
            parse_message_summary("Messages-Waiting: no\r\n"),
            Some(MessageSummary::default())
        );
    }

    #[test]
    fn rejects_body_without_status() {
        assert_eq!(parse_message_summary("Voice-Message: 1/0\r\n"), None);
    }

    #[test]
    fn mailbox_comes_from_the_account_uri_user() {
        assert_eq!(
            uri_user("<sip:1566@10.0.0.1;transport=udp>"),
            Some("1566".into())
        );
        assert_eq!(uri_user("sips:*97@pbx"), Some("*97".into()));
        assert_eq!(uri_user("sip:@pbx"), None);
    }

    #[test]
    fn allowed_sources_restrict_the_sender() {
        let dispatcher = MessageSummaryDispatcher {
            events: Arc::new(Mutex::new(None)),
            counts: MailboxCounts::default(),
            allowed_sources: vec!["127.0.0.1".parse().unwrap()],
        };
        assert!(dispatcher.source_allowed(Some("127.0.0.1")));
        assert!(!dispatcher.source_allowed(Some("10.0.0.2")));
        assert!(!dispatcher.source_allowed(None));
    }

    #[test]
    fn an_ack_for_an_older_count_keeps_the_newer_count_pending() {
        let counts = MailboxCounts::default();
        counts.lock().insert(
            "1004".into(),
            MailboxCount {
                new_messages: 2,
                old_messages: 0,
                acknowledged: false,
            },
        );
        acknowledge(&counts, "1004", 1);
        assert_eq!(unacknowledged_events(&counts).len(), 1);
        acknowledge(&counts, "1004", 2);
        assert!(unacknowledged_events(&counts).is_empty());
        assert_eq!(mailbox_events(&counts).len(), 1);
    }
}
