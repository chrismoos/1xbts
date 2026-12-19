use super::*;
use crate::bits::Bitstream;
const MESSAGE_TYPE_DELIVER: u8 = 1;
const MO_REPLY_SEQUENCE: u8 = 0;
use text::msg_encoding;
fn encode_bearer_data(
    output: &mut Vec<u8>,
    data: &UserData,
    id: u16,
    kind: u8,
) -> Result<(), SmsEncodeError> {
    let bearer = BearerData {
        message_type: Some(MessageType::try_from(kind)?),
        message_id: id,
        user_data: Some(data.encode()?),
        ..Default::default()
    };
    wire::tlv(output, 8, &bearer.encode()?)?;
    Ok(())
}
fn decode_user_data_subparameter(bytes: &[u8]) -> (String, Vec<u8>) {
    let Some(data) = EncodedUserData::decode(bytes).ok() else {
        return (String::new(), Vec::new());
    };
    if data.encoding.is_text() {
        (data.text(), Vec::new())
    } else {
        (String::new(), data.chari)
    }
}
fn bitstream_to_packed_bytes(bs: &Bitstream) -> Vec<u8> {
    bs.bits()
        .chunks(8)
        .map(|chunk| {
            let mut byte = 0u8;
            for (i, &bit) in chunk.iter().enumerate() {
                byte |= (bit & 1) << (7 - i);
            }
            byte
        })
        .collect()
}

fn char_to_dtmf(ch: char) -> Option<u8> {
    match ch {
        '1'..='9' => Some(ch as u8 - b'0'),
        '0' => Some(10),
        '*' => Some(11),
        '#' => Some(12),
        _ => None,
    }
}
fn bits_to_u8(bits: &[u8]) -> u8 {
    bits.iter().fold(0, |value, bit| (value << 1) | (bit & 1))
}

#[test]
fn text_roundtrips_ascii_accents_cjk_and_surrogate_pairs_in_both_directions() {
    for text in ["Hello", "café", "你好", "héllo 你好 😀", "👩‍💻"] {
        let mt = encode_sms_deliver("5551234", text, 42).unwrap();
        let decoded_mt = decode_mt_sms(&mt).unwrap();
        assert_eq!(decoded_mt.text, text);
        assert_eq!(decoded_mt.message_id, 42);
        let mo = encode_mo_sms_submit("5551234", text, 42).unwrap();
        let decoded_mo = decode_mo_sms(&mo).unwrap();
        assert_eq!(decoded_mo.text, text);
        assert_eq!(decoded_mo.destination_number, "5551234");
    }
}

#[test]
fn unicode_user_data_matches_utf16_wire_vector() {
    let mut payload = Vec::new();
    encode_bearer_data(
        &mut payload,
        &UserData::Unicode("😀".into()),
        1,
        MESSAGE_TYPE_DELIVER,
    )
    .unwrap();
    // C.S0015-B §4.5.2: MSG_ENCODING=4, NUM_FIELDS=2, CHARi=D83D DE00.
    assert_eq!(
        &payload[7..],
        &[0x01, 0x06, 0x20, 0x16, 0xc1, 0xee, 0xf0, 0x00]
    );
    assert_eq!(
        decode_user_data(
            msg_encoding::UNICODE,
            None,
            2,
            Bitstream::new_bytes(&[0xd8, 0x3d, 0xde, 0x00]).bits()
        ),
        "😀"
    );
}

#[test]
fn unicode_field_count_uses_code_units_instead_of_utf8_bytes() {
    let text = "界".repeat(90);
    assert!(text.len() > usize::from(u8::MAX));
    let bytes = encode_sms_deliver("1234", &text, 1).unwrap();
    assert_eq!(decode_mt_sms(&bytes).unwrap().text, text);
}

#[test]
fn malformed_utf16_replaces_unpaired_surrogates_without_losing_adjacent_text() {
    let bits = Bitstream::new_bytes(&[0xd8, 0x3d, 0x00, 0x41, 0xde, 0x00]);
    assert_eq!(
        decode_user_data(msg_encoding::UNICODE, None, 3, bits.bits()),
        "�A�"
    );
}

#[test]
fn explicit_ascii_rejects_non_ascii_instead_of_masking_bytes() {
    assert_eq!(
        encode_sms_deliver_typed("1234", TELESERVICE_WMT, &UserData::Ascii7("你好".into()), 1),
        Err(SmsEncodeError::NonAsciiText)
    );
}

