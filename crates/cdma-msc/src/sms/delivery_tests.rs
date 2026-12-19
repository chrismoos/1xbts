use super::tests::BinarySmsEndpoint;
use super::*;

fn coordinator() -> MscSmsCoordinator {
    MscSmsCoordinator::new(
        Arc::new(
            cdma_smsc::repository::GrpcSmscRepository::connect_lazy("http://127.0.0.1:1").unwrap(),
        ),
        Arc::new(
            cdma_hlr::repository::GrpcHlrRepository::connect_lazy("http://127.0.0.1:1").unwrap(),
        ),
        crate::admission::AccessMode::Open,
    )
}
fn command(parts: usize) -> cdma_smsc::proto::DeliveryCommand {
    cdma_smsc::proto::DeliveryCommand {
        sms_id: Uuid::new_v4().to_string(),
        attempt_id: Uuid::new_v4().to_string(),
        target: Some(cdma_smsc::proto::DeliveryTarget {
            identity: Some(cdma_smsc::proto::delivery_target::Identity::Imsi(
                "001010000000001".into(),
            )),
            serving_node: Some("test-node".into()),
        }),
        originating_number: "1234".into(),
        segments: (0..parts)
            .map(|index| cdma_smsc::proto::MtSegment {
                teleservice_id: u32::from(cdma_common::sms::TELESERVICE_WMT),
                bearer_data: cdma_common::sms::BearerData {
                    message_type: Some(cdma_common::sms::MessageType::Deliver),
                    message_id: index as u16,
                    user_data: Some(cdma_common::sms::text::encode_default_text("你好😀").unwrap()),
                    ..Default::default()
                }
                .encode()
                .unwrap(),
            })
            .collect(),
        ..Default::default()
    }
}
fn page(endpoint: &BinarySmsEndpoint, index: usize) -> AddsPageMessage {
    let sent = endpoint.sent.lock().unwrap();
    let decoded = sent[index].decode().unwrap();
    AddsPageMessage::decode(&decoded.payload).unwrap()
}
#[tokio::test]
async fn segments_are_sequential_and_failures_report_only_acknowledged_parts() {
    for failure in [false, true] {
        let mut coordinator = coordinator();
        let endpoint = BinarySmsEndpoint {
            supports_adds_page: true,
            sent: Default::default(),
        };
        let (outcomes, mut results) = tokio::sync::mpsc::channel(4);
        coordinator.set_outcome_reporter(outcomes);
        coordinator.deliver_from_smsc(command(3), &endpoint).await;
        assert_eq!(endpoint.sent.lock().unwrap().len(), 1);
        coordinator
            .handle_adds_page_ack(
                &AddsPageAckMessage {
                    mobile_identity: MobileIdentity::Imsi("001010000000001".into()),
                    mobile_identity_esn: None,
                    tag: page(&endpoint, 0).tag,
                    cause: None,
                },
                &endpoint,
            )
            .await;
        assert_eq!(endpoint.sent.lock().unwrap().len(), 2);
        let progress = results.try_recv().unwrap();
        assert_eq!(
            (progress.result, progress.segments_delivered),
            (OutcomeResult::SegmentDelivered as i32, 1)
        );
        coordinator
            .handle_adds_page_ack(
                &AddsPageAckMessage {
                    mobile_identity: MobileIdentity::Imsi("001010000000001".into()),
                    mobile_identity_esn: None,
                    tag: page(&endpoint, 1).tag,
                    cause: failure.then_some(cdma_ios::Cause(1)),
                },
                &endpoint,
            )
            .await;
        if failure {
            let outcome = results.try_recv().unwrap();
            assert_eq!(outcome.result, OutcomeResult::NotReachable as i32);
            assert_eq!(outcome.segments_delivered, 1);
            assert_eq!(endpoint.sent.lock().unwrap().len(), 2);
        } else {
            assert_eq!(endpoint.sent.lock().unwrap().len(), 3);
            let progress = results.try_recv().unwrap();
            assert_eq!(
                (progress.result, progress.segments_delivered),
                (OutcomeResult::SegmentDelivered as i32, 2)
            );
            coordinator
                .handle_adds_page_ack(
                    &AddsPageAckMessage {
                        mobile_identity: MobileIdentity::Imsi("001010000000001".into()),
                        mobile_identity_esn: None,
                        tag: page(&endpoint, 2).tag,
                        cause: None,
                    },
                    &endpoint,
                )
                .await;
            let outcome = results.try_recv().unwrap();
            assert_eq!(outcome.result, OutcomeResult::Delivered as i32);
            assert_eq!(outcome.segments_delivered, 3);
        }
    }
}
#[tokio::test]
async fn optional_transport_ack_waits_for_the_matching_handset_response() {
    let mut coordinator = coordinator();
    let endpoint = BinarySmsEndpoint {
        supports_adds_page: true,
        sent: Default::default(),
    };
    let (outcomes, mut results) = tokio::sync::mpsc::channel(4);
    coordinator.set_outcome_reporter(outcomes);
    let mut command = command(1);
    command.request_transport_ack = true;
    command.transport_ack_timeout_secs = 20;
    coordinator.deliver_from_smsc(command, &endpoint).await;
    let page = page(&endpoint, 0);
    let decoded = cdma_common::sms::decode_mt_sms(&page.adds_user_part.data).unwrap();
    let seq = decoded.reply_seq.unwrap();
    coordinator
        .handle_adds_page_ack(
            &AddsPageAckMessage {
                mobile_identity: MobileIdentity::Imsi("001010000000001".into()),
                mobile_identity_esn: None,
                tag: page.tag,
                cause: None,
            },
            &endpoint,
        )
        .await;
    assert!(results.try_recv().is_err());
    let ack = AddsUserPart {
        burst_type: cdma_common::consts::BURST_TYPE_SMS,
        data: cdma_common::sms::TransportMessage::Acknowledge {
            destination: None,
            reply_seq: seq,
            error_class: 0,
            cause_code: None,
        }
        .encode()
        .unwrap(),
    };
    let identity = MobileIdentity::Imsi("001010000000001".into());
    assert!(
        coordinator
            .handle_transport_ack(
                &identity,
                &BaseStationId("other-node".into()),
                &ack,
                &endpoint
            )
            .await
    );
    assert!(results.try_recv().is_err());
    assert!(
        coordinator
            .handle_transport_ack(
                &identity,
                &BaseStationId("test-node".into()),
                &ack,
                &endpoint
            )
            .await
    );
    let outcome = results.try_recv().unwrap();
    assert_eq!(outcome.segments_delivered, 1);
    assert_eq!(outcome.result, OutcomeResult::Delivered as i32);
}
#[tokio::test]
async fn multipart_traffic_retains_call_correlation_until_the_last_ack() {
    let mut coordinator = coordinator();
    let endpoint = BinarySmsEndpoint {
        supports_adds_page: true,
        sent: Default::default(),
    };
    let (outcomes, mut results) = tokio::sync::mpsc::channel(4);
    coordinator.set_outcome_reporter(outcomes);
    let mut command = command(3);
    command.traffic_channel_min_segments = 3;
    coordinator.deliver_from_smsc(command, &endpoint).await;
    assert!(endpoint.sent.lock().unwrap().is_empty());
    let delivery = coordinator.take_traffic_deliveries().pop().unwrap();
    let call = crate::call_control::CallId(7);
    coordinator
        .activate_traffic_delivery(delivery, call, &endpoint)
        .await;
    for index in 0..3 {
        assert_eq!(endpoint.sent.lock().unwrap()[index].call_id(), Some(call.0));
        coordinator
            .handle_adds_page_ack(
                &AddsPageAckMessage {
                    mobile_identity: MobileIdentity::Imsi("001010000000001".into()),
                    mobile_identity_esn: None,
                    tag: page(&endpoint, index).tag,
                    cause: None,
                },
                &endpoint,
            )
            .await;
        if index < 2 {
            assert!(coordinator.take_completed_sms_calls().is_empty());
        }
    }
    assert_eq!(coordinator.take_completed_sms_calls(), [call]);
    for count in 1..=3 {
        let outcome = results.try_recv().unwrap();
        assert_eq!(outcome.segments_delivered, count);
        assert_eq!(
            outcome.result,
            if count == 3 {
                OutcomeResult::Delivered as i32
            } else {
                OutcomeResult::SegmentDelivered as i32
            }
        );
    }
}

