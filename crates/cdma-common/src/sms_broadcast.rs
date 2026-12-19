//! Broadcast SMS (C.S0015-B §3.4.2.2, §4.3.1.3).
//!
//! A broadcast is a Transport Layer SMS Broadcast Message (`SMS_MSG_TYPE` 0x01)
//! sent in a Data Burst Message with `BURST_TYPE` '000011' on the paging
//! channel. The LAC addresses it with `ADDR_TYPE` '101' and the 5-octet
//! broadcast address of §3.3.1, which a handset compares against the service
//! categories, languages and priority it is configured to receive.

use crate::bits::Bitstream;
use crate::sms::{UserText, decode_user_data_subparameter, encode_user_text};

/// Transport Layer SMS_MSG_TYPE for an SMS Broadcast Message (C.S0015-B §3.4.1).
pub const SMS_MSG_TYPE_BROADCAST: u8 = 0x01;

/// PARAMETER_ID values used by the SMS Broadcast Message (C.S0015-B Table 3.4.3-1).
mod parameter_id {
    pub const SERVICE_CATEGORY: u8 = 0x01;
    pub const BEARER_DATA: u8 = 0x08;
}

/// SUBPARAMETER_ID values used in broadcast bearer data (C.S0015-B Table 4.5-1).
mod subparameter_id {
    pub const MESSAGE_IDENTIFIER: u8 = 0x00;
    pub const USER_DATA: u8 = 0x01;
    pub const MESSAGE_CENTER_TIME_STAMP: u8 = 0x03;
    pub const PRIORITY_INDICATOR: u8 = 0x08;
    pub const LANGUAGE_INDICATOR: u8 = 0x0D;
    pub const CALL_BACK_NUMBER: u8 = 0x0E;
}

/// Service Category PARAMETER_LEN, one 16-bit CATEGORY.
const SERVICE_CATEGORY_LEN: u8 = 2;
/// Message Identifier MESSAGE_TYPE Deliver (C.S0015-B Table 4.5.1-1).
const MESSAGE_TYPE_DELIVER: u8 = 0b0001;
/// Message Identifier SUBPARAM_LEN: MESSAGE_TYPE(4) MESSAGE_ID(16) HEADER_IND(1) RESERVED(3).
const MESSAGE_IDENTIFIER_LEN: u8 = 3;
/// Message Center Time Stamp SUBPARAM_LEN: six BCD octets (C.S0015-B §4.5.4).
const TIME_STAMP_LEN: u8 = 6;
/// Call-Back Number DIGIT_MODE '0': 4-bit DTMF digits (C.S0015-B §4.5.15).
const DTMF_DIGIT_ZERO: u8 = 0b1010;

/// Service categories (C.R1001-G Table 9.3.1-1 and Table 9.3.3-1).
pub mod service_category {
    pub const UNKNOWN: u16 = 0x0000;
    pub const EMERGENCY_BROADCASTS: u16 = 0x0001;
    pub const ADMINISTRATIVE: u16 = 0x0002;
    pub const MAINTENANCE: u16 = 0x0003;
    pub const LOCAL_WEATHER: u16 = 0x0014;
    pub const AREA_TRAFFIC_REPORTS: u16 = 0x0015;
    pub const CMAS_PRESIDENTIAL: u16 = 0x1000;
    pub const CMAS_EXTREME: u16 = 0x1001;
    pub const CMAS_SEVERE: u16 = 0x1002;
    pub const CMAS_AMBER: u16 = 0x1003;
    pub const CMAS_TEST: u16 = 0x1004;

    /// Whether `category` is one of the CMAS alert classes.
    pub fn is_cmas(category: u16) -> bool {
        (CMAS_PRESIDENTIAL..=CMAS_TEST).contains(&category)
    }
}

/// Language Indicator values (C.R1001-G Table 9.2-1).
pub mod language {
    pub const UNKNOWN: u8 = 0;
    pub const ENGLISH: u8 = 1;
    pub const FRENCH: u8 = 2;
    pub const SPANISH: u8 = 3;
    pub const JAPANESE: u8 = 4;
    pub const KOREAN: u8 = 5;
    pub const CHINESE: u8 = 6;
    pub const HEBREW: u8 = 7;
}