#[test]
fn oversized_fields_parameters_and_transport_are_rejected() {
    for data in [
        UserData::Ascii7("a".repeat(256)),
        UserData::Unicode("界".repeat(256)),
        UserData::Octet(vec![0; 256]),
        UserData::Unicode("界".repeat(127)),
        UserData::Octet(vec![0; 248]),
    ] {
        assert!(matches!(
            encode_sms_deliver_typed("1234", TELESERVICE_WMT, &data, 1),
            Err(SmsEncodeError::TooLong { .. })
        ));
    }
    assert!(matches!(
        encode_sms_deliver(&"1".repeat(256), "a", 1),
        Err(SmsEncodeError::TooLong { .. })
    ));
    assert!(matches!(
        encode_sms_deliver(&"a".repeat(254), "a", 1),
        Err(SmsEncodeError::TooLong { .. })
    ));
    assert!(matches!(
        encode_sms_deliver("1234", &"a".repeat(256), 1),
        Err(SmsEncodeError::TooLong { .. })
    ));
    assert!(matches!(
        encode_mo_sms_submit("1234", &"a".repeat(256), 1),
        Err(SmsEncodeError::TooLong { .. })
    ));
}

#[test]
fn maximum_transport_payload_roundtrips_without_length_wrap() {
    let text = "界".repeat(116);
    let bytes = encode_sms_deliver("1234", &text, 1).unwrap();
    assert_eq!(bytes.len(), MAX_SMS_TRANSPORT_BYTES);
    assert_eq!(decode_mt_sms(&bytes).unwrap().text, text);
    assert!(matches!(
        encode_sms_deliver("1234", &"界".repeat(117), 1),
        Err(SmsEncodeError::TooLong {
            field: "transport payload",
            ..
        })
    ));
    assert!(matches!(
        encode_mo_sms_submit("1234", &text, 1),
        Err(SmsEncodeError::TooLong {
            field: "transport payload",
            ..
        })
    ));
    let octets = vec![0x80; 232];
    let bytes =
        encode_sms_deliver_typed("1234", TELESERVICE_WAP, &UserData::Octet(octets.clone()), 1)
            .unwrap();
    assert_eq!(bytes.len(), MAX_SMS_TRANSPORT_BYTES);
    assert_eq!(decode_mt_sms(&bytes).unwrap().user_data, octets);
    assert!(matches!(
        encode_sms_deliver_typed("1234", TELESERVICE_WAP, &UserData::Octet(vec![0; 233]), 1),
        Err(SmsEncodeError::TooLong {
            field: "transport payload",
            ..
        })
    ));
    let text = "a".repeat(255);
    let bytes = encode_sms_deliver("1234", &text, 1).unwrap();
    assert_eq!(decode_mt_sms(&bytes).unwrap().text, text);
}

#[test]
fn test_encode_sms_deliver_basic() {
    let bytes = encode_sms_deliver("5551234", "Hello", 1).unwrap();
    assert_eq!(bytes[0], 0x00); // MSG_TYPE = point-to-point
    assert_eq!(bytes[1], 0x00); // Teleservice ID tag
    assert_eq!(bytes[2], 0x02); // Teleservice ID len
    assert_eq!(bytes[3], 0x10); // WMT high
    assert_eq!(bytes[4], 0x02); // WMT low
    assert_eq!(bytes[5], 0x02); // Originating Address tag
    assert!(bytes.iter().any(|&b| b == 0x08));
}

#[test]
fn test_encode_sms_deliver_preserves_dtmf_originating_address() {
    let bytes = encode_sms_deliver("5551234", "Hello", 1).unwrap();
    let decoded = decode_mt_sms(&bytes).expect("encoded SMS should decode");
    assert_eq!(decoded.originating_number, "5551234");
}

#[test]
fn test_encode_sms_deliver_preserves_ascii_originating_address() {
    let bytes = encode_sms_deliver("1xBTS", "Hello", 1).unwrap();
    let decoded = decode_mt_sms(&bytes).expect("encoded SMS should decode");
    assert_eq!(decoded.originating_number, "1xBTS");
}

