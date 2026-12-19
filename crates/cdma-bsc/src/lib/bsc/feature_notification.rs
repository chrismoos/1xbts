use std::time::{Duration, Instant};

use cdma_common::lac::message_types::MessageId;
use cdma_common::lac::paging_messages::{
    FeatureNotificationMessage, MsAddress, PagingChannelMessage,
};
use log::{info, warn};

use super::core::Bsc;
use super::flash::FlashCompletion;
use super::mobiles::MsState;
use crate::addressing::format_ms_address;

/// How long a Feature Notification waits for the mobile's Layer 2 ack.
const PENDING_LIFETIME: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub(crate) struct PendingFeatureNotification {
    pub imsi: String,
    pub tag: cdma_ios::Tag,
    pub addr: MsAddress,
    pub sent_at: Instant,
}

impl Bsc {
    /// Delivers an A1 Feature Notification as a directed Feature Notification
    /// Message on the paging channel (A.S0014-D 3.2.3, C.S0005-E 3.7.2.3.2.12).
    pub(crate) fn handle_a1_feature_notification(
        &mut self,
        msg: cdma_ios::FeatureNotificationMessage,
    ) {
        let cdma_ios::MobileIdentity::Imsi(imsi) = &msg.mobile_identity else {
            warn!(
                "BSC: Feature Notification with non-IMSI identity {:?} dropped",
                msg.mobile_identity
            );
            return;
        };
        let Some(records) = msg.ms_information_records.as_ref() else {
            warn!("BSC: Feature Notification for IMSI {imsi} has no records, dropped");
            return;
        };
        let (addr, traffic) = match self.mobiles.get_by_imsi(imsi) {
            Some(ms) => (
                Some(ms.fwd_address.clone()),
                (ms.state == MsState::TrafficActive)
                    .then(|| Some((ms.serving_cell?, ms.current_traffic_walsh()?)))
                    .flatten(),
            ),
            None => (super::a1::synthesize_fwd_address_from_imsi(imsi), None),
        };
        // C.S0005-E 3.7.3.3.2.14: on a traffic channel the same records go in
        // a Flash With Information Message.
        if let Some((cell, walsh_code)) = traffic {
            let records = cdma_ios::info_records::info_record_list(records);
            if self.send_forward_flash(
                cell,
                walsh_code,
                records,
                FlashCompletion::FeatureNotification {
                    imsi: imsi.clone(),
                    tag: msg.tag,
                },
            ) {
                info!(
                    "BSC: sent Feature Notification to IMSI {imsi} as FWIM on walsh={walsh_code} tag={:?}",
                    msg.tag.map(|tag| tag.0)
                );
            }
            return;
        }
        let Some(addr) = addr else {
            warn!("BSC: Feature Notification IMSI {imsi} has no paging address, dropped");
            return;
        };
        let fnm = FeatureNotificationMessage {
            release: false,
            records: cdma_ios::info_records::info_record_list(records).0,
        };
        let sdu = match fnm.try_to_sdu() {
            Ok(sdu) => sdu,
            Err(error) => {
                warn!("BSC: Feature Notification for IMSI {imsi} not sent: {error}");
                return;
            }
        };
        let cell = self.serving_cell(&addr);
        let correlation_id = match self.access_tx.send_directed_fpch(
            cell,
            &addr,
            MessageId::FeatureNotification,
            PagingChannelMessage::FeatureNotification(fnm),
            sdu,
            msg.tag.is_some(),
        ) {
            Ok(id) => id,
            Err(error) => {
                warn!("BSC: failed to send Feature Notification to IMSI {imsi}: {error}");
                return;
            }
        };
        info!(
            "BSC: sent Feature Notification to {} tag={:?} correlation_id={correlation_id}",
            format_ms_address(&addr),
            msg.tag.map(|tag| tag.0)
        );
        if let Some(tag) = msg.tag {
            self.pending_feature_notifications.insert(
                correlation_id,
                PendingFeatureNotification {
                    imsi: imsi.clone(),
                    tag,
                    addr,
                    sent_at: Instant::now(),
                },
            );
        }
    }

    /// Completes a pending Feature Notification from the BTS ack. Returns
    /// false when the correlation id is not a Feature Notification.
    pub(crate) fn complete_feature_notification(
        &mut self,
        correlation_id: u32,
        l2_termination: Option<bool>,
        cause: Option<u8>,
    ) -> bool {
        // Wait for the second BTS ack, the first one just confirms the message is queued.
        if l2_termination.is_none() && cause.is_none() {
            return self
                .pending_feature_notifications
                .contains_key(&correlation_id);
        }
        let Some(pending) = self.pending_feature_notifications.remove(&correlation_id) else {
            return false;
        };
        if l2_termination != Some(true) {
            warn!(
                "BSC: Feature Notification to {} was not acknowledged cause={cause:?}",
                format_ms_address(&pending.addr)
            );
            return true;
        }
        self.send_feature_notification_ack(pending.imsi, pending.tag);
        true
    }

    pub(crate) fn send_feature_notification_ack(&self, imsi: String, tag: cdma_ios::Tag) {
        info!(
            "BSC: sending Feature Notification Ack to MSC tag={} imsi={imsi}",
            tag.0
        );
        let client = self.a1.msc_client.clone();
        let ack = cdma_ios::FeatureNotificationAckMessage {
            mobile_identity: cdma_ios::MobileIdentity::Imsi(imsi),
            tag,
        };
        tokio::spawn(async move {
            match ack.encode() {
                Ok(payload) => {
                    let msg = cdma_ios::EncodedA1Message::from_message(&cdma_ios::Message::new(
                        cdma_ios::MessageType::FeatureNotificationAck,
                        payload,
                    ));
                    if let Err(error) = client.send_a1(msg).await {
                        warn!("BSC: failed to send Feature Notification Ack to MSC: {error}");
                    }
                }
                Err(error) => warn!("BSC: failed to encode Feature Notification Ack: {error}"),
            }
        });
    }

    pub(crate) fn expire_feature_notifications(&mut self, now: Instant) {
        self.pending_feature_notifications
            .retain(|_, pending| now.duration_since(pending.sent_at) < PENDING_LIFETIME);
    }
}