#[tokio::test]
async fn permanent_transport_rejection_reports_the_actual_segment_encoding() {
    let mut coordinator = coordinator();
    let endpoint = BinarySmsEndpoint {
        supports_adds_page: true,
        sent: Default::default(),
    };
    let (outcomes, mut results) = tokio::sync::mpsc::channel(4);
    coordinator.set_outcome_reporter(outcomes);
    let mut command = command(1);
    command.request_transport_ack = true;
    coordinator.deliver_from_smsc(command, &endpoint).await;
    let page = page(&endpoint, 0);
    let seq = cdma_common::sms::decode_mt_sms(&page.adds_user_part.data)
        .unwrap()
        .reply_seq
        .unwrap();
    let ack = AddsUserPart {
        burst_type: cdma_common::consts::BURST_TYPE_SMS,
        data: cdma_common::sms::TransportMessage::Acknowledge {
            destination: None,
            reply_seq: seq,
            error_class: 3,
            cause_code: Some(8),
        }
        .encode()
        .unwrap(),
    };
    coordinator
        .handle_transport_ack(
            &MobileIdentity::Imsi("001010000000001".into()),
            &BaseStationId("test-node".into()),
            &ack,
            &endpoint,
        )
        .await;
    let outcome = results.try_recv().unwrap();
    assert_eq!(outcome.result, OutcomeResult::Failed as i32);
    assert_eq!(
        outcome.rejected_encoding,
        Some(u32::from(cdma_common::sms::MsgEncoding::Unicode.code()))
    );
    assert_eq!(outcome.segments_delivered, 0);
}