#[test]
fn test_encode_sms_deliver_wap_push_octet() {
    // Synthetic WAP Push PDU with binary bytes that aren't valid 7-bit
    // ASCII — picks up any accidental 7-bit truncation in the encoder.
    let pdu: Vec<u8> = vec![0x01, 0x06, 0x03, 0xAE, 0x84, 0xB4, 0x86, 0xC3, 0x95];
    let bytes = encode_sms_deliver_typed("1234", TELESERVICE_WAP, &UserData::Octet(pdu.clone()), 7)
        .unwrap();

    // Teleservice ID is the first TLV after the transport MSG_TYPE.
    assert_eq!(bytes[0], 0x00, "MSG_TYPE should be point-to-point");
    assert_eq!(bytes[1], 0x00, "Teleservice tag");
    assert_eq!(bytes[2], 0x02, "Teleservice len");
    assert_eq!(bytes[3], 0x10, "Teleservice high (0x1004)");
    assert_eq!(bytes[4], 0x04, "Teleservice low (0x1004)");

    let bd_pos = bytes
        .iter()
        .position(|&b| b == 0x08)
        .expect("bearer data tag must be present");
    let bd_len = bytes[bd_pos + 1] as usize;
    let bearer = &bytes[bd_pos + 2..bd_pos + 2 + bd_len];

    let mut bp = 0;
    let mut ud_value: Option<&[u8]> = None;
    while bp + 2 <= bearer.len() {
        let st = bearer[bp];
        let sl = bearer[bp + 1] as usize;
        bp += 2;
        if bp + sl > bearer.len() {
            break;
        }
        if st == 0x01 {
            ud_value = Some(&bearer[bp..bp + sl]);
            break;
        }
        bp += sl;
    }
    let ud = ud_value.expect("User Data subparameter must be present");

    // MSG_ENCODING(5) + NUM_FIELDS(8) + octets. Read bits-precisely.
    let bs = Bitstream::new_bytes(ud);
    let bits = bs.bits();
    assert!(bits.len() >= 13 + 8 * pdu.len());
    assert_eq!(bits_to_u8(&bits[0..5]), 0x00, "MSG_ENCODING octet");
    assert_eq!(bits_to_u8(&bits[5..13]) as usize, pdu.len(), "NUM_FIELDS");
    for (i, expected) in pdu.iter().enumerate() {
        let off = 13 + i * 8;
        assert_eq!(
            bits_to_u8(&bits[off..off + 8]),
            *expected,
            "octet {i} should round-trip"
        );
    }

    let decoded = decode_mt_sms(&bytes).expect("encoded SMS should decode");
    assert_eq!(decoded.teleservice_id, TELESERVICE_WAP);
    assert!(
        decoded.text.is_empty(),
        "octet encoding should not produce text"
    );
    assert_eq!(decoded.user_data, pdu);
}

#[test]
fn mt_sms_data_burst_sdu_roundtrips_non_byte_aligned_text() {
    for expected in ["test", "test1", "test2", "café", "你好", "😀"] {
        let fields = encode_sms_deliver("5551234", expected, 1).unwrap();
        let dbm = crate::lac::paging_messages::ForwardDataBurstMessage {
            msg_number: 1,
            burst_type: 3,
            num_msgs: 1,
            fields,
        };
        let packed = dbm.to_sdu().to_packed_bytes();
        let mut bs = Bitstream::new_bytes(&packed);
        let decoded_dbm = crate::lac::paging_messages::ForwardDataBurstMessage::from_sdu(&mut bs)
            .expect("packed DBM SDU should decode");
        let decoded = decode_mt_sms(&decoded_dbm.fields).expect("SMS should decode");
        assert_eq!(decoded.text, expected);
    }
}

#[test]
fn test_bitstream_to_packed_bytes() {
    let mut bs = Bitstream::new();
    bs.write_u8(0xA5, 8);
    let packed = bitstream_to_packed_bytes(&bs);
    assert_eq!(packed, vec![0xA5]);
}

fn gsm7_pack_ascii(text: &str) -> Vec<u8> {
    let mut out = vec![0u8; (text.len() * 7).div_ceil(8)];
    for (septet_index, b) in text.bytes().enumerate() {
        let septet = b & 0x7F;
        for bit in 0..7 {
            if ((septet >> bit) & 1) != 0 {
                let absolute = septet_index * 7 + bit;
                out[absolute / 8] |= 1 << (absolute % 8);
            }
        }
    }
    out
}

