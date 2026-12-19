use super::{bearer::*, text::*, transport::*, *};

#[test]
fn bearer_subparameters_match_fixed_wire_vectors() {
    let vectors: &[&[u8]] = &[
        &[0x00, 3, 0x10, 0, 0x10],
        &[0x01, 6, 0x20, 0x16, 0xc1, 0xee, 0xf0, 0],
        &[0x02, 1, 0x20],
        &[0x03, 6, 0x26, 0x11, 0x11, 0x08, 0x05, 0x09],
        &[0x04, 6, 0x26, 0x11, 0x11, 0x08, 0x05, 0x09],
        &[0x05, 1, 143],
        &[0x06, 6, 0x26, 0x11, 0x11, 0x08, 0x05, 0x09],
        &[0x07, 1, 144],
        &[0x08, 1, 0x80],
        &[0x09, 1, 0x40],
        &[0x0a, 1, 0xf0],
        &[0x0b, 1, 0x42],
        &[0x0c, 1, 0xc0],
        &[0x0d, 1, 6],
        &[0x0e, 3, 0x01, 0x09, 0],
        &[0x0f, 1, 0x40],
        &[0x11, 2, 0x12, 0x34],
        &[0x12, 8, 0x10, 0x88, 0, 0x80, 0x81, 0x88, 0x0c, 0x10],
        &[0x13, 3, 0x10, 1, 0],
        &[0x14, 1, 0xc2],
        &[0x15, 1, 0xff],
        &[0x7f, 2, 0xca, 0xfe],
    ];
    for &bytes in vectors {
        let decoded = BearerData::decode(bytes).unwrap();
        assert_eq!(
            decoded.encode().unwrap(),
            bytes,
            "subparameter {:#04x}",
            bytes[0]
        );
    }
    let decoded = BearerData::decode(&[0x10, 3, 0x10, 0x0c, 0x10]).unwrap();
    assert_eq!(decoded.multi_encoding[0].text(), "A");
    assert!(decoded.encode().is_err());
}

#[test]
fn timestamps_validate_bcd_calendar_and_century() {
    let invalid: &[&[u8]] = &[
        &[3, 6, 0x26, 0x1a, 0x11, 0, 0, 0],
        &[3, 6, 0x26, 0x02, 0x30, 0, 0, 0],
        &[3, 6, 0x26, 0x11, 0x11, 0x24, 0, 0],
        &[3, 5, 0, 0, 0, 0, 0],
    ];
    for bytes in invalid {
        assert!(BearerData::decode(bytes).is_err());
    }
    for (year, bcd) in [(1996, 0x96), (1999, 0x99), (2000, 0), (2095, 0x95)] {
        let bearer = BearerData {
            timestamp: Some(SmsTimestamp {
                year,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            }),
            ..Default::default()
        };
        assert_eq!(bearer.encode().unwrap()[2], bcd);
        assert_eq!(
            BearerData::decode(&bearer.encode().unwrap()).unwrap(),
            bearer
        );
    }
}

#[test]
fn text_encoders_preserve_scripts_and_gsm_extension_characters() {
    for (encoding, text) in [
        (MsgEncoding::Ascii7, "Hello\r\n"),
        (MsgEncoding::Latin, "café déjà vu"),
        (MsgEncoding::Unicode, "Zażółć gęślą jaźń 你好 😀"),
        (MsgEncoding::Gsm7, "£ΔΦΓΛΩΠΨΣΘΞ€^{}\\[~]|"),
        (MsgEncoding::Gsm7, "Hi"),
    ] {
        let encoded = encode_text(encoding, text).unwrap();
        let bytes = encoded.encode().unwrap();
        assert_eq!(EncodedUserData::decode(&bytes).unwrap().text(), text);
    }
    let hi = encode_text(MsgEncoding::Gsm7, "Hi").unwrap();
    assert_eq!(hi.chari, [0xc8, 0x34]);
    assert_eq!(field_count(MsgEncoding::Unicode, "😀"), 2);
    assert_eq!(field_count(MsgEncoding::Gsm7, "€"), 2);
    assert!(!fits(MsgEncoding::Ascii7, "é"));
    assert!(encode_text(MsgEncoding::Latin, "你好").is_err());
}

#[test]
fn malformed_records_and_duplicate_parameters_are_rejected() {
    for bytes in [&[0x08][..], &[0x08, 2, 0], &[0x08, 1, 0, 0x08, 1, 0]] {
        assert!(BearerData::decode(bytes).is_err());
    }
    assert!(TransportMessage::decode(&[0, 0, 2, 0x10]).is_err());
    assert!(TransportMessage::decode(&[2, 7, 1, 3]).is_err());
}

#[test]
fn transport_roundtrips_addresses_binary_and_acknowledgments() {
    for number in ["", "1234567890*#", "+15551234", "SMSC"] {
        let point = PointToPoint {
            teleservice_id: TELESERVICE_WMT,
            originating: Some(SmsAddress::new(number).unwrap()),
            destination: Some(SmsAddress::new("1234").unwrap()),
            bearer_reply_seq: Some(63),
            bearer_data: Some(vec![0, 128, 255]),
            ..Default::default()
        };
        let message = TransportMessage::PointToPoint(point);
        assert_eq!(
            TransportMessage::decode(&message.encode().unwrap()).unwrap(),
            message
        );
    }
    for (error_class, cause_code) in [(0, None), (2, Some(4)), (3, Some(8))] {
        let message = TransportMessage::Acknowledge {
            destination: Some(SmsAddress::new("1234").unwrap()),
            reply_seq: 63,
            error_class,
            cause_code,
        };
        assert_eq!(
            TransportMessage::decode(&message.encode().unwrap()).unwrap(),
            message
        );
    }
}

