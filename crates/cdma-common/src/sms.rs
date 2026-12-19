//! C.S0015-B transport and bearer-data codecs.
pub mod bearer;
mod error;
pub mod segment;
pub mod text;
pub mod transport;
pub mod udh;
pub mod wdp;
mod wire;
pub use bearer::{BearerData, MessageType};
pub use error::SmsCodecError;
pub use text::decode_user_data;
pub use text::{EncodedUserData, MsgEncoding, msg_encoding};
pub use transport::{PointToPoint, SmsAddress, TransportMessage};

/// C.R1001 teleservice identifiers.
pub const TELESERVICE_CMT91: u16 = 0x1000;
pub const TELESERVICE_WPT: u16 = 0x1001;
pub const TELESERVICE_WMT: u16 = 0x1002;
pub const TELESERVICE_VMN: u16 = 0x1003;
pub const TELESERVICE_WAP: u16 = 0x1004;
pub const TELESERVICE_WEMT: u16 = 0x1005;
pub const TELESERVICE_SCPT: u16 = 0x1006;
pub const TELESERVICE_CATPT: u16 = 0x1007;

/// The largest count Number of Messages holds, two BCD digits (C.S0015-B 4.5.12).
pub const MAX_VMN_MESSAGE_COUNT: u8 = 99;
/// A.S0001 ADDS User Part reserves one octet for BURST_TYPE.
pub const MAX_SMS_TRANSPORT_BYTES: usize = transport::MAX_TRANSPORT_MESSAGE_OCTETS;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SmsEncodeError {
    #[error("SMS {field} is too long ({length}, maximum {maximum})")]
    TooLong {
        field: &'static str,
        length: usize,
        maximum: usize,
    },
    #[error("SMS ASCII encoding requires ASCII text")]
    NonAsciiText,
    #[error("SMS address requires ASCII characters")]
    NonAsciiAddress,
    #[error(transparent)]
    Codec(SmsCodecError),
}
impl From<SmsCodecError> for SmsEncodeError {
    fn from(error: SmsCodecError) -> Self {
        match error {
            SmsCodecError::FieldTooLong { field, actual, max } => Self::TooLong {
                field,
                length: actual,
                maximum: max,
            },
            SmsCodecError::Unencodable {
                encoding: MsgEncoding::Ascii7,
                ..
            } => Self::NonAsciiText,
            error => Self::Codec(error),
        }
    }
}

#[derive(Debug, Clone)]
pub enum UserData {
    Ascii7(String),
    Unicode(String),
    Octet(Vec<u8>),
}
impl UserData {
    pub fn text(text: &str) -> Self {
        if text::fits(MsgEncoding::Ascii7, text) {
            Self::Ascii7(text.to_owned())
        } else {
            Self::Unicode(text.to_owned())
        }
    }
    fn encode(&self) -> Result<EncodedUserData, SmsCodecError> {
        match self {
            Self::Ascii7(text) => text::encode_text(MsgEncoding::Ascii7, text),
            Self::Unicode(text) => text::encode_text(MsgEncoding::Unicode, text),
            Self::Octet(bytes) => EncodedUserData::octets(bytes),
        }
    }
}

pub fn encode_sms_deliver(
    number: &str,
    text: &str,
    message_id: u16,
) -> Result<Vec<u8>, SmsEncodeError> {
    encode_sms_deliver_typed(number, TELESERVICE_WMT, &UserData::text(text), message_id)
}
pub fn encode_sms_deliver_typed(
    number: &str,
    teleservice_id: u16,
    data: &UserData,
    message_id: u16,
) -> Result<Vec<u8>, SmsEncodeError> {
    encode_point_to_point(
        number,
        teleservice_id,
        data,
        message_id,
        MessageType::Deliver,
        None,
    )
}
/// Encodes an SMS Deliver for the VMN teleservice with Number of Messages
/// and optional text. A count above 99 is sent as 99.
pub fn encode_vmn_deliver(
    originating_number: &str,
    message_count: u8,
    text: Option<&str>,
    message_id: u16,
) -> Result<Vec<u8>, SmsEncodeError> {
    let bearer = BearerData {
        message_type: Some(MessageType::Deliver),
        message_id,
        user_data: text
            .filter(|text| !text.is_empty())
            .map(|text| UserData::text(text).encode())
            .transpose()?,
        number_of_messages: Some(message_count.min(MAX_VMN_MESSAGE_COUNT)),
        ..Default::default()
    };
    let message = PointToPoint {
        teleservice_id: TELESERVICE_VMN,
        originating: Some(SmsAddress::new(originating_number)?),
        bearer_data: Some(bearer.encode()?),
        ..Default::default()
    };
    Ok(TransportMessage::PointToPoint(message).encode()?)
}

