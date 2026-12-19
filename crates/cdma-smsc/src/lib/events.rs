use cdma_events::proto::{
    EventSource, NetworkEvent, SmsDirection, SmsEventKind, SmscNetworkEvent, Subscriber,
    network_event::Body,
};

use crate::{
    model::{SmsState, SmsSubmission},
    repository::PostgresSmscRepository,
};

pub(crate) fn terminal_kind(message: &SmsSubmission) -> Option<SmsEventKind> {
    match message.state {
        SmsState::Delivered if message.metadata.ack_of_sms_id.is_some() => {
            Some(SmsEventKind::DeliveryAckSent)
        }
        SmsState::Delivered => Some(SmsEventKind::Delivered),
        SmsState::Forwarded => Some(SmsEventKind::Forwarded),
        SmsState::Failed => Some(SmsEventKind::Failed),
        SmsState::Expired => Some(SmsEventKind::Expired),
        _ => None,
    }
}

impl PostgresSmscRepository {
    pub fn with_events(mut self, publisher: cdma_events::EventPublisher) -> Self {
        self.events = Some(publisher);
        self
    }

    pub(super) fn publish_sms_event(&self, message: &SmsSubmission, kind: SmsEventKind) {
        let Some(publisher) = &self.events else {
            return;
        };
        publisher.publish(sms_event(message, kind));
    }
}

fn sms_event(message: &SmsSubmission, kind: SmsEventKind) -> NetworkEvent {
    let now = chrono::Utc::now();
    let direction = if message.from_interconnect {
        SmsDirection::InterconnectIn
    } else if message.metadata.options.origin_message_id.is_some()
        && message.metadata.ack_of_sms_id.is_none()
        && message.metadata.mt_message_type == 1
    {
        SmsDirection::MobileOriginated
    } else {
        SmsDirection::MobileTerminated
    };
    let subscriber_id = if direction == SmsDirection::MobileOriginated {
        message.originating_subscriber_id
    } else {
        message.destination_subscriber_id
    };
    NetworkEvent {
        timestamp: Some(prost_types::Timestamp {
            seconds: now.timestamp(),
            nanos: now.timestamp_subsec_nanos() as i32,
        }),
        source: EventSource::Smsc as i32,
        subscriber: subscriber_id.map(|id| Subscriber {
            subscriber_id: id.to_string(),
            ..Default::default()
        }),
        body: Some(Body::Smsc(SmscNetworkEvent {
            kind: kind as i32,
            sms_id: message.sms_id.to_string(),
            direction: direction as i32,
            originating_number: message.originating_number.clone(),
            destination_number: message
                .destination_number
                .clone()
                .or_else(|| message.destination_imsi.clone())
                .unwrap_or_default(),
            teleservice: i32::from(
                message
                    .teleservice_id
                    .unwrap_or(cdma_common::sms::TELESERVICE_WMT),
            ),
            encoding: message
                .metadata
                .mt_encoding
                .or(message.metadata.mo_encoding)
                .map(i32::from),
            segment: message.metadata.mt_segments_done,
            segments_total: message.metadata.mt_segments_total.unwrap_or_default(),
            degraded: message.metadata.degraded,
            detail: message.failure_reason.clone().unwrap_or_default(),
            category_results: message
                .metadata
                .category_results
                .iter()
                .map(|entry| cdma_events::proto::SmsCategoryProgrammingResult {
                    category: u32::from(entry.category),
                    result: i32::from(entry.result),
                })
                .collect(),
        })),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn events_preserve_wire_encoding_teleservice_and_progress() {
        let message = SmsSubmission {
            sms_id: uuid::Uuid::new_v4(),
            originating_number: "1000".into(),
            destination_number: Some("1001".into()),
            metadata: crate::model::SmsMetadata {
                mt_encoding: Some(4),
                mt_segments_done: 2,
                mt_segments_total: Some(3),
                ..Default::default()
            },
            message_idempotency_key: None,
            destination_esn: None,
            destination_imsi: None,
            originating_subscriber_id: None,
            destination_subscriber_id: None,
            text: "你好".into(),
            state: SmsState::Accepted,
            failure_reason: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            teleservice_id: Some(4101),
            raw_user_data: None,
            from_interconnect: false,
        };
        let Some(Body::Smsc(event)) = sms_event(&message, SmsEventKind::SegmentDelivered).body
        else {
            panic!("SMS event")
        };
        assert_eq!(
            (
                event.encoding,
                event.teleservice,
                event.segment,
                event.segments_total
            ),
            (Some(4), 4101, 2, 3)
        );
    }
}
