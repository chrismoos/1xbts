use std::time::{Duration, Instant};

use cdma_hlr::model::RegistrationState;
use log::{debug, info, warn};

use super::supplementary::SubscriberFeatureDetail;
use super::{MscA1Endpoint, MscRuntime, select_pageable_imsi};
use crate::base_station::BaseStationId;
use crate::call_control::CallId;
use crate::grpc::events_proto::v1 as events_proto;
use crate::management::ManagementError;
use crate::message_waiting::{FeatureNotificationDelivery, message_waiting_count, record_count};
use cdma_rpc_error::ErrorReason;

/// Time after a call ends before the mobile is back on the paging channel.
const AFTER_CALL_DELAY: Duration = Duration::from_secs(2);
/// Time after a registration before an indication is sent, so it follows the
/// registration accept.
const AFTER_REGISTRATION_DELAY: Duration = Duration::from_secs(1);

impl MscRuntime {
    /// Stores the voice message count and notifies the handset. Returns false
    /// when message waiting is disabled for the subscriber.
    pub(crate) async fn set_message_waiting(
        &mut self,
        a1: &dyn MscA1Endpoint,
        subscriber_id: uuid::Uuid,
        count: u32,
    ) -> Result<bool, ManagementError> {
        let hlr = self.config.hlr_repo.clone();
        let mut profile = hlr
            .get_service_profile(subscriber_id)
            .await
            .map_err(|error| hlr_unavailable(&error))?;
        let count = record_count(count);
        let changed = profile.message_waiting_count != count;
        profile.message_waiting_count = count;
        hlr.set_service_profile(subscriber_id, &profile)
            .await
            .map_err(|error| hlr_unavailable(&error))?;
        let config = self.config.supplementary.message_waiting.clone();
        if !config.enabled || !profile.voicemail_enabled {
            info!("MSC: message count {count} stored for {subscriber_id}, notification disabled");
            return Ok(false);
        }
        self.message_waiting.attempts.remove(&subscriber_id);
        self.deliver_message_waiting(a1, subscriber_id).await;
        if changed && config.vmn_sms {
            self.submit_vmn_sms(subscriber_id, count).await;
        }
        Ok(true)
    }

    /// A failed lookup or store is not acked, so the gateway resends the count.
    pub(crate) async fn mailbox_message_waiting(
        &mut self,
        a1: &dyn MscA1Endpoint,
        mailbox: &str,
        new_messages: u32,
    ) {
        let subscriber = match self
            .config
            .hlr_repo
            .get_subscriber_by_phone_number(mailbox)
            .await
        {
            Ok(Some(resolved)) => resolved.subscriber.subscriber_id,
            Ok(None) => {
                warn!("MSC: message waiting for mailbox {mailbox:?} matches no subscriber");
                self.acknowledge_message_waiting(mailbox, new_messages)
                    .await;
                return;
            }
            Err(error) => {
                warn!("MSC: message waiting lookup for mailbox {mailbox:?} failed: {error}");
                return;
            }
        };
        info!("MSC: voicemail reports {new_messages} new messages for {mailbox} ({subscriber})");
        match self.set_message_waiting(a1, subscriber, new_messages).await {
            Ok(_) => {
                self.acknowledge_message_waiting(mailbox, new_messages)
                    .await
            }
            Err(error) => {
                warn!("MSC: message waiting for mailbox {mailbox:?} not applied: {error:?}")
            }
        }
    }

    async fn acknowledge_message_waiting(&self, mailbox: &str, new_messages: u32) {
        let Some(gateway) = self.config.media_gateway.clone() else {
            return;
        };
        if let Err(error) = gateway
            .acknowledge_message_waiting(mailbox, new_messages)
            .await
        {
            warn!("MSC: message waiting ack for mailbox {mailbox:?} not sent: {error:?}");
        }
    }

    /// Sends the indication through the channel that fits the subscriber's
    /// state (A.S0014-D 2.6.4). A connected call gets Flash with Information
    /// and an idle mobile gets Feature Notification.
    pub(crate) async fn deliver_message_waiting(
        &mut self,
        a1: &dyn MscA1Endpoint,
        subscriber_id: uuid::Uuid,
    ) {
        let config = self.config.supplementary.message_waiting.clone();
        if !config.enabled {
            return;
        }
        let profile = match self
            .config
            .hlr_repo
            .get_service_profile(subscriber_id)
            .await
        {
            Ok(profile) => profile,
            Err(error) => {
                warn!("MSC: message waiting profile lookup failed for {subscriber_id}: {error}");
                return;
            }
        };
        let count = profile.message_waiting_count;
        let up_to_date = profile.message_waiting_notified == Some(count)
            || (profile.message_waiting_notified.is_none() && count == 0);
        if !profile.voicemail_enabled || up_to_date {
            return;
        }
        self.message_waiting.take_by_subscriber(subscriber_id);
        let Some(records) = cdma_ios::info_records::ms_information_records(&config.records(count))
        else {
            return;
        };

        if let Some(call_id) = self.media_gw.active_call_for_subscriber(subscriber_id) {
            if self
                .send_flash_to_mobile(a1, call_id, records, true)
                .await
                .is_some()
            {
                info!(
                    "MSC: message waiting count {count} sent in call_id={} for {subscriber_id}",
                    call_id.0
                );
            } else {
                debug!(
                    "MSC: message waiting for {subscriber_id} waits for call_id={} to end",
                    call_id.0
                );
            }
            return;
        }

        let tag = self.supplementary.allocate_tag();
        if !self
            .send_feature_notification(a1, subscriber_id, records, Some(tag))
            .await
        {
            return;
        }
        let attempts = *self
            .message_waiting
            .attempts
            .entry(subscriber_id)
            .or_insert(0);
        self.message_waiting.in_flight.insert(
            tag,
            FeatureNotificationDelivery {
                subscriber_id,
                count,
                attempts,
                deadline: Instant::now() + crate::message_waiting::FEATURE_NOTIFICATION_TIMEOUT,
            },
        );
        info!("MSC: sent Feature Notification count={count} tag={tag} to {subscriber_id}");
    }