/// Text for a User Data subparameter, in the narrowest encoding that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserText {
    /// MSG_ENCODING 7-bit ASCII. NUM_FIELDS is the character count.
    Ascii7(String),
    /// MSG_ENCODING Unicode (UTF-16). NUM_FIELDS is the count of 16-bit units.
    Unicode(String),
}

impl UserText {
    pub fn for_text(text: &str) -> Self {
        if text.is_ascii() {
            Self::Ascii7(text.to_string())
        } else {
            Self::Unicode(text.to_string())
        }
    }
}

/// User Data subparameter value: MSG_ENCODING(5) NUM_FIELDS(8) CHARi, padded
/// to an octet (C.S0015-B §4.5.2). NUM_FIELDS is 8 bits, so text past 255
/// characters or code units is cut there.
pub fn encode_user_text(text: &UserText) -> Vec<u8> {
    let mut ud = crate::bits::Bitstream::new();
    match text {
        UserText::Ascii7(s) => {
            let chars: Vec<u8> = s.bytes().take(usize::from(u8::MAX)).collect();
            ud.write_u8(msg_encoding::ASCII_7BIT, 5);
            ud.write_u8(chars.len() as u8, 8);
            for b in chars {
                ud.write_u8(b & 0x7F, 7);
            }
        }
        UserText::Unicode(s) => {
            let units: Vec<u16> = s.encode_utf16().take(usize::from(u8::MAX)).collect();
            ud.write_u8(msg_encoding::UNICODE, 5);
            ud.write_u8(units.len() as u8, 8);
            for unit in units {
                ud.write_u32(u32::from(unit), 16);
            }
        }
    }
    ud.to_packed_bytes()
}

/// The text of a User Data subparameter value, empty when it does not decode.
pub(crate) fn decode_user_data_subparameter(data: &[u8]) -> String {
    EncodedUserData::decode(data)
        .map(|data| data.text())
        .unwrap_or_default()
}

pub fn encode_mo_sms_submit(
    number: &str,
    text: &str,
    message_id: u16,
) -> Result<Vec<u8>, SmsEncodeError> {
    encode_point_to_point(
        number,
        TELESERVICE_WMT,
        &UserData::text(text),
        message_id,
        MessageType::Submit,
        Some(0),
    )
}
pub fn encode_mo_sms_submit_typed(
    number: &str,
    teleservice_id: u16,
    data: &UserData,
    message_id: u16,
) -> Result<Vec<u8>, SmsEncodeError> {
    encode_point_to_point(
        number,
        teleservice_id,
        data,
        message_id,
        MessageType::Submit,
        None,
    )
}
fn encode_point_to_point(
    number: &str,
    teleservice_id: u16,
    data: &UserData,
    message_id: u16,
    message_type: MessageType,
    bearer_reply_seq: Option<u8>,
) -> Result<Vec<u8>, SmsEncodeError> {
    let address = SmsAddress::new(number)?;
    let bearer = BearerData {
        message_type: Some(message_type),
        message_id,
        user_data: Some(data.encode()?),
        ..Default::default()
    };
    let mut message = PointToPoint {
        teleservice_id,
        bearer_data: Some(bearer.encode()?),
        bearer_reply_seq,
        ..Default::default()
    };
    if message_type == MessageType::Submit {
        message.destination = Some(address);
    } else {
        message.originating = Some(address);
    }
    Ok(TransportMessage::PointToPoint(message).encode()?)
}
pub fn encode_sms_cause_code(reply_seq: u8, error_class: u8) -> Vec<u8> {
    encode_sms_cause_code_with_cause(reply_seq, error_class, None)
}
pub fn encode_sms_cause_code_with_cause(
    reply_seq: u8,
    error_class: u8,
    cause_code: Option<u8>,
) -> Vec<u8> {
    let class = error_class & 3;
    let mut result = vec![
        2,
        7,
        if class == 0 { 1 } else { 2 },
        (reply_seq & 63) << 2 | class,
    ];
    if class != 0 {
        result.push(cause_code.unwrap_or(0));
    }
    result
}