/// Priority Indicator values (C.S0015-B Table 4.5.9-1).
pub mod priority {
    pub const NORMAL: u8 = 0b00;
    pub const INTERACTIVE: u8 = 0b01;
    pub const URGENT: u8 = 0b10;
    pub const EMERGENCY: u8 = 0b11;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SmsBroadcastError {
    #[error("broadcast address needs {expected} octets, got {got}")]
    AddressLength { expected: usize, got: usize },
    #[error("broadcast priority {priority} does not fit 2 bits")]
    Priority { priority: u8 },
    #[error("broadcast message_id {message_id} does not fit 6 bits")]
    MessageId { message_id: u8 },
    #[error("SMS_MSG_TYPE 0x{msg_type:02X} is not a broadcast message")]
    NotBroadcast { msg_type: u8 },
    #[error("SMS Broadcast Message has no Service Category")]
    MissingServiceCategory,
    #[error("SMS Broadcast Message parameter 0x{parameter_id:02X} runs past the end")]
    Truncated { parameter_id: u8 },
    #[error("broadcast text needs {octets} octets of bearer data, more than 255")]
    TooLong { octets: usize },
}

/// Broadcast address for `BURST_TYPE` '000011' (C.S0015-B §3.3.1).
///
/// Octet 0 is `PRIORITY` (2 bits) then `MESSAGE_ID` (6 bits), followed by
/// `ZONE_ID`, `SERVICE` (MSB first) and `LANGUAGE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SmsBroadcastAddress {
    pub priority: u8,
    pub message_id: u8,
    pub zone_id: u8,
    pub service: u16,
    pub language: u8,
}

impl SmsBroadcastAddress {
    pub const OCTETS: usize = 5;
    pub const MAX_PRIORITY: u8 = 0b11;
    pub const MAX_MESSAGE_ID: u8 = 0b11_1111;

    pub fn try_new(
        priority: u8,
        message_id: u8,
        zone_id: u8,
        service: u16,
        language: u8,
    ) -> Result<Self, SmsBroadcastError> {
        if priority > Self::MAX_PRIORITY {
            return Err(SmsBroadcastError::Priority { priority });
        }
        if message_id > Self::MAX_MESSAGE_ID {
            return Err(SmsBroadcastError::MessageId { message_id });
        }
        Ok(Self {
            priority,
            message_id,
            zone_id,
            service,
            language,
        })
    }

    pub fn to_octets(&self) -> [u8; Self::OCTETS] {
        let [service_hi, service_lo] = self.service.to_be_bytes();
        [
            (self.priority & Self::MAX_PRIORITY) << 6 | (self.message_id & Self::MAX_MESSAGE_ID),
            self.zone_id,
            service_hi,
            service_lo,
            self.language,
        ]
    }

    pub fn from_octets(octets: &[u8]) -> Result<Self, SmsBroadcastError> {
        let [first, zone_id, service_hi, service_lo, language] =
            <[u8; Self::OCTETS]>::try_from(octets).map_err(|_| {
                SmsBroadcastError::AddressLength {
                    expected: Self::OCTETS,
                    got: octets.len(),
                }
            })?;
        Ok(Self {
            priority: first >> 6,
            message_id: first & Self::MAX_MESSAGE_ID,
            zone_id,
            service: u16::from_be_bytes([service_hi, service_lo]),
            language,
        })
    }
}

/// Message Center Time Stamp fields in UTC, written as BCD (C.S0015-B §4.5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BroadcastTimeStamp {
    /// Last two digits of the year.
    pub year: u8,
    pub month: u8,
    pub day: u8,
    pub hours: u8,
    pub minutes: u8,
    pub seconds: u8,
}

/// User Data with NUM_FIELDS counting octets: MSG_ENCODING(5) NUM_FIELDS(8)
/// then one octet per field, padded to an octet (C.S0015-B §4.5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserOctets {
    pub msg_encoding: u8,
    pub octets: Vec<u8>,
}

impl UserOctets {
    fn encode(&self) -> Vec<u8> {
        let octets = &self.octets[..self.octets.len().min(usize::from(u8::MAX))];
        let mut bs = Bitstream::new();
        bs.write_u8(self.msg_encoding, MSG_ENCODING_BITS);
        bs.write_u8(octets.len() as u8, NUM_FIELDS_BITS);
        for octet in octets {
            bs.write_u8(*octet, 8);
        }
        bs.to_packed_bytes()
    }