    /// Sends an A1 Feature Notification to an idle, registered subscriber
    /// (A.S0014-D 2.6.4). Returns false when it was not sent.
    pub(super) async fn send_feature_notification(
        &mut self,
        a1: &dyn MscA1Endpoint,
        subscriber_id: uuid::Uuid,
        records: cdma_ios::MsInformationRecords,
        tag: Option<u32>,
    ) -> bool {
        let resolved = match self
            .config
            .hlr_repo
            .get_subscriber_by_id(subscriber_id)
            .await
        {
            Ok(Some(resolved)) => resolved,
            Ok(None) => return false,
            Err(error) => {
                warn!(
                    "MSC: Feature Notification subscriber lookup failed for {subscriber_id}: {error}"
                );
                return false;
            }
        };
        let Some(binding) = resolved.binding.as_ref().filter(|binding| {
            matches!(
                binding.state,
                RegistrationState::Registered | RegistrationState::PageResponseReceived
            )
        }) else {
            debug!("MSC: Feature Notification for {subscriber_id} waits for registration");
            return false;
        };
        let Some(imsi) = select_pageable_imsi(&resolved.identities, binding) else {
            return false;
        };
        let node = BaseStationId(binding.serving_bs_id.clone());
        if !a1.is_attached(&node) {
            debug!(
                "MSC: Feature Notification for {subscriber_id} waits for node {}",
                node.0
            );
            return false;
        }
        let message = cdma_ios::FeatureNotificationMessage {
            mobile_identity: cdma_ios::MobileIdentity::Imsi(imsi.to_string()),
            tag: tag.map(cdma_ios::Tag),
            cell_identifier_list: None,
            slot_cycle_index: binding
                .slot_cycle_index
                .and_then(|index| u8::try_from(index).ok())
                .map(cdma_ios::SlotCycleIndex),
            ms_information_records: Some(records),
            is2000_mobile_capabilities: None,
            protocol_revision: binding.mob_p_rev.and_then(|rev| u8::try_from(rev).ok()),
        };
        let payload = match message.encode() {
            Ok(payload) => payload,
            Err(error) => {
                warn!("MSC: failed to encode Feature Notification: {error}");
                return false;
            }
        };
        let encoded = cdma_ios::EncodedA1Message::from_message(&cdma_ios::Message::new(
            cdma_ios::MessageType::FeatureNotification,
            payload,
        ));
        if let Err(error) = a1.send_to_node(&node, encoded).await {
            warn!(
                "MSC: failed to send Feature Notification to {}: {error}",
                node.0
            );
            return false;
        }
        true
    }

    pub(super) async fn handle_feature_notification_ack(
        &mut self,
        a1: &dyn MscA1Endpoint,
        ack: cdma_ios::FeatureNotificationAckMessage,
    ) {
        let Some(delivery) = self.message_waiting.in_flight.remove(&ack.tag.0) else {
            debug!(
                "MSC: Feature Notification Ack for unknown tag={}",
                ack.tag.0
            );
            return;
        };
        self.message_waiting_acknowledged(a1, delivery.subscriber_id, delivery.count)
            .await;
    }

    /// A flash with a Message Waiting record was acknowledged on `call_id`.
    pub(super) async fn message_waiting_flash_acknowledged(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
        records: &cdma_ios::MsInformationRecords,
    ) {
        let (Some(count), Some(subscriber_id)) = (
            message_waiting_count(records),
            self.media_gw.subscriber_for_call(call_id),
        ) else {
            return;
        };
        self.message_waiting_acknowledged(a1, subscriber_id, count)
            .await;
    }

