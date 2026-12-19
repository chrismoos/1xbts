use std::collections::HashMap;
use std::time::{Duration, Instant};

use cdma_common::lac::InfoRecordList;
use cdma_common::lac::paging_messages::{InformationRecord, MessageWaitingRecord};
use serde::{Deserialize, Serialize};

/// T63 of A.S0014-D Table 5.2-1.
pub(crate) const FEATURE_NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(10);
/// Feature Notification resends after T63 expires.
pub(crate) const FEATURE_NOTIFICATION_RETRIES: u32 = 2;

/// Message waiting indication (S.R0006-513, A.S0014-D 2.6.4).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MessageWaitingConfig {
    pub enabled: bool,
    /// Also sends a VMN teleservice SMS for each count change.
    pub vmn_sms: bool,
    /// Originating number of the VMN SMS, usually the voicemail number.
    pub vmn_originating_number: String,
    /// Text sent in a Display record with the count. Empty sends none.
    pub display_text: String,
}

impl Default for MessageWaitingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            vmn_sms: false,
            vmn_originating_number: String::new(),
            display_text: String::new(),
        }
    }
}

impl MessageWaitingConfig {
    /// The records of an indication for `count` messages.
    pub(crate) fn records(&self, count: u8) -> InfoRecordList {
        let mut records = vec![InformationRecord::message_waiting(MessageWaitingRecord {
            msg_count: count,
        })];
        if !self.display_text.trim().is_empty()
            && let Ok(display) = InformationRecord::display(&self.display_text)
        {
            records.push(display);
        }
        InfoRecordList(records)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FeatureNotificationDelivery {
    pub subscriber_id: uuid::Uuid,
    pub count: u8,
    pub attempts: u32,
    pub deadline: Instant,
}

/// Feature Notifications waiting for their Ack, by Tag.
#[derive(Debug, Default)]
pub(crate) struct MessageWaitingService {
    pub in_flight: HashMap<u32, FeatureNotificationDelivery>,
    /// Attempts used by the latest delivery per subscriber, so a resend after
    /// T63 counts against the same budget.
    pub attempts: HashMap<uuid::Uuid, u32>,
    /// Subscribers to check once the time passes, after a call or a registration.
    pub scheduled: HashMap<uuid::Uuid, Instant>,
}

impl MessageWaitingService {
    pub(crate) fn take_by_subscriber(&mut self, subscriber_id: uuid::Uuid) {
        self.in_flight
            .retain(|_, delivery| delivery.subscriber_id != subscriber_id);
    }

    pub(crate) fn expired(&mut self, now: Instant) -> Vec<FeatureNotificationDelivery> {
        let tags: Vec<u32> = self
            .in_flight
            .iter()
            .filter_map(|(tag, delivery)| (delivery.deadline <= now).then_some(*tag))
            .collect();
        tags.into_iter()
            .filter_map(|tag| self.in_flight.remove(&tag))
            .collect()
    }
}

/// The count a Message Waiting record holds, capped at the record maximum
/// (C.S0005-E 3.7.5.6).
pub(crate) fn record_count(count: u32) -> u8 {
    u8::try_from(count).unwrap_or(u8::MAX)
}

/// The Message Waiting count of a record list, if it has one.
pub(crate) fn message_waiting_count(records: &cdma_ios::MsInformationRecords) -> Option<u8> {
    cdma_ios::info_records::info_record_list(records)
        .0
        .iter()
        .find_map(|record| record.message_waiting_info().ok().flatten())
        .map(|record| record.msg_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_hold_the_count_and_optional_text() {
        let config = MessageWaitingConfig::default();
        let records = config.records(3);
        assert_eq!(records.0.len(), 1);
        let a1 = cdma_ios::info_records::ms_information_records(&records).unwrap();
        assert_eq!(message_waiting_count(&a1), Some(3));
        let config = MessageWaitingConfig {
            display_text: "Voicemail".into(),
            ..MessageWaitingConfig::default()
        };
        assert_eq!(config.records(1).0.len(), 2);
        assert_eq!(record_count(400), u8::MAX);
    }
}
