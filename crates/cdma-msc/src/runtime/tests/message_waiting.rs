use super::*;
use std::time::Instant;

const A1_WAIT: Duration = Duration::from_secs(1);

async fn receive(client: &cdma_bsc_a1_edge_compat::InProcessMscClient) -> EncodedA1Message {
    timeout(A1_WAIT, client.poll_a1())
        .await
        .expect("MSC A1 message")
        .expect("A1 transport remains open")
}

fn hlr_with_voicemail() -> Arc<M2mHlrRepo> {
    let hlr = M2mHlrRepo::new();
    hlr.profile.lock().unwrap().voicemail_enabled = true;
    Arc::new(hlr)
}

fn feature_notification(message: &EncodedA1Message) -> cdma_ios::FeatureNotificationMessage {
    let decoded = message.decode().unwrap();
    assert_eq!(
        decoded.message_type,
        cdma_ios::MessageType::FeatureNotification
    );
    cdma_ios::FeatureNotificationMessage::decode(&decoded.payload).unwrap()
}

fn ack(tag: Tag) -> EncodedA1Message {
    let payload = cdma_ios::FeatureNotificationAckMessage {
        mobile_identity: MobileIdentity::Imsi("111111111111111".into()),
        tag,
    }
    .encode()
    .unwrap();
    EncodedA1Message::from_message(&cdma_ios::Message::new(
        cdma_ios::MessageType::FeatureNotificationAck,
        payload,
    ))
}

#[tokio::test]
async fn idle_mobile_gets_a_feature_notification_and_the_ack_is_stored() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = hlr_with_voicemail();
    let mut runtime = m2m_runtime(hlr.clone());
    let subscriber_id = hlr.subscriber_id;

    assert!(
        runtime
            .set_message_waiting(&endpoint, subscriber_id, 3)
            .await
            .unwrap()
    );
    let notification = feature_notification(&receive(&client).await);
    assert_eq!(
        notification.mobile_identity,
        MobileIdentity::Imsi("111111111111111".into())
    );
    assert_eq!(
        notification
            .ms_information_records
            .as_ref()
            .and_then(crate::message_waiting::message_waiting_count),
        Some(3)
    );
    assert_eq!(notification.slot_cycle_index, Some(SlotCycleIndex(2)));
    assert_eq!(hlr.profile.lock().unwrap().message_waiting_count, 3);
    assert_eq!(hlr.profile.lock().unwrap().message_waiting_notified, None);

    runtime
        .handle_bsc_a1_message(&endpoint, &test_node(), ack(notification.tag.unwrap()))
        .await;
    assert_eq!(
        hlr.profile.lock().unwrap().message_waiting_notified,
        Some(3)
    );
    assert!(runtime.message_waiting.in_flight.is_empty());
}

#[tokio::test]
async fn unacknowledged_feature_notification_is_resent_after_t63() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = hlr_with_voicemail();
    let mut runtime = m2m_runtime(hlr.clone());
    runtime
        .set_message_waiting(&endpoint, hlr.subscriber_id, 1)
        .await
        .unwrap();
    let first = feature_notification(&receive(&client).await);
    let later = Instant::now() + Duration::from_secs(60);
    runtime.tick_message_waiting(&endpoint, later).await;
    let resent = feature_notification(&receive(&client).await);
    assert_ne!(first.tag, resent.tag);
    for _ in 0..4 {
        runtime
            .tick_message_waiting(&endpoint, Instant::now() + Duration::from_secs(600))
            .await;
    }
    assert!(runtime.message_waiting.in_flight.is_empty());
}

#[tokio::test]
async fn disabled_voicemail_stores_the_count_without_a_notification() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = Arc::new(M2mHlrRepo::new());
    hlr.profile.lock().unwrap().voicemail_enabled = false;
    let mut runtime = m2m_runtime(hlr.clone());
    assert!(
        !runtime
            .set_message_waiting(&endpoint, hlr.subscriber_id, 2)
            .await
            .unwrap()
    );
    assert_eq!(hlr.profile.lock().unwrap().message_waiting_count, 2);
    assert!(matches!(
        client.inbound_rx.lock().await.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn voicemail_mailbox_count_notifies_the_subscriber() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = hlr_with_voicemail();
    let mut runtime = m2m_runtime(hlr.clone());

    runtime
        .mailbox_message_waiting(&endpoint, hlr.phone_number, 4)
        .await;
    let notification = feature_notification(&receive(&client).await);
    assert_eq!(
        notification
            .ms_information_records
            .as_ref()
            .and_then(crate::message_waiting::message_waiting_count),
        Some(4)
    );
    assert_eq!(hlr.profile.lock().unwrap().message_waiting_count, 4);
}

#[tokio::test]
async fn unknown_mailbox_changes_nothing() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = hlr_with_voicemail();
    let mut runtime = m2m_runtime(hlr.clone());

    runtime.mailbox_message_waiting(&endpoint, "9999", 4).await;
    assert_eq!(hlr.profile.lock().unwrap().message_waiting_count, 0);
    assert!(matches!(
        client.inbound_rx.lock().await.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[derive(Default)]
struct AckGateway {
    acks: std::sync::Mutex<Vec<(String, u32)>>,
}

#[async_trait::async_trait]
impl crate::media_gateway::MediaGatewayClient for AckGateway {
    async fn create_call(
        &self,
        _: crate::media_gateway::CreateCallRequest,
    ) -> Result<crate::media_gateway::CallHandle, crate::media_gateway::MgwError> {
        Err(crate::media_gateway::MgwError::Unavailable)
    }
    async fn answer_call(
        &self,
        _: crate::media_gateway::CallHandle,
    ) -> Result<(), crate::media_gateway::MgwError> {
        Ok(())
    }
    async fn release_call(
        &self,
        _: crate::media_gateway::CallHandle,
        _: crate::media_gateway::ReleaseCause,
    ) -> Result<(), crate::media_gateway::MgwError> {
        Ok(())
    }
    async fn forward_payload(
        &self,
        _: crate::media_gateway::CallHandle,
        _: crate::media_gateway::VocoderFrame,
    ) -> Result<(), crate::media_gateway::MgwError> {
        Ok(())
    }
    async fn recv_event(&self) -> Option<crate::media_gateway::MediaGatewayEvent> {
        None
    }
    async fn acknowledge_message_waiting(
        &self,
        mailbox: &str,
        new_messages: u32,
    ) -> Result<(), crate::media_gateway::MgwError> {
        self.acks
            .lock()
            .unwrap()
            .push((mailbox.to_string(), new_messages));
        Ok(())
    }
}

#[tokio::test]
async fn stored_mailbox_count_is_acknowledged_to_the_gateway() {
    let (_client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = hlr_with_voicemail();
    let mut runtime = m2m_runtime(hlr.clone());
    let gateway = Arc::new(AckGateway::default());
    runtime.config.media_gateway = Some(gateway.clone());

    runtime
        .mailbox_message_waiting(&endpoint, hlr.phone_number, 3)
        .await;
    runtime
        .mailbox_message_waiting(&endpoint, "5550000000", 1)
        .await;
    assert_eq!(
        *gateway.acks.lock().unwrap(),
        vec![
            (hlr.phone_number.to_string(), 3),
            ("5550000000".to_string(), 1)
        ]
    );
}
