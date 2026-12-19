use super::*;
use cdma_common::sms::{
    BearerData, MessageType, MsgEncoding, TELESERVICE_WEMT,
    bearer::{MessageStatus, Priority, ReplyOption, SmsTimestamp},
    text::decode_text,
};

fn submission(text: &str) -> model::SmsSubmission {
    let now = chrono::DateTime::parse_from_rfc3339("2026-11-11T08:05:09Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    model::SmsSubmission {
        sms_id: uuid::Uuid::from_u128(42),
        message_idempotency_key: None,
        originating_number: "1234".into(),
        destination_number: Some("5678".into()),
        destination_esn: None,
        destination_imsi: None,
        originating_subscriber_id: None,
        destination_subscriber_id: None,
        text: text.into(),
        state: model::SmsState::Accepted,
        failure_reason: None,
        created_at: now,
        updated_at: now,
        teleservice_id: None,
        raw_user_data: None,
        from_interconnect: false,
        metadata: Default::default(),
    }
}
#[test]
fn encoding_defaults_are_deterministic_and_loss_requires_an_explicit_policy() {
    use config::{TextEncoding, UnencodablePolicy};
    for (text, expected) in [
        ("Hi", MsgEncoding::Ascii7),
        ("café", MsgEncoding::Unicode),
        ("你好 😀", MsgEncoding::Unicode),
    ] {
        let choice =
            encoding::choose_encoding(text, TextEncoding::Auto, UnencodablePolicy::Reject).unwrap();
        assert_eq!(choice.encoding, expected);
        assert_eq!(choice.text, text);
        assert!(!choice.degraded);
    }
    assert!(
        encoding::choose_encoding("你好", TextEncoding::Latin, UnencodablePolicy::Reject).is_err()
    );
    let choice = encoding::choose_encoding(
        "Zażółć gęślą jaźń",
        TextEncoding::Ascii,
        UnencodablePolicy::Replace,
    )
    .unwrap();
    assert_eq!(choice.text, "Zazolc gesla jazn");
    assert!(choice.degraded);
    let choice =
        encoding::choose_encoding("café 你好", TextEncoding::Latin, UnencodablePolicy::Replace)
            .unwrap();
    assert_eq!(choice.text, "café ??");
}
#[test]
fn multipart_messages_have_stable_identifiers_and_timestamps_across_retries() {
    let original = submission(&"你好😀".repeat(70));
    let settings = config::TextOptions {
        timestamp: config::TimestampPolicy::Utc,
        concat: config::ConcatPolicy::Header,
        ..Default::default()
    };
    let first = mt_build::build_mt_segments(&original, &settings).unwrap();
    let retry = mt_build::build_mt_segments(&original, &settings).unwrap();
    assert!(first.segments.len() > 1);
    assert_eq!(first.segments, retry.segments);
    let mut joined = String::new();
    for (index, segment) in first.segments.iter().enumerate() {
        assert_eq!(segment.teleservice_id, TELESERVICE_WEMT);
        let bearer = BearerData::decode(&segment.bearer_data).unwrap();
        assert_eq!(
            bearer.timestamp,
            Some(SmsTimestamp {
                year: 2026,
                month: 11,
                day: 11,
                hour: 8,
                minute: 5,
                second: 9
            })
        );
        let (header, text) = decode_text(bearer.user_data.as_ref().unwrap(), true).unwrap();
        let part = header.unwrap().concat().unwrap().unwrap();
        assert_eq!(part.sequence as usize, index + 1);
        joined.push_str(&text);
    }
    assert_eq!(joined, original.text);
}
#[test]
fn reports_preserve_the_original_message_id_and_never_request_another_report() {
    let mut original = submission("Hello");
    original.metadata.options.origin_message_id = Some(123);
    original.metadata.options.delivery_ack_requested = true;
    for (state, class, code) in [
        (model::SmsState::Delivered, 0, 2),
        (model::SmsState::Forwarded, 0, 0),
        (model::SmsState::Failed, 3, 31),
        (model::SmsState::Expired, 3, 13),
    ] {
        let report = acknowledgment::delivery_report(&original, &state).unwrap();
        assert_eq!(report.metadata.ack_of_sms_id, Some(original.sms_id));
        assert_eq!(
            report.destination_number,
            Some(original.originating_number.clone())
        );
        assert!(!report.metadata.options.delivery_ack_requested);
        assert_eq!(
            report.metadata.options.message_status,
            Some(MessageStatus {
                error_class: class,
                code
            })
        );
        let built = mt_build::build_mt_segments(&report, &Default::default()).unwrap();
        let bearer = BearerData::decode(&built.segments[0].bearer_data).unwrap();
        assert_eq!(bearer.message_type, Some(MessageType::DeliveryAck));
        assert_eq!(bearer.message_id, 123);
        assert_eq!(
            bearer.message_status,
            Some(MessageStatus {
                error_class: class,
                code
            })
        );
    }
}
#[test]
fn options_roundtrip_and_mt_never_sets_delivery_ack_requested() {
    let mut original = submission("hello");
    original.metadata.options = model::BearerOptions {
        text_encoding: Some(config::TextEncoding::Unicode),
        concat: Some(config::ConcatPolicy::Header),
        unencodable: Some(config::UnencodablePolicy::Reject),
        priority: Some(Priority::Urgent as u8),
        privacy: Some(2),
        callback_number: Some("+15551234".into()),
        language: Some(6),
        alert_priority: Some(3),
        display_mode: Some(1),
        user_ack_requested: true,
        read_ack_requested: true,
        delivery_ack_requested: true,
        origin_message_id: Some(25),
        ..Default::default()
    };
    let wire = options::options_to_proto(&original.metadata);
    let decoded = options::metadata_from_options(Some(&wire)).unwrap();
    assert_eq!(decoded.options, original.metadata.options);
    let built = mt_build::build_mt_segments(&original, &Default::default()).unwrap();
    let bearer = BearerData::decode(&built.segments[0].bearer_data).unwrap();
    assert_eq!(
        bearer.reply_option,
        Some(ReplyOption {
            user_ack: true,
            read_ack: true,
            delivery_ack: false,
            report: false
        })
    );
    assert_eq!(bearer.priority, Some(Priority::Urgent));
    assert_eq!(bearer.callback_number.unwrap().digits, "+15551234");
}
#[test]
fn relative_validity_and_deferred_delivery_are_converted_at_ingress() {
    let now = submission("").created_at;
    let bearer = BearerData {
        message_type: Some(MessageType::Submit),
        message_id: 1,
        validity_relative: Some(0),
        deferred_relative: Some(1),
        ..Default::default()
    };
    let metadata = options::metadata_from_bearer(&bearer, &Default::default(), now).unwrap();
    assert_eq!(
        metadata.expires_at,
        Some(now + chrono::Duration::minutes(5))
    );
    assert_eq!(
        metadata.not_before,
        Some(now + chrono::Duration::minutes(10))
    );
    assert!(
        config::TextOptions {
            max_segments: 256,
            ..Default::default()
        }
        .validate()
        .is_err()
    );
}