    async fn message_waiting_acknowledged(
        &mut self,
        a1: &dyn MscA1Endpoint,
        subscriber_id: uuid::Uuid,
        count: u8,
    ) {
        self.message_waiting.attempts.remove(&subscriber_id);
        let hlr = self.config.hlr_repo.clone();
        let mut profile = match hlr.get_service_profile(subscriber_id).await {
            Ok(profile) => profile,
            Err(error) => {
                warn!("MSC: message waiting profile lookup failed for {subscriber_id}: {error}");
                return;
            }
        };
        profile.message_waiting_notified = Some(count);
        if let Err(error) = hlr.set_service_profile(subscriber_id, &profile).await {
            warn!("MSC: failed to store the notified message count for {subscriber_id}: {error}");
            return;
        }
        info!("MSC: handset of {subscriber_id} acknowledged message count {count}");
        self.emit_subscriber_feature(
            subscriber_id,
            None,
            events_proto::SupplementaryFeature::MessageWaiting,
            events_proto::SupplementaryAction::Notified,
            SubscriberFeatureDetail {
                message_count: Some(u32::from(count)),
                ..Default::default()
            },
        );
        if profile.message_waiting_count != count {
            self.deliver_message_waiting(a1, subscriber_id).await;
        }
    }

    /// Schedules an indication check for a subscriber whose call ended.
    pub(super) fn message_waiting_after_call(&mut self, call_id: CallId) {
        if let Some(subscriber_id) = self.media_gw.subscriber_for_call(call_id) {
            self.message_waiting
                .scheduled
                .insert(subscriber_id, Instant::now() + AFTER_CALL_DELAY);
        }
    }

    /// Schedules an indication check for a subscriber that registered.
    pub(super) fn message_waiting_after_registration(&mut self, subscriber_id: uuid::Uuid) {
        self.message_waiting
            .scheduled
            .insert(subscriber_id, Instant::now() + AFTER_REGISTRATION_DELAY);
    }

    pub(super) async fn tick_message_waiting(&mut self, a1: &dyn MscA1Endpoint, now: Instant) {
        let retries = crate::message_waiting::FEATURE_NOTIFICATION_RETRIES;
        for delivery in self.message_waiting.expired(now) {
            let attempts = delivery.attempts + 1;
            if attempts > retries {
                warn!(
                    "MSC: Feature Notification to {} not acknowledged, waiting for the next registration or call",
                    delivery.subscriber_id
                );
                self.message_waiting
                    .attempts
                    .remove(&delivery.subscriber_id);
                self.emit_subscriber_feature(
                    delivery.subscriber_id,
                    None,
                    events_proto::SupplementaryFeature::MessageWaiting,
                    events_proto::SupplementaryAction::NotificationFailed,
                    SubscriberFeatureDetail {
                        message_count: Some(u32::from(delivery.count)),
                        ..Default::default()
                    },
                );
                continue;
            }
            info!(
                "MSC: T63 expired for {}, resending the indication",
                delivery.subscriber_id
            );
            self.message_waiting
                .attempts
                .insert(delivery.subscriber_id, attempts);
            self.deliver_message_waiting(a1, delivery.subscriber_id)
                .await;
        }
        let due: Vec<uuid::Uuid> = self
            .message_waiting
            .scheduled
            .iter()
            .filter_map(|(subscriber_id, at)| (*at <= now).then_some(*subscriber_id))
            .collect();
        for subscriber_id in due {
            self.message_waiting.scheduled.remove(&subscriber_id);
            self.deliver_message_waiting(a1, subscriber_id).await;
        }
    }
}

impl MscRuntime {
    async fn submit_vmn_sms(&mut self, subscriber_id: uuid::Uuid, count: u8) {
        let config = self.config.supplementary.message_waiting.clone();
        let Some(smsc) = self.smsc.as_mut() else {
            warn!("MSC: VMN SMS requested but the SMSC is not configured");
            return;
        };
        let imsi = match self
            .config
            .hlr_repo
            .get_subscriber_by_id(subscriber_id)
            .await
        {
            Ok(Some(resolved)) => resolved
                .binding
                .as_ref()
                .and_then(|binding| select_pageable_imsi(&resolved.identities, binding))
                .map(str::to_string),
            _ => None,
        };
        let Some(imsi) = imsi else {
            debug!("MSC: VMN SMS for {subscriber_id} skipped, no pageable IMSI");
            return;
        };
        let request = crate::sms::SmsSendRequest {
            options: Some(Box::new(cdma_smsc::proto::BearerOptions {
                number_of_messages: Some(u32::from(count)),
                ..Default::default()
            })),
            message_idempotency_key: None,
            originating_number: config.vmn_originating_number,
            text: config.display_text,
            destination: crate::sms::SmsDestinationKey::Imsi(imsi),
            timeout_ms: VMN_SMS_TIMEOUT_MS,
            teleservice_id: Some(cdma_common::sms::TELESERVICE_VMN),
            raw_user_data: None,
            serving_node: None,
        };
        if let Err(error) = smsc.send_sms(request).await {
            warn!("MSC: VMN SMS for {subscriber_id} not queued: {error:?}");
        }
    }
}

const VMN_SMS_TIMEOUT_MS: u64 = 30_000;

fn hlr_unavailable(error: &str) -> ManagementError {
    ManagementError::unavailable(ErrorReason::HlrUnavailable, "The HLR is unavailable")
        .with("error", error.to_string())
}