#[test]
fn concatenated_headers_roundtrip_all_supported_encodings() {
    use super::udh::*;
    for reference in [42, 0x1234] {
        let header = UserDataHeader::concatenation(ConcatInfo {
            reference,
            total: 2,
            sequence: 1,
        })
        .unwrap();
        for (encoding, text) in [
            (MsgEncoding::Ascii7, "Hello!"),
            (MsgEncoding::Latin, "café"),
            (MsgEncoding::Unicode, "你好😀"),
            (MsgEncoding::Gsm7, "Hi €^"),
        ] {
            let data = encode_text_with_header(encoding, text, Some(&header)).unwrap();
            let parsed = EncodedUserData::decode(&data.encode().unwrap()).unwrap();
            let (decoded_header, decoded_text) = decode_text(&parsed, true).unwrap();
            assert_eq!(decoded_header.unwrap(), header);
            assert_eq!(decoded_text, text, "{encoding:?}");
        }
    }
    assert!(UserDataHeader::decode(&[5, 0, 3, 1]).is_err());
    assert!(UserDataHeader::decode(&[5, 0, 3, 1, 2, 0]).is_err());
}

#[test]
fn segmentation_respects_encoded_budget_and_keeps_characters_intact() {
    use super::segment::*;
    for (encoding, text) in [
        (MsgEncoding::Ascii7, "a".repeat(400)),
        (MsgEncoding::Unicode, "😀界".repeat(100)),
        (MsgEncoding::Gsm7, "€^".repeat(150)),
        (MsgEncoding::Latin, "é".repeat(300)),
    ] {
        for method in [ConcatMethod::Header, ConcatMethod::TextPrefix] {
            let parts =
                segment_text(&text, encoding, method, &SegmentPolicy::default(), 42).unwrap();
            assert!(parts.len() > 1);
            let mut reconstructed = String::new();
            for part in &parts {
                let data =
                    encode_text_with_header(encoding, &part.text, part.header.as_ref()).unwrap();
                assert!(data.chari.len() <= DEFAULT_SEGMENT_OCTETS);
                let (_, decoded) = decode_text(&data, part.header.is_some()).unwrap();
                if method == ConcatMethod::Header {
                    reconstructed.push_str(&decoded);
                } else {
                    reconstructed.push_str(decoded.split_once(") ").unwrap().1);
                }
            }
            assert_eq!(reconstructed, text);
        }
        assert_eq!(
            segment_text(
                &text,
                encoding,
                ConcatMethod::None,
                &SegmentPolicy::default(),
                42
            )
            .unwrap_err(),
            SmsCodecError::MultipartDisabled
        );
    }
    assert!(matches!(
        segment_text(
            &"a".repeat(2000),
            MsgEncoding::Ascii7,
            ConcatMethod::Header,
            &SegmentPolicy::default(),
            42
        ),
        Err(SmsCodecError::TooManySegments { .. })
    ));
}

#[test]
fn category_program_names_keep_gsm_padding_between_entries() {
    let categories = ["A", "BC", "€^", "你好"];
    for encoding in [MsgEncoding::Gsm7, MsgEncoding::Ascii7, MsgEncoding::Unicode] {
        let bearer = BearerData {
            category_program_data: Some(CategoryProgramData {
                encoding,
                categories: categories[..3]
                    .iter()
                    .enumerate()
                    .map(|(index, name)| CategoryProgram {
                        operation: 1,
                        category: index as u16,
                        language: 1,
                        max_messages: 5,
                        alert: 0,
                        name: if encoding == MsgEncoding::Ascii7 {
                            "A"
                        } else {
                            name
                        }
                        .to_string(),
                    })
                    .collect(),
            }),
            ..Default::default()
        };
        assert_eq!(
            BearerData::decode(&bearer.encode().unwrap()).unwrap(),
            bearer
        );
    }
}

#[test]
fn multiple_encoding_user_data_decodes_mixed_scripts_without_losing_surrogates() {
    let bearer =
        BearerData::decode(&[0x10, 9, 0x10, 0x0c, 0x12, 0x01, 0x6c, 0x1e, 0xef, 0, 0]).unwrap();
    assert_eq!(bearer.multi_encoding.len(), 2);
    assert_eq!(bearer.multi_encoding[0].encoding, MsgEncoding::Ascii7);
    assert_eq!(bearer.multi_encoding[0].text(), "A");
    assert_eq!(bearer.multi_encoding[1].encoding, MsgEncoding::Unicode);
    assert_eq!(bearer.multi_encoding[1].num_fields, 2);
    assert_eq!(bearer.multi_encoding[1].text(), "😀");
    assert!(bearer.encode().is_err());
}

#[test]
fn vmn_deliver_roundtrips_the_message_count() {
    let encoded = encode_vmn_deliver("5550000", 12, Some("Voicemail"), 7).unwrap();
    let decoded = decode_mt_sms(&encoded).unwrap();
    assert_eq!(decoded.teleservice_id, TELESERVICE_VMN);
    assert_eq!(decoded.message_count, Some(12));
    assert_eq!(decoded.text, "Voicemail");
    assert_eq!(decoded.message_id, 7);
    let capped = decode_mt_sms(&encode_vmn_deliver("5550000", 150, None, 8).unwrap()).unwrap();
    assert_eq!(capped.message_count, Some(MAX_VMN_MESSAGE_COUNT));
    assert!(capped.text.is_empty());
}