#[test]
fn wap_datagrams_are_segmented_with_ports_only_in_part_zero() {
    let mut original = submission("");
    original.teleservice_id = Some(cdma_common::sms::TELESERVICE_WAP);
    let mut payload = vec![0, 1, 0, 0x23, 0xf0, 0x0b, 0x84];
    payload.extend((0..600).map(|index| index as u8));
    original.raw_user_data = Some(payload.clone());
    let built = mt_build::build_mt_segments(&original, &Default::default()).unwrap();
    assert_eq!(built.segments.len(), 5);
    let mut joined = payload[..7].to_vec();
    for (index, segment) in built.segments.iter().enumerate() {
        let bearer = BearerData::decode(&segment.bearer_data).unwrap();
        assert_eq!(segment.teleservice_id, cdma_common::sms::TELESERVICE_WAP);
        assert!(bearer.timestamp.is_none());
        let data = bearer.user_data.unwrap();
        assert_eq!(data.encoding, MsgEncoding::Octet);
        assert_eq!(&data.chari[..3], &[0, 5, index as u8]);
        joined.extend_from_slice(&data.chari[if index == 0 { 7 } else { 3 }..]);
    }
    assert_eq!(joined, payload);
}

#[test]
fn extended_wemt_headers_preserve_original_encoding_and_fields() {
    use cdma_common::sms::{
        text::encode_text_with_header,
        udh::{HeaderElement, UserDataHeader},
    };
    let header = UserDataHeader {
        elements: vec![HeaderElement {
            identifier: 0x0a,
            data: vec![0, 3, 1],
        }],
    };
    let data = encode_text_with_header(MsgEncoding::Unicode, "你好 😀", Some(&header)).unwrap();
    let mut original = submission("你好 😀");
    original.teleservice_id = Some(TELESERVICE_WEMT);
    original.raw_user_data = Some(data.chari.clone());
    original.metadata.original_user_data = Some(data.clone());
    original.metadata.options.header_ind = true;
    let built = mt_build::build_mt_segments(&original, &Default::default()).unwrap();
    assert_eq!(built.segments.len(), 1);
    assert_eq!(built.encoding, Some(MsgEncoding::Unicode));
    let bearer = BearerData::decode(&built.segments[0].bearer_data).unwrap();
    assert_eq!(bearer.user_data.unwrap(), data);
    assert!(bearer.header_ind);
    let settings = config::TextOptions {
        encoding: config::TextEncoding::Ascii,
        ..Default::default()
    };
    let preserved = mt_build::build_mt_segments(&original, &settings).unwrap();
    assert_eq!(preserved.segments, built.segments);
    assert!(!preserved.degraded);
}

