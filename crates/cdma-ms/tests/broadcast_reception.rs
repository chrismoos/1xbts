mod support;

use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use cdma_bts::bts::broadcast::{BroadcastCommand, BroadcastDelivery, BroadcastOutcome};
use cdma_common::consts::BURST_TYPE_SMS;
use cdma_common::lac::paging_messages::ForwardDataBurstMessage;
use cdma_common::sms_broadcast::{BroadcastBearerData, build_text_broadcast, service_category};

use cdma_ms::engine::EngineConfig;
use cdma_ms::event::{ChannelSink, EventSink};
use cdma_ms::ms::MsEvent;
use cdma_ms::radio::TxCalibration;
use cdma_ms::station::MobileStation;
use cdma_ms::tx::MsAccessIdentity;

const EVENT_TIMEOUT: Duration = Duration::from_secs(20);
const ZONE_ID: u8 = 0;

// Real-time simulations starve each other in parallel.
static FAKE_SDR_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn calibration() -> TxCalibration {
    TxCalibration {
        tx_reference_dbm: 0.0,
        estimated_full_scale_dbm: None,
        power_control: false,
        peak_limit: 0.8,
        relative_access_power: false,
        access_initial_backoff_db: 0.0,
    }
}

fn wait_for_broadcast(events: &Receiver<MsEvent>, timeout: Duration) -> Option<MsEvent> {
    let deadline = Instant::now() + timeout;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match events.recv_timeout(left) {
            Ok(event @ MsEvent::BroadcastReceived { .. }) => return Some(event),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    None
}

fn command(address_octets: &[u8], fields: Vec<u8>) -> BroadcastCommand {
    BroadcastCommand {
        burst_type: BURST_TYPE_SMS,
        bc_addr: address_octets.to_vec(),
        data_burst_sdu: ForwardDataBurstMessage {
            msg_number: 1,
            burst_type: BURST_TYPE_SMS,
            num_msgs: 1,
            fields,
        }
        .to_sdu()
        .to_packed_bytes(),
        correlation_id: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_mobile_receives_a_paging_channel_broadcast() {
    let _ = env_logger::builder().is_test(true).try_init();
    let _serial = FAKE_SDR_SERIAL.lock().await;
    let (radio, mut node) = support::boot_fake_sdr(4_000_000, 0, calibration());
    let esn: u32 = 0x4CDC_1D09;
    let ms = MobileStation::start(
        Box::new(radio),
        EngineConfig {
            identity: MsAccessIdentity {
                esn,
                imsi_s: 1234567890,
                meid: Some("A1000012345678".to_string()),
                ..Default::default()
            },
            sample_rate_hz: support::SAMPLE_RATE_HZ as f64,
            power_up_delay: Duration::ZERO,
            ..Default::default()
        },
    );
    let (sink, events) = ChannelSink::new();
    ms.add_event_sink(sink as Arc<dyn EventSink>);
    ms.power_on();
    assert!(
        node.wait_for_mobile(esn, EVENT_TIMEOUT).await.is_some(),
        "MS should camp and register first"
    );

    let mut short = BroadcastBearerData::new(1, "not for us");
    short.priority = Some(0);
    let (_, short_fields) =
        build_text_broadcast(service_category::EMERGENCY_BROADCASTS, ZONE_ID, 1, &short).unwrap();
    node.broadcast
        .push(command(&[0x00, 0x01], short_fields))
        .expect("queue accepts a two-octet address");

    let bearer = BroadcastBearerData::new(7, "TEST 1");
    let (address, fields) =
        build_text_broadcast(service_category::EMERGENCY_BROADCASTS, ZONE_ID, 2, &bearer).unwrap();
    node.broadcast
        .push(command(&address.to_octets(), fields))
        .expect("queue accepts the broadcast");

    let received = tokio::task::block_in_place(|| wait_for_broadcast(&events, EVENT_TIMEOUT));
    ms.shutdown();
    node.shutdown().await;

    assert_eq!(
        received,
        Some(MsEvent::BroadcastReceived {
            priority: 0,
            message_id: 2,
            zone_id: ZONE_ID,
            service_category: service_category::EMERGENCY_BROADCASTS,
            language: 0,
            text: "TEST 1".into(),
            cmas: None,
        }),
        "the five-octet broadcast arrives and the two-octet one does not"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adds_page_broadcast_reaches_an_idle_mobile_through_the_bsc() {
    let _ = env_logger::builder().is_test(true).try_init();
    let _serial = FAKE_SDR_SERIAL.lock().await;
    let (radio, mut node) = support::boot_fake_sdr(4_000_000, 0, calibration());
    let esn: u32 = 0x4CDC_1D0A;
    let ms = MobileStation::start(
        Box::new(radio),
        EngineConfig {
            identity: MsAccessIdentity {
                esn,
                imsi_s: 1234567891,
                meid: Some("A1000012345679".to_string()),
                ..Default::default()
            },
            sample_rate_hz: support::SAMPLE_RATE_HZ as f64,
            power_up_delay: Duration::ZERO,
            ..Default::default()
        },
    );
    let (sink, events) = ChannelSink::new();
    ms.add_event_sink(sink as Arc<dyn EventSink>);
    ms.power_on();
    assert!(
        node.wait_for_mobile(esn, EVENT_TIMEOUT).await.is_some(),
        "MS should camp and register first"
    );

    let mut bearer = BroadcastBearerData::new(3, "Shelter in place");
    bearer.priority = Some(cdma_common::sms_broadcast::priority::EMERGENCY);
    bearer.language = Some(cdma_common::sms_broadcast::language::ENGLISH);
    let (address, payload) =
        build_text_broadcast(service_category::CMAS_EXTREME, ZONE_ID, 9, &bearer).unwrap();
    let identity = cdma_ios::BroadcastAddress {
        priority: address.priority,
        message_id: address.message_id,
        zone_id: address.zone_id,
        service: address.service,
        language: address.language,
    };
    let page = cdma_ios::AddsPageMessage {
        mobile_identity: cdma_ios::MobileIdentity::BroadcastAddress(identity),
        adds_user_part: cdma_ios::AddsUserPart {
            burst_type: BURST_TYPE_SMS,
            data: payload,
        },
        tag: Some(cdma_ios::Tag(0x4000_0001)),
        cell_identifier_list: None,
        slot_cycle_index: None,
    };
    node.msc
        .inject_from_msc(cdma_ios::EncodedA1Message::from_message(
            &cdma_ios::Message::new(cdma_ios::MessageType::AddsPage, page.encode().unwrap()),
        ))
        .await;

    let received = tokio::task::block_in_place(|| wait_for_broadcast(&events, EVENT_TIMEOUT));
    let acks = node.msc.adds_page_acks();
    ms.shutdown();
    node.shutdown().await;

    assert_eq!(
        received,
        Some(MsEvent::BroadcastReceived {
            priority: cdma_common::sms_broadcast::priority::EMERGENCY,
            message_id: 9,
            zone_id: ZONE_ID,
            service_category: service_category::CMAS_EXTREME,
            language: cdma_common::sms_broadcast::language::ENGLISH,
            text: "Shelter in place".into(),
            cmas: None,
        })
    );
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].tag, Some(cdma_ios::Tag(0x4000_0001)));
    assert_eq!(acks[0].cause, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_mobile_decodes_a_cmas_alert_once() {
    use cdma_common::cmas::{
        CmaeCategory, CmaeExpires, CmasAlert, CmasAlertTextLayout, build_cmas_broadcast, category,
        certainty, response_type, severity, urgency,
    };
    let _ = env_logger::builder().is_test(true).try_init();
    let _serial = FAKE_SDR_SERIAL.lock().await;
    let (radio, mut node) = support::boot_fake_sdr(4_000_000, 0, calibration());
    let esn: u32 = 0x4CDC_1D0B;
    let ms = MobileStation::start(
        Box::new(radio),
        EngineConfig {
            identity: MsAccessIdentity {
                esn,
                imsi_s: 1234567892,
                meid: Some("A100001234567A".to_string()),
                ..Default::default()
            },
            sample_rate_hz: support::SAMPLE_RATE_HZ as f64,
            power_up_delay: Duration::ZERO,
            ..Default::default()
        },
    );
    let (sink, events) = ChannelSink::new();
    ms.add_event_sink(sink as Arc<dyn EventSink>);
    ms.power_on();
    assert!(
        node.wait_for_mobile(esn, EVENT_TIMEOUT).await.is_some(),
        "MS should camp and register first"
    );

    let alert = CmasAlert {
        service_category: service_category::CMAS_PRESIDENTIAL,
        identifier: 0x0242,
        category: CmaeCategory {
            category: category::SAFETY,
            response_type: response_type::EVACUATE,
            severity: severity::EXTREME,
            urgency: urgency::IMMEDIATE,
            certainty: certainty::OBSERVED,
        },
        expires: CmaeExpires {
            year: 26,
            month: 12,
            day: 6,
            hours: 20,
            minutes: 0,
            seconds: 0,
        },
        language: cdma_common::sms_broadcast::language::ENGLISH,
        text: "Evacuate the coast now".into(),
    };
    let (address, fields) =
        build_cmas_broadcast(&alert, ZONE_ID, CmasAlertTextLayout::CharsetPrefixed).unwrap();
    node.broadcast
        .push(command(&address.to_octets(), fields.clone()))
        .expect("queue accepts the alert");

    let received = tokio::task::block_in_place(|| wait_for_broadcast(&events, EVENT_TIMEOUT));

    // The same alert under another broadcast address passes the address
    // discard window but has an identifier already presented.
    let mut other_address = address;
    other_address.zone_id = 1;
    node.broadcast
        .push(command(&other_address.to_octets(), fields))
        .expect("queue accepts the repeat");
    let repeat =
        tokio::task::block_in_place(|| wait_for_broadcast(&events, Duration::from_secs(4)));
    ms.shutdown();
    node.shutdown().await;

    let Some(MsEvent::BroadcastReceived {
        service_category: category_received,
        text,
        cmas,
        priority,
        ..
    }) = received
    else {
        panic!("CMAS alert not received");
    };
    assert_eq!(category_received, service_category::CMAS_PRESIDENTIAL);
    assert_eq!(priority, cdma_common::sms_broadcast::priority::EMERGENCY);
    assert_eq!(text, "Evacuate the coast now");
    let cmas = cmas.expect("CMAS records decoded");
    assert_eq!(cmas.identifier.unwrap().identifier, 0x0242);
    assert_eq!(
        cmas.category.unwrap().response_type,
        response_type::EVACUATE
    );
    assert!(repeat.is_none(), "a CMAS alert is presented once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_mobile_receives_a_periodic_broadcast() {
    const BCAST_INDEX: u8 = 1;
    let _ = env_logger::builder().is_test(true).try_init();
    let _serial = FAKE_SDR_SERIAL.lock().await;
    let mut settings = cdma_bts::bts::BtsRuntimeSettings::default();
    settings
        .downlink
        .paging
        .message_defaults
        .extended_system_parameters
        .bcast_index = BCAST_INDEX;
    let (radio, mut node) =
        support::boot_fake_sdr_with_settings(4_000_000, calibration(), settings);
    let esn: u32 = 0x4CDC_1D0B;
    let ms = MobileStation::start(
        Box::new(radio),
        EngineConfig {
            identity: MsAccessIdentity {
                esn,
                imsi_s: 1234567892,
                meid: Some("A1000012345680".to_string()),
                ..Default::default()
            },
            sample_rate_hz: support::SAMPLE_RATE_HZ as f64,
            power_up_delay: Duration::ZERO,
            ..Default::default()
        },
    );
    let (sink, events) = ChannelSink::new();
    ms.add_event_sink(sink as Arc<dyn EventSink>);
    ms.power_on();
    assert!(
        node.wait_for_mobile(esn, EVENT_TIMEOUT).await.is_some(),
        "MS should camp and register first"
    );

    let bearer = BroadcastBearerData::new(9, "PERIODIC");
    let (address, fields) =
        build_text_broadcast(service_category::EMERGENCY_BROADCASTS, ZONE_ID, 4, &bearer).unwrap();
    node.broadcast
        .push(command(&address.to_octets(), fields))
        .expect("queue accepts the broadcast");

    let received = tokio::task::block_in_place(|| wait_for_broadcast(&events, EVENT_TIMEOUT));
    let deadline = Instant::now() + EVENT_TIMEOUT;
    let mut reports = Vec::new();
    while reports.is_empty() && Instant::now() < deadline {
        reports = node.broadcast.drain_reports();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    ms.shutdown();
    node.shutdown().await;

    assert!(
        reports.iter().any(|report| matches!(
            report.outcome,
            BroadcastOutcome::Completed {
                delivery: BroadcastDelivery::Periodic {
                    bcast_index: BCAST_INDEX,
                    ..
                },
                ..
            }
        )),
        "the broadcast is sent with periodic broadcast paging: {reports:?}"
    );
    let Some(MsEvent::BroadcastReceived {
        message_id, text, ..
    }) = received
    else {
        panic!("periodic broadcast not received");
    };
    assert_eq!((message_id, text.as_str()), (4, "PERIODIC"));
}