    /// Reads NUM_FIELDS octets after the header. `None` when the subparameter
    /// is too short for that, as a text encoding with 7-bit fields usually is.
    fn decode(value: &[u8]) -> Option<Self> {
        let mut bs = Bitstream::new_bytes(value);
        let msg_encoding = bs.read_bits(MSG_ENCODING_BITS).ok()? as u8;
        let num_fields = bs.read_bits(NUM_FIELDS_BITS).ok()? as usize;
        let octets = (0..num_fields)
            .map(|_| bs.read_bits(8).map(|b| b as u8))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        Some(Self {
            msg_encoding,
            octets,
        })
    }
}

const MSG_ENCODING_BITS: usize = 5;
const NUM_FIELDS_BITS: usize = 8;

/// The bearer data of a broadcast Deliver message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadcastBearerData {
    pub message_id: u16,
    pub text: String,
    /// When set, User Data holds these octets instead of `text`.
    pub user_octets: Option<UserOctets>,
    pub priority: Option<u8>,
    pub language: Option<u8>,
    pub time_stamp: Option<BroadcastTimeStamp>,
    /// Digits only. Other characters are dropped when encoding.
    pub call_back_number: Option<String>,
}

impl BroadcastBearerData {
    pub fn new(message_id: u16, text: impl Into<String>) -> Self {
        Self {
            message_id,
            text: text.into(),
            user_octets: None,
            priority: None,
            language: None,
            time_stamp: None,
            call_back_number: None,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        push_subparameter(
            &mut out,
            subparameter_id::MESSAGE_IDENTIFIER,
            &message_identifier(self.message_id),
        );
        let user_data = match &self.user_octets {
            Some(octets) => octets.encode(),
            None => encode_user_text(&UserText::for_text(&self.text)),
        };
        push_subparameter(&mut out, subparameter_id::USER_DATA, &user_data);
        if let Some(time_stamp) = self.time_stamp {
            push_subparameter(
                &mut out,
                subparameter_id::MESSAGE_CENTER_TIME_STAMP,
                &encode_time_stamp(time_stamp),
            );
        }
        if let Some(priority) = self.priority {
            push_subparameter(
                &mut out,
                subparameter_id::PRIORITY_INDICATOR,
                &[(priority & SmsBroadcastAddress::MAX_PRIORITY) << 6],
            );
        }
        if let Some(language) = self.language {
            push_subparameter(&mut out, subparameter_id::LANGUAGE_INDICATOR, &[language]);
        }
        if let Some(number) = &self.call_back_number {
            push_subparameter(
                &mut out,
                subparameter_id::CALL_BACK_NUMBER,
                &encode_call_back_number(number),
            );
        }
        out
    }

    pub fn decode(bearer: &[u8]) -> Self {
        let mut decoded = Self::new(0, String::new());
        let mut pos = 0;
        while pos + 2 <= bearer.len() {
            let id = bearer[pos];
            let len = usize::from(bearer[pos + 1]);
            pos += 2;
            let Some(value) = bearer.get(pos..pos + len) else {
                break;
            };
            pos += len;
            match id {
                subparameter_id::MESSAGE_IDENTIFIER if value.len() >= 3 => {
                    decoded.message_id = u16::from(value[0] & 0x0F) << 12
                        | u16::from(value[1]) << 4
                        | u16::from(value[2] >> 4);
                }
                subparameter_id::USER_DATA => {
                    decoded.text = decode_user_data_subparameter(value);
                    decoded.user_octets = UserOctets::decode(value);
                }
                subparameter_id::PRIORITY_INDICATOR if !value.is_empty() => {
                    decoded.priority = Some(value[0] >> 6);
                }
                subparameter_id::LANGUAGE_INDICATOR if !value.is_empty() => {
                    decoded.language = Some(value[0]);
                }
                subparameter_id::MESSAGE_CENTER_TIME_STAMP if value.len() == 6 => {
                    let bcd = |b: u8| (b >> 4) * 10 + (b & 0x0F);
                    decoded.time_stamp = Some(BroadcastTimeStamp {
                        year: bcd(value[0]),
                        month: bcd(value[1]),
                        day: bcd(value[2]),
                        hours: bcd(value[3]),
                        minutes: bcd(value[4]),
                        seconds: bcd(value[5]),
                    });
                }
                _ => {}
            }
        }
        decoded
    }
}

/// A decoded SMS Broadcast Message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmsBroadcastMessage {
    pub service_category: u16,
    /// Raw bearer data octets. Empty when the optional Bearer Data parameter is absent.
    pub bearer_data: Vec<u8>,
}