fn append_dtmf_address_param(payload: &mut Vec<u8>, tag: u8, digits: &str) {
    let mut addr_bs = Bitstream::new();
    addr_bs.write_u8(0, 1); // DIGIT_MODE=0
    addr_bs.write_u8(0, 1); // NUMBER_MODE=0
    addr_bs.write_u8(digits.len() as u8, 8);
    for ch in digits.chars() {
        let dtmf = char_to_dtmf(ch).expect("test address should be DTMF");
        addr_bs.write_u8(dtmf, 4);
    }
    let rem = addr_bs.len() % 8;
    if rem != 0 {
        addr_bs.write_u8(0, 8 - rem);
    }

    let addr_bytes = bitstream_to_packed_bytes(&addr_bs);
    payload.push(tag);
    payload.push(addr_bytes.len() as u8);
    payload.extend_from_slice(&addr_bytes);
}

fn append_submit_message_identifier(bearer: &mut Vec<u8>, message_id: u16) {
    bearer.push(0x00);
    bearer.push(0x03);
    let mut id_bs = Bitstream::new();
    id_bs.write_u8(0x02, 4); // MESSAGE_TYPE = Submit
    id_bs.write_u32(message_id as u32, 16);
    id_bs.write_u8(0, 1); // HEADER_IND
    id_bs.write_u8(0, 3); // RESERVED
    bearer.extend_from_slice(&bitstream_to_packed_bytes(&id_bs));
}

#[test]
fn test_decode_gsm7_user_data_hi() {
    let gsm7 = gsm7_pack_ascii("Hi");
    assert_eq!(gsm7, vec![0xC8, 0x34]);

    let mut char_bits = Bitstream::new();
    for b in gsm7 {
        char_bits.write_u8(b, 8);
    }
    assert_eq!(decode_user_data(0x09, None, 2, char_bits.bits()), "Hi");
}

#[test]
fn test_decode_gsm_dcs_user_data_with_optional_message_type() {
    let mut ud_bs = Bitstream::new();
    ud_bs.write_u8(0x0A, 5); // MSG_ENCODING = GSM Data-Coding-Scheme
    ud_bs.write_u8(0x00, 8); // DCS = GSM 7-bit default alphabet
    ud_bs.write_u8(2, 8); // NUM_FIELDS
    for b in gsm7_pack_ascii("Hi") {
        ud_bs.write_u8(b, 8);
    }
    let rem = ud_bs.len() % 8;
    if rem != 0 {
        ud_bs.write_u8(0, 8 - rem);
    }

    let sub_value = bitstream_to_packed_bytes(&ud_bs);
    let (text, octets) = decode_user_data_subparameter(&sub_value);
    assert_eq!(text, "Hi");
    assert!(
        octets.is_empty(),
        "ASCII encoding should not emit octet payload"
    );
}

#[test]
fn test_decode_mo_sms_gsm7_submit_from_handset_payload() {
    let mut payload = Vec::new();
    payload.push(0x00); // Transport Layer MSG_TYPE = point-to-point
    payload.extend_from_slice(&[0x00, 0x02, 0x10, 0x02]); // Teleservice 0x1002
    append_dtmf_address_param(&mut payload, 0x04, "5551234");
    payload.extend_from_slice(&[0x06, 0x01, 0x00]); // Bearer Reply Option

    let mut bearer = Vec::new();
    append_submit_message_identifier(&mut bearer, 6);

    let mut ud_bs = Bitstream::new();
    ud_bs.write_u8(0x09, 5); // MSG_ENCODING = GSM 7-bit default alphabet
    ud_bs.write_u8(2, 8); // NUM_FIELDS
    for b in gsm7_pack_ascii("Hi") {
        ud_bs.write_u8(b, 8);
    }
    let rem = ud_bs.len() % 8;
    if rem != 0 {
        ud_bs.write_u8(0, 8 - rem);
    }
    let ud_bytes = bitstream_to_packed_bytes(&ud_bs);
    bearer.push(0x01);
    bearer.push(ud_bytes.len() as u8);
    bearer.extend_from_slice(&ud_bytes);

    payload.push(0x08);
    payload.push(bearer.len() as u8);
    payload.extend_from_slice(&bearer);

    // The live log reported an SMS Data Burst CHARi payload_len of 28.
    assert_eq!(payload.len(), 28);

    let decoded = decode_mo_sms(&payload).expect("should decode");
    assert_eq!(decoded.teleservice_id, 0x1002);
    assert_eq!(decoded.destination_number, "5551234");
    assert_eq!(decoded.message_type, 2);
    assert_eq!(decoded.message_id, 6);
    assert_eq!(decoded.text, "Hi");
    assert_eq!(decoded.reply_seq, Some(0));
}