#[test]
fn category_programming_rejects_reserved_operations_and_alerts() {
    let mut options = crate::proto::BearerOptions {
        categories: vec![crate::proto::CategoryProgram {
            operation: 1,
            alert: 11,
            name: "Weather".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(crate::options::metadata_from_options(Some(&options)).is_ok());
    options.categories[0].operation = 3;
    assert!(crate::options::metadata_from_options(Some(&options)).is_err());
    options.categories[0].operation = 2;
    options.categories[0].alert = 12;
    assert!(crate::options::metadata_from_options(Some(&options)).is_err());
}

#[test]
fn per_message_controls_override_network_defaults_without_changing_them() {
    use config::{ConcatPolicy, TextEncoding, TextOptions, UnencodablePolicy};
    let settings = TextOptions {
        encoding: TextEncoding::Ascii,
        concat: ConcatPolicy::Off,
        ..Default::default()
    };
    let mut original = submission(&"你好😀".repeat(25));
    assert!(mt_build::build_mt_segments(&original, &settings).is_err());
    original.metadata.options.text_encoding = Some(TextEncoding::Unicode);
    original.metadata.options.concat = Some(ConcatPolicy::Header);
    let built = mt_build::build_mt_segments(&original, &settings).unwrap();
    assert_eq!(built.encoding, Some(MsgEncoding::Unicode));
    assert_eq!(built.segments.len(), 2);
    assert!(
        built
            .segments
            .iter()
            .all(|segment| BearerData::decode(&segment.bearer_data).unwrap().header_ind)
    );
    original.metadata.options.text_encoding = Some(TextEncoding::Auto);
    assert_eq!(
        mt_build::build_mt_segments(&original, &settings)
            .unwrap()
            .segments,
        built.segments
    );
    original.metadata.options.concat = Some(ConcatPolicy::Off);
    assert!(mt_build::build_mt_segments(&original, &settings).is_err());
    let plain = submission("你好");
    assert!(mt_build::build_mt_segments(&plain, &settings).is_err());
    let mut replacement = plain;
    replacement.metadata.options.unencodable = Some(UnencodablePolicy::Replace);
    let built = mt_build::build_mt_segments(&replacement, &settings).unwrap();
    assert_eq!(built.encoding, Some(MsgEncoding::Ascii7));
    assert!(built.degraded);
    assert_eq!(
        BearerData::decode(&built.segments[0].bearer_data)
            .unwrap()
            .user_data
            .unwrap()
            .text(),
        "??"
    );
    assert_eq!(settings.encoding, TextEncoding::Ascii);
    assert_eq!(settings.concat, ConcatPolicy::Off);
}

#[test]
fn mt_control_values_are_validated_and_config_typos_fail() {
    for options in [
        proto::BearerOptions {
            text_encoding: Some(99),
            ..Default::default()
        },
        proto::BearerOptions {
            concat: Some(proto::SmsConcatMethod::Unspecified as i32),
            ..Default::default()
        },
        proto::BearerOptions {
            unencodable: Some(99),
            ..Default::default()
        },
    ] {
        assert!(options::metadata_from_options(Some(&options)).is_err());
    }
    assert!(serde_json::from_str::<config::TextOptions>(r#"{"non_ascii":"unicode"}"#).is_err());
    assert!(serde_json::from_str::<config::TextOptions>(r#"{"encoding":"invalid"}"#).is_err());
    assert!(serde_json::from_str::<config::TextOptions>(r#"{"concat":"auto"}"#).is_err());
}

#[test]
fn voice_mail_notification_count_is_sent_in_number_of_messages() {
    let options = crate::proto::BearerOptions {
        number_of_messages: Some(150),
        ..Default::default()
    };
    let mut original = submission("New voicemail");
    original.teleservice_id = Some(cdma_common::sms::TELESERVICE_VMN);
    original.metadata = crate::options::metadata_from_options(Some(&options)).unwrap();
    let built = mt_build::build_mt_segments(&original, &Default::default()).unwrap();
    assert_eq!(built.segments.len(), 1);
    assert_eq!(
        built.segments[0].teleservice_id,
        cdma_common::sms::TELESERVICE_VMN
    );
    let bearer = BearerData::decode(&built.segments[0].bearer_data).unwrap();
    assert_eq!(
        bearer.number_of_messages,
        Some(cdma_common::sms::MAX_VMN_MESSAGE_COUNT)
    );
    assert_eq!(bearer.user_data.unwrap().text(), "New voicemail");
}