impl SmsBroadcastMessage {
    /// Transport Layer octets: `SMS_MSG_TYPE`, Service Category, then Bearer Data
    /// when present (C.S0015-B Table 3.4.2.2-1).
    pub fn encode(&self) -> Result<Vec<u8>, SmsBroadcastError> {
        let bearer_len =
            u8::try_from(self.bearer_data.len()).map_err(|_| SmsBroadcastError::TooLong {
                octets: self.bearer_data.len(),
            })?;
        let mut out = vec![
            SMS_MSG_TYPE_BROADCAST,
            parameter_id::SERVICE_CATEGORY,
            SERVICE_CATEGORY_LEN,
        ];
        out.extend_from_slice(&self.service_category.to_be_bytes());
        if !self.bearer_data.is_empty() {
            out.push(parameter_id::BEARER_DATA);
            out.push(bearer_len);
            out.extend_from_slice(&self.bearer_data);
        }
        Ok(out)
    }

    pub fn decode(data: &[u8]) -> Result<Self, SmsBroadcastError> {
        let (&msg_type, mut rest) = data
            .split_first()
            .ok_or(SmsBroadcastError::NotBroadcast { msg_type: 0 })?;
        if msg_type != SMS_MSG_TYPE_BROADCAST {
            return Err(SmsBroadcastError::NotBroadcast { msg_type });
        }
        let mut service_category = None;
        let mut bearer_data = Vec::new();
        while let [parameter_id, len, tail @ ..] = rest {
            let len = usize::from(*len);
            let value = tail.get(..len).ok_or(SmsBroadcastError::Truncated {
                parameter_id: *parameter_id,
            })?;
            match *parameter_id {
                parameter_id::SERVICE_CATEGORY if value.len() == 2 => {
                    service_category = Some(u16::from_be_bytes([value[0], value[1]]));
                }
                parameter_id::BEARER_DATA => bearer_data = value.to_vec(),
                _ => {}
            }
            rest = &tail[len..];
        }
        Ok(Self {
            service_category: service_category.ok_or(SmsBroadcastError::MissingServiceCategory)?,
            bearer_data,
        })
    }
}

/// Builds the Transport Layer octets of a plain text broadcast and the address
/// it is sent to. The address `PRIORITY` and `LANGUAGE` follow the Priority and
/// Language Indicators, as C.S0015-B §3.3.1 requires.
pub fn build_text_broadcast(
    service_category: u16,
    zone_id: u8,
    address_message_id: u8,
    bearer: &BroadcastBearerData,
) -> Result<(SmsBroadcastAddress, Vec<u8>), SmsBroadcastError> {
    let address = SmsBroadcastAddress::try_new(
        bearer.priority.unwrap_or(priority::NORMAL),
        address_message_id,
        zone_id,
        service_category,
        bearer.language.unwrap_or(language::UNKNOWN),
    )?;
    let fields = SmsBroadcastMessage {
        service_category,
        bearer_data: bearer.encode(),
    }
    .encode()?;
    Ok((address, fields))
}

fn push_subparameter(out: &mut Vec<u8>, id: u8, value: &[u8]) {
    out.push(id);
    out.push(value.len() as u8);
    out.extend_from_slice(value);
}

fn message_identifier(message_id: u16) -> [u8; MESSAGE_IDENTIFIER_LEN as usize] {
    // MESSAGE_TYPE(4) MESSAGE_ID(16) HEADER_IND(1)='0' RESERVED(3)
    let packed = u32::from(MESSAGE_TYPE_DELIVER) << 20 | u32::from(message_id) << 4;
    let [_, a, b, c] = packed.to_be_bytes();
    [a, b, c]
}

fn encode_time_stamp(ts: BroadcastTimeStamp) -> [u8; TIME_STAMP_LEN as usize] {
    let bcd = |v: u8| ((v / 10) % 10) << 4 | (v % 10);
    [
        bcd(ts.year),
        bcd(ts.month),
        bcd(ts.day),
        bcd(ts.hours),
        bcd(ts.minutes),
        bcd(ts.seconds),
    ]
}

