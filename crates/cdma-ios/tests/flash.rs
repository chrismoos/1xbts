use cdma_ios::typed::{MsInformationRecord, MsInformationRecords, Tag, a1_frame_message_type};
use cdma_ios::{FlashWithInformationAckMessage, FlashWithInformationMessage, MessageType};

const CALL_WAITING_RECORDS: [u8; 18] = [
    0x05, 0x02, 0x02, 0x40, 0x03, 0x09, 0x02, 0x66, 0xA6, 0xA6, 0xA6, 0x26, 0x46, 0x66, 0x80, 0x15,
    0x01, 0x80,
];

fn records(raw: &[u8]) -> MsInformationRecords {
    let mut list = Vec::new();
    let mut rest = raw;
    while let [record_type, len, tail @ ..] = rest {
        let (content, next) = tail.split_at(*len as usize);
        list.push(MsInformationRecord {
            record_type: *record_type,
            content: content.to_vec(),
        });
        rest = next;
    }
    MsInformationRecords { records: list }
}

#[test]
fn keypad_flash_from_the_bs_round_trips() {
    let wire = [
        0x01, 0x00, 0x0E, 0x03, 0x00, 0x10, 0x15, 0x09, 0x03, 0x07, 0x35, 0x35, 0x35, 0x31, 0x32,
        0x33, 0x34,
    ];
    let message = FlashWithInformationMessage {
        ms_information_records: Some(records(&[
            0x03, 0x07, 0x35, 0x35, 0x35, 0x31, 0x32, 0x33, 0x34,
        ])),
        ..Default::default()
    };
    assert_eq!(message.encode().unwrap(), wire);
    assert_eq!(FlashWithInformationMessage::decode(&wire).unwrap(), message);
    assert_eq!(
        a1_frame_message_type(&wire).unwrap(),
        MessageType::FlashWithInformation
    );
}

#[test]
fn bare_flash_round_trips() {
    let wire = [0x01, 0x00, 0x03, 0x03, 0x00, 0x10];
    assert_eq!(
        FlashWithInformationMessage::default().encode().unwrap(),
        wire
    );
    assert_eq!(
        FlashWithInformationMessage::decode(&wire).unwrap(),
        FlashWithInformationMessage::default()
    );
}

#[test]
fn call_waiting_flash_with_tag_round_trips() {
    let mut wire = vec![
        0x01, 0x00, 0x1C, 0x03, 0x00, 0x10, 0x33, 0x00, 0x00, 0x00, 0x07, 0x15, 0x12,
    ];
    wire.extend_from_slice(&CALL_WAITING_RECORDS);
    let message = FlashWithInformationMessage {
        tag: Some(Tag(7)),
        ms_information_records: Some(records(&CALL_WAITING_RECORDS)),
        ..Default::default()
    };
    assert_eq!(message.encode().unwrap(), wire);
    assert_eq!(FlashWithInformationMessage::decode(&wire).unwrap(), message);
}

#[test]
fn flash_ack_round_trips() {
    let wire = [
        0x01, 0x00, 0x08, 0x03, 0x00, 0x50, 0x33, 0x00, 0x00, 0x00, 0x07,
    ];
    let message = FlashWithInformationAckMessage {
        tag: Tag(7),
        service_option_connection_identifier: None,
    };
    assert_eq!(message.encode().unwrap(), wire);
    assert_eq!(
        FlashWithInformationAckMessage::decode(&wire).unwrap(),
        message
    );
    assert_eq!(
        a1_frame_message_type(&wire).unwrap(),
        MessageType::FlashWithInformationAck
    );
}

#[test]
fn legacy_signal_and_special_service_call_indicator_are_skipped() {
    let wire = [
        0x01, 0x00, 0x09, 0x03, 0x00, 0x10, 0x34, 0x07, 0x00, 0x5A, 0x01, 0x01,
    ];
    assert_eq!(
        FlashWithInformationMessage::decode(&wire).unwrap(),
        FlashWithInformationMessage::default()
    );
}