#[derive(Debug, Clone)]
pub struct DecodedMoSms {
    pub teleservice_id: u16,
    pub destination_number: String,
    pub message_type: u8,
    pub message_id: u16,
    pub text: String,
    pub user_data: Vec<u8>,
    pub raw_bearer_data: Vec<u8>,
    pub reply_seq: Option<u8>,
    pub bearer: BearerData,
    pub header: Option<udh::UserDataHeader>,
    pub msg_encoding: Option<MsgEncoding>,
}
#[derive(Debug, Clone)]
pub struct DecodedMtSms {
    pub tl_msg_type: u8,
    pub teleservice_id: u16,
    pub originating_number: String,
    pub message_type: u8,
    pub message_id: u16,
    pub text: String,
    pub user_data: Vec<u8>,
    pub reply_seq: Option<u8>,
    pub error_class: Option<u8>,
    pub bearer: BearerData,
    pub header: Option<udh::UserDataHeader>,
    pub msg_encoding: Option<MsgEncoding>,
    /// For broadcast messages: SERVICE_CATEGORY (C.S0015-B §3.4.3.2).
    pub service_category: Option<u16>,
    pub cmas: Option<crate::cmas::CmasMessage>,
    /// Number of Messages for a VMN (C.S0015-B 4.5.12).
    pub message_count: Option<u8>,
}
fn decode_body(
    bearer: &BearerData,
) -> Result<(Option<udh::UserDataHeader>, String, Vec<u8>), SmsCodecError> {
    let Some(data) = &bearer.user_data else {
        return Ok((None, String::new(), Vec::new()));
    };
    let (header, text) = text::decode_text(data, bearer.header_ind)?;
    let octets = if data.encoding.is_text() {
        Vec::new()
    } else {
        data.chari.clone()
    };
    Ok((header, text, octets))
}
pub fn decode_mo_sms(data: &[u8]) -> Option<DecodedMoSms> {
    let TransportMessage::PointToPoint(message) = TransportMessage::decode(data).ok()? else {
        return None;
    };
    let raw_bearer_data = message.bearer_data.unwrap_or_default();
    let bearer = BearerData::decode(&raw_bearer_data).ok()?;
    let (header, text, user_data) = decode_body(&bearer).ok()?;
    Some(DecodedMoSms {
        teleservice_id: message.teleservice_id,
        destination_number: message
            .destination
            .map(|address| address.digits)
            .unwrap_or_default(),
        message_type: bearer.message_type.map(|kind| kind as u8).unwrap_or(0),
        message_id: bearer.message_id,
        text,
        user_data,
        raw_bearer_data,
        reply_seq: message.bearer_reply_seq,
        header,
        msg_encoding: bearer.user_data.as_ref().map(|data| data.encoding),
        bearer,
    })
}
pub fn decode_mt_sms(data: &[u8]) -> Option<DecodedMtSms> {
    match TransportMessage::decode(data).ok()? {
        TransportMessage::PointToPoint(message) => {
            let bearer = BearerData::decode(&message.bearer_data.unwrap_or_default()).ok()?;
            let (header, text, user_data) = decode_body(&bearer).ok()?;
            Some(DecodedMtSms {
                tl_msg_type: 0,
                teleservice_id: message.teleservice_id,
                originating_number: message
                    .originating
                    .map(|address| address.digits)
                    .unwrap_or_default(),
                message_type: bearer.message_type.map(|kind| kind as u8).unwrap_or(0),
                message_id: bearer.message_id,
                text,
                user_data,
                reply_seq: message.bearer_reply_seq,
                error_class: None,
                header,
                msg_encoding: bearer.user_data.as_ref().map(|data| data.encoding),
                service_category: None,
                cmas: None,
                message_count: bearer.number_of_messages,
                bearer,
            })
        }
        TransportMessage::Acknowledge {
            reply_seq,
            error_class,
            ..
        } => Some(DecodedMtSms {
            tl_msg_type: 2,
            teleservice_id: 0,
            originating_number: String::new(),
            message_type: 0,
            message_id: 0,
            text: String::new(),
            user_data: Vec::new(),
            reply_seq: Some(reply_seq),
            error_class: Some(error_class),
            bearer: BearerData::default(),
            header: None,
            msg_encoding: None,
            service_category: None,
            cmas: None,
            message_count: None,
        }),
        TransportMessage::Broadcast { .. } => decode_mt_broadcast(data),
    }
}

fn decode_mt_broadcast(data: &[u8]) -> Option<DecodedMtSms> {
    let message = crate::sms_broadcast::SmsBroadcastMessage::decode(data).ok()?;
    let bearer = crate::sms_broadcast::BroadcastBearerData::decode(&message.bearer_data);
    let cmas = crate::sms_broadcast::service_category::is_cmas(message.service_category)
        .then_some(bearer.user_octets.as_ref())
        .flatten()
        .and_then(|octets| crate::cmas::CmasMessage::decode(octets).ok());
    Some(DecodedMtSms {
        tl_msg_type: crate::sms_broadcast::SMS_MSG_TYPE_BROADCAST,
        teleservice_id: 0,
        originating_number: String::new(),
        message_type: MessageType::Deliver as u8,
        message_id: bearer.message_id,
        text: cmas.as_ref().map_or(bearer.text, |cmas| cmas.text.clone()),
        user_data: Vec::new(),
        reply_seq: None,
        error_class: None,
        bearer: BearerData::default(),
        header: None,
        msg_encoding: None,
        service_category: Some(message.service_category),
        cmas,
        message_count: None,
    })
}
#[cfg(test)]
mod codec_tests;

#[cfg(test)]
mod legacy_tests;