#[test]
fn test_decode_mo_sms_synthetic() {
    let mut payload = Vec::new();

    // Transport Layer MSG_TYPE = point-to-point
    payload.push(0x00);

    // Teleservice ID (tag=0x00, len=2, value=0x1002)
    payload.push(0x00);
    payload.push(0x02);
    payload.push(0x10);
    payload.push(0x02);

    // Destination Address (tag=0x04)
    // DIGIT_MODE=0, NUMBER_MODE=0, NUM_FIELDS=7, then 7 DTMF digits for "5559876"
    let mut addr_bs = Bitstream::new();
    addr_bs.write_u8(0, 1); // DIGIT_MODE=0
    addr_bs.write_u8(0, 1); // NUMBER_MODE=0
    addr_bs.write_u8(7, 8); // NUM_FIELDS=7
    for &d in &[5u8, 5, 5, 9, 8, 7, 6] {
        let dtmf = if d == 0 { 10 } else { d };
        addr_bs.write_u8(dtmf, 4);
    }
    let rem = addr_bs.len() % 8;
    if rem != 0 {
        addr_bs.write_u8(0, 8 - rem);
    }
    let addr_bytes = bitstream_to_packed_bytes(&addr_bs);
    payload.push(0x04);
    payload.push(addr_bytes.len() as u8);
    payload.extend_from_slice(&addr_bytes);

    // Bearer Reply Option (tag=0x06, len=1, REPLY_SEQ=0)
    payload.extend_from_slice(&[0x06, 0x01, 0x00]);

    // Bearer Data (tag=0x08)
    let mut bearer = Vec::new();

    // Message Identifier sub-parameter (tag=0x00, len=3)
    bearer.push(0x00);
    bearer.push(0x03);
    let mut id_bs = Bitstream::new();
    id_bs.write_u8(0x02, 4); // MESSAGE_TYPE = Submit (2)
    id_bs.write_u32(42, 16); // MESSAGE_ID = 42
    id_bs.write_u8(0, 1); // HEADER_IND
    id_bs.write_u8(0, 3); // reserved
    bearer.extend_from_slice(&bitstream_to_packed_bytes(&id_bs));

    // User Data sub-parameter (tag=0x01)
    let text = "Hi";
    let mut ud_bs = Bitstream::new();
    ud_bs.write_u8(0x02, 5); // MSG_ENCODING = 7-bit ASCII
    ud_bs.write_u8(text.len() as u8, 8);
    for &b in text.as_bytes() {
        ud_bs.write_u8(b & 0x7F, 7);
    }
    let rem = ud_bs.len() % 8;
    if rem != 0 {
        ud_bs.write_u8(0, 8 - rem);
    }
    let ud_bytes = bitstream_to_packed_bytes(&ud_bs);
    bearer.push(0x01);
    bearer.push(ud_bytes.len() as u8);
    bearer.extend_from_slice(&ud_bytes);

    payload.push(0x08); // Bearer Data tag
    payload.push(bearer.len() as u8);
    payload.extend_from_slice(&bearer);

    let decoded = decode_mo_sms(&payload).expect("should decode");
    assert_eq!(decoded.teleservice_id, 0x1002);
    assert_eq!(decoded.destination_number, "5559876");
    assert_eq!(decoded.message_type, 2);
    assert_eq!(decoded.message_id, 42);
    assert_eq!(decoded.text, "Hi");
    assert_eq!(decoded.reply_seq, Some(MO_REPLY_SEQUENCE));
}

#[test]
fn test_decode_mo_sms_roundtrip_from_deliver() {
    let bytes = encode_sms_deliver("5551234", "Test", 7).unwrap();
    let decoded = decode_mo_sms(&bytes).expect("should decode");
    assert_eq!(decoded.teleservice_id, 0x1002);
    assert_eq!(decoded.destination_number, "");
    assert_eq!(decoded.message_type, 1); // Deliver
    assert_eq!(decoded.message_id, 7);
    assert_eq!(decoded.text, "Test");
}

#[test]
fn test_encode_mo_sms_submit_roundtrips() {
    let bytes = encode_mo_sms_submit("5559876", "Hi", 42).unwrap();
    let decoded = decode_mo_sms(&bytes).expect("should decode");
    assert_eq!(decoded.teleservice_id, 0x1002);
    assert_eq!(decoded.destination_number, "5559876");
    assert_eq!(decoded.message_type, 2);
    assert_eq!(decoded.message_id, 42);
    assert_eq!(decoded.text, "Hi");
}
