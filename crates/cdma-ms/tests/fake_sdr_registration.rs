mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use cdma_common::consts::BURST_TYPE_SMS;
use cdma_common::sms::decode_mo_sms;

use cdma_ms::engine::EngineConfig;
use cdma_ms::event::{ChannelSink, EventSink};
use cdma_ms::radio::TxCalibration;
use cdma_ms::station::MobileStation;
use cdma_ms::tx::MsAccessIdentity;

const FAKE_SDR_EVENT_TIMEOUT: Duration = Duration::from_secs(20);
const FAKE_BTS_SHUTDOWN_BUDGET: Duration = Duration::from_secs(10);

// Concurrent real-time BTS and mobile pairs starve each other on small CI runners.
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

async fn run_registration(group_delay_chips: i64, pilot_pn: u16) -> bool {
    run_registration_with_calibration(group_delay_chips, pilot_pn, calibration()).await
}

async fn run_registration_with_calibration(
    group_delay_chips: i64,
    pilot_pn: u16,
    calibration: TxCalibration,
) -> bool {
    let _serial = FAKE_SDR_SERIAL.lock().await;
    let (radio, mut node) = support::boot_fake_sdr_with_pilot_pn(
        4_000_000,
        group_delay_chips,
        true,
        calibration,
        pilot_pn,
    );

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
    let (sink, _events) = ChannelSink::new();
    ms.add_event_sink(sink as Arc<dyn EventSink>);
    ms.power_on();

    let registered = node.wait_for_mobile(esn, FAKE_SDR_EVENT_TIMEOUT).await;

    ms.shutdown();
    let shutdown_started = Instant::now();
    node.shutdown().await;
    assert!(
        shutdown_started.elapsed() < FAKE_BTS_SHUTDOWN_BUDGET,
        "fake BTS should stop promptly when injected RX closes"
    );
    registered.is_some()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fake_sdr_registers_with_reduced_peak_and_relative_access_ramp() {
    let mut calibration = calibration();
    calibration.peak_limit = 0.4;
    calibration.relative_access_power = true;
    calibration.access_initial_backoff_db = 12.0;
    assert!(run_registration_with_calibration(0, 0, calibration).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fake_sdr_registers_with_no_group_delay() {
    let _ = env_logger::builder().is_test(true).try_init();
    assert!(
        run_registration(0, 0).await,
        "MS should register over the fake SDR with the reverse placed by hardware time"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fake_sdr_registers_with_a_loop_delay_the_radio_reports() {
    let _ = env_logger::builder().is_test(true).try_init();
    assert!(
        run_registration(1, 0).await,
        "a loop delay the radio reports should be canceled"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fake_sdr_registers_with_pilot_pn_510() {
    let _ = env_logger::builder().is_test(true).try_init();
    assert!(
        run_registration(0, 510).await,
        "MS should register over the fake SDR at pilot PN 510"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fake_sdr_delivers_mo_sms_over_hardware_time() {
    let _ = env_logger::builder().is_test(true).try_init();
    let _serial = FAKE_SDR_SERIAL.lock().await;
    let esn: u32 = 0x4CDC_1D09;

    let (radio, mut node) = support::boot_fake_sdr(6_000_000, 0, calibration());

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

    let registered = node.wait_for_mobile(esn, FAKE_SDR_EVENT_TIMEOUT).await;
    assert!(
        registered.is_some(),
        "MS should register before originating"
    );

    ms.originate_sms("5559876".to_string(), "Hi".to_string());
    let sms_bytes = node
        .wait_for_mo_sms(BURST_TYPE_SMS, FAKE_SDR_EVENT_TIMEOUT)
        .await;

    ms.shutdown();
    node.shutdown().await;

    let Some(sms_bytes) = sms_bytes else {
        let history: Vec<String> = events.try_iter().map(|e| format!("{e:?}")).collect();
        panic!(
            "BSC should forward the MO SMS to the MSC as an ADDS Deliver. Mobile events:\n{}",
            history.join("\n")
        );
    };
    let decoded = decode_mo_sms(&sms_bytes).expect("MSC ADDS payload should decode as MO SMS");
    assert_eq!(decoded.destination_number, "5559876");
    assert_eq!(decoded.text, "Hi");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fake_sdr_receives_unicode_and_header_concatenated_mt_sms() {
    let _ = env_logger::builder().is_test(true).try_init();
    use cdma_common::sms::{BearerData, MessageType, MsgEncoding, SmsAddress, TransportMessage};
    use cdma_ms::ms::MsEvent;
    let _serial = FAKE_SDR_SERIAL.lock().await;
    let esn = 0x4CDC_1D09;
    let (radio, mut node) = support::boot_fake_sdr(6_000_000, 0, calibration());
    let ms = MobileStation::start(
        Box::new(radio),
        EngineConfig {
            identity: MsAccessIdentity {
                esn,
                imsi_s: 1234567890,
                meid: Some("A1000012345678".into()),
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
    let registered = node.wait_for_mobile(esn, FAKE_SDR_EVENT_TIMEOUT).await;
    assert!(registered.is_some());
    tokio::time::timeout(FAKE_SDR_EVENT_TIMEOUT, async {
        while !node
            .mobiles
            .borrow()
            .iter()
            .any(|mobile| mobile.esn == Some(esn) && mobile.state == "Registered")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("registration accepted");
    let target_address = node
        .mobiles
        .borrow()
        .iter()
        .find(|mobile| mobile.esn == Some(esn))
        .unwrap()
        .address
        .clone();
    let single = "héllo 你好 😀";
    let long = "你好😀".repeat(25);
    let mut payloads = vec![cdma_common::sms::encode_sms_deliver("5550001", single, 1).unwrap()];
    for bytes in cdma_ms::traffic_tx::encode_multipart_sms_submit("5550001", &long, 42).unwrap() {
        let TransportMessage::PointToPoint(mut message) = TransportMessage::decode(&bytes).unwrap()
        else {
            panic!("SMS transport")
        };
        let mut bearer = BearerData::decode(message.bearer_data.as_ref().unwrap()).unwrap();
        bearer.message_type = Some(MessageType::Deliver);
        message.bearer_data = Some(bearer.encode().unwrap());
        message.originating = Some(SmsAddress::new("5550001").unwrap());
        message.destination = None;
        message.bearer_reply_seq = None;
        payloads.push(TransportMessage::PointToPoint(message).encode().unwrap());
    }
    assert_eq!(payloads.len(), 3);
    let mut received = Vec::new();
    let mut history = Vec::new();
    for bytes in payloads {
        node.sms_tx
            .send(support::SmsRequest {
                originating_number: "5550001".into(),
                text: String::new(),
                target_address: Some(target_address.clone()),
                target_subscriber_id: None,
                timeout_ms: None,
                destination_number: None,
                sms_id: None,
                delivery_attempt_id: None,
                a1_tag: None,
                raw_payload: Some(bytes),
            })
            .await
            .unwrap();
        let event = tokio::time::timeout(FAKE_SDR_EVENT_TIMEOUT, async {
            loop {
                for event in events.try_iter() {
                    if matches!(event, MsEvent::SmsReceived { .. }) {
                        return event;
                    }
                    history.push(format!("{event:?}"));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let failed = event.is_err();
        received.push(event);
        if failed {
            break;
        }
    }
    ms.shutdown();
    node.shutdown().await;
    let mut joined = String::new();
    for (index, event) in received.into_iter().enumerate() {
        let MsEvent::SmsReceived {
            text,
            encoding,
            concat,
            teleservice_id,
            originating_number,
        } = event.unwrap_or_else(|error| {
            panic!(
                "MT SMS received over fake SDR: {error}. Events:\n{}",
                history.join("\n")
            )
        })
        else {
            unreachable!()
        };
        assert_eq!(encoding, Some(MsgEncoding::Unicode.code()));
        assert_eq!(originating_number, "5550001");
        if index == 0 {
            assert_eq!(text, single);
            assert!(concat.is_none());
            assert_eq!(teleservice_id, cdma_common::sms::TELESERVICE_WMT);
        } else {
            assert_eq!(teleservice_id, cdma_common::sms::TELESERVICE_WEMT);
            let part = concat.unwrap();
            assert_eq!((usize::from(part.sequence), part.total), (index, 2));
            joined.push_str(&text);
        }
    }
    assert_eq!(joined, long);
}