/// DIGIT_MODE(1)='0' NUM_FIELDS(8) CHARi(4 each), padded to an octet (C.S0015-B §4.5.15).
fn encode_call_back_number(number: &str) -> Vec<u8> {
    let digits: Vec<u8> = number
        .chars()
        .filter_map(|c| c.to_digit(10))
        .map(|d| if d == 0 { DTMF_DIGIT_ZERO } else { d as u8 })
        .collect();
    let mut bs = Bitstream::new();
    bs.write_u8(0, 1);
    bs.write_u8(digits.len() as u8, 8);
    for digit in digits {
        bs.write_u8(digit, 4);
    }
    bs.to_packed_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_address_packs_priority_and_message_id_into_the_first_octet() {
        let address = SmsBroadcastAddress::try_new(3, 5, 0, 0x1001, 1).unwrap();
        assert_eq!(address.to_octets(), [0xC5, 0x00, 0x10, 0x01, 0x01]);
        assert_eq!(
            SmsBroadcastAddress::from_octets(&address.to_octets()).unwrap(),
            address
        );
    }

    #[test]
    fn broadcast_address_rejects_wrong_lengths_and_wide_fields() {
        assert!(SmsBroadcastAddress::from_octets(&[0x10, 0x01]).is_err());
        assert!(SmsBroadcastAddress::try_new(4, 0, 0, 1, 1).is_err());
        assert!(SmsBroadcastAddress::try_new(0, 64, 0, 1, 1).is_err());
    }

    #[test]
    fn broadcast_message_starts_with_type_and_service_category() {
        let bearer = BroadcastBearerData::new(7, "TEST 1");
        let (_, fields) =
            build_text_broadcast(service_category::EMERGENCY_BROADCASTS, 0, 1, &bearer).unwrap();
        assert_eq!(&fields[..5], &[0x01, 0x01, 0x02, 0x00, 0x01]);
        assert_eq!(fields[5], 0x08);
        let decoded = SmsBroadcastMessage::decode(&fields).unwrap();
        assert_eq!(decoded.service_category, 1);
        let bd = BroadcastBearerData::decode(&decoded.bearer_data);
        assert_eq!(bd.message_id, 7);
        assert_eq!(bd.text, "TEST 1");
    }

    #[test]
    fn bearer_data_round_trips_optional_subparameters() {
        let mut bearer = BroadcastBearerData::new(0xBEEF, "Héllo");
        bearer.priority = Some(priority::EMERGENCY);
        bearer.language = Some(language::SPANISH);
        bearer.time_stamp = Some(BroadcastTimeStamp {
            year: 26,
            month: 12,
            day: 6,
            hours: 13,
            minutes: 5,
            seconds: 59,
        });
        bearer.call_back_number = Some("911".into());
        let decoded = BroadcastBearerData::decode(&bearer.encode());
        assert_eq!(decoded.message_id, 0xBEEF);
        assert_eq!(decoded.text, "Héllo");
        assert_eq!(decoded.priority, Some(priority::EMERGENCY));
        assert_eq!(decoded.language, Some(language::SPANISH));
        assert_eq!(decoded.time_stamp, bearer.time_stamp);
    }

    #[test]
    fn address_priority_and_language_follow_the_indicators() {
        let mut bearer = BroadcastBearerData::new(1, "x");
        bearer.priority = Some(priority::URGENT);
        bearer.language = Some(language::FRENCH);
        let (address, _) = build_text_broadcast(0x0014, 9, 33, &bearer).unwrap();
        assert_eq!(
            address,
            SmsBroadcastAddress {
                priority: priority::URGENT,
                message_id: 33,
                zone_id: 9,
                service: 0x0014,
                language: language::FRENCH,
            }
        );
    }

    #[test]
    fn decode_rejects_point_to_point_and_missing_category() {
        assert_eq!(
            SmsBroadcastMessage::decode(&[0x00, 0x00, 0x02, 0x10, 0x02]),
            Err(SmsBroadcastError::NotBroadcast { msg_type: 0 })
        );
        assert_eq!(
            SmsBroadcastMessage::decode(&[0x01]),
            Err(SmsBroadcastError::MissingServiceCategory)
        );
    }

    #[test]
    fn decode_mt_sms_reads_a_broadcast() {
        let bearer = BroadcastBearerData::new(42, "Road closed");
        let (_, fields) =
            build_text_broadcast(service_category::LOCAL_WEATHER, 0, 1, &bearer).unwrap();
        let decoded = crate::sms::decode_mt_sms(&fields).expect("broadcast should decode");
        assert_eq!(decoded.tl_msg_type, SMS_MSG_TYPE_BROADCAST);
        assert_eq!(
            decoded.service_category,
            Some(service_category::LOCAL_WEATHER)
        );
        assert_eq!(decoded.message_id, 42);
        assert_eq!(decoded.text, "Road closed");
    }
}
