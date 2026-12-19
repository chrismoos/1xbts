//! CMAS alerts in an SMS Broadcast Message (TIA-1149-0 §3).
//!
//! The CMAS Message is `CMAE_protocol_version` followed by type, length and
//! value records (§3.3). It is the User Data of the broadcast bearer data, with
//! the mapping of Table 3-2: `CMAE_identifier` is the Message Identifier
//! `MESSAGE_ID`, `CMAE_alert_handling` the Service Category, `CMAE_language`
//! the Language Indicator and `CMAE_char_set` the User Data `MSG_ENCODING`.

use serde::{Deserialize, Serialize};

use crate::bits::Bitstream;
use crate::sms::msg_encoding;
use crate::sms_broadcast::{
    BroadcastBearerData, SmsBroadcastAddress, SmsBroadcastError, SmsBroadcastMessage, UserOctets,
    priority, service_category,
};

/// TIA-1149-0 defines only protocol version 0.
pub const CMAE_PROTOCOL_VERSION: u8 = 0x00;
/// The CMAS alert text limit, in characters.
pub const MAX_ALERT_TEXT_CHARS: usize = 90;
/// The broadcast address `MESSAGE_ID` is the low six bits of `CMAE_identifier`.
const ADDRESS_MESSAGE_ID_MASK: u16 = 0x3F;
const CHAR_SET_BITS: usize = 5;
const CHAR_SET_MASK: u8 = 0x1F;
const ASCII_7BIT_CHAR_BITS: usize = 7;
const UNICODE_CHAR_BITS: usize = 16;
const NIBBLE_BITS: usize = 4;
const PAD_CHAR: u8 = b' ';
const CATEGORY_RECORD_LEN: usize = 4;
const IDENTIFIER_RECORD_LEN: usize = 11;

/// `E_RECORD_TYPE` values (TIA-1149-0 Table 3-3).
pub mod record_type {
    pub const ALERT_TEXT: u8 = 0x00;
    pub const CATEGORY: u8 = 0x01;
    pub const IDENTIFIER: u8 = 0x02;
}

/// `CMAE_category` (TIA-1149-0 Table 3-4).
pub mod category {
    pub const GEO: u8 = 0x00;
    pub const MET: u8 = 0x01;
    pub const SAFETY: u8 = 0x02;
    pub const SECURITY: u8 = 0x03;
    pub const RESCUE: u8 = 0x04;
    pub const FIRE: u8 = 0x05;
    pub const HEALTH: u8 = 0x06;
    pub const ENV: u8 = 0x07;
    pub const TRANSPORT: u8 = 0x08;
    pub const INFRA: u8 = 0x09;
    pub const CBRNE: u8 = 0x0A;
    pub const OTHER: u8 = 0x0B;
}

/// `CMAE_response_type` (TIA-1149-0 Table 3-5).
pub mod response_type {
    pub const SHELTER: u8 = 0x00;
    pub const EVACUATE: u8 = 0x01;
    pub const PREPARE: u8 = 0x02;
    pub const EXECUTE: u8 = 0x03;
    pub const MONITOR: u8 = 0x04;
    pub const ASSESS: u8 = 0x05;
    pub const NONE: u8 = 0x06;
}

/// `CMAE_severity` (TIA-1149-0 Table 3-6).
pub mod severity {
    pub const EXTREME: u8 = 0x0;
    pub const SEVERE: u8 = 0x1;
}

/// `CMAE_urgency` (TIA-1149-0 Table 3-7).
pub mod urgency {
    pub const IMMEDIATE: u8 = 0x0;
    pub const EXPECTED: u8 = 0x1;
}

/// `CMAE_certainty` (TIA-1149-0 Table 3-8).
pub mod certainty {
    pub const OBSERVED: u8 = 0x0;
    pub const LIKELY: u8 = 0x1;
}

/// How the Type 0 record holds the alert text.
///
/// TIA-1149-0 draft text puts the text octets straight into the Type 0
/// record and the character set in the User Data `MSG_ENCODING`. Handsets
/// built to the published standard expect the record to start with a 5-bit
/// character set followed by the characters in that encoding, with User Data
/// `MSG_ENCODING` octet. Which one a handset accepts can only be found on air.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CmasAlertTextLayout {
    #[default]
    CharsetPrefixed,
    Draft,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum CmasError {
    #[error("CMAS alert text is empty")]
    EmptyText,
    #[error("CMAS alert text has {chars} characters, more than {MAX_ALERT_TEXT_CHARS}")]
    TextTooLong { chars: usize },
    #[error("service category 0x{category:04X} is not a CMAS alert class")]
    NotCmas { category: u16 },
    #[error("CMAE_protocol_version {version} is not supported")]
    UnknownVersion { version: u8 },
    #[error("CMAS record 0x{record_type:02X} runs past the end")]
    Truncated { record_type: u8 },
    #[error(transparent)]
    Broadcast(#[from] SmsBroadcastError),
}

/// `CMAE_expires` in UTC, one binary octet per field (TIA-1149-0 §3.3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmaeExpires {
    /// Last two digits of the year.
    pub year: u8,
    pub month: u8,
    pub day: u8,
    pub hours: u8,
    pub minutes: u8,
    pub seconds: u8,
}

impl CmaeExpires {
    pub fn from_utc(at: chrono::DateTime<chrono::Utc>) -> Self {
        use chrono::{Datelike, Timelike};
        const YEAR_MODULUS: i32 = 100;
        Self {
            year: at.year().rem_euclid(YEAR_MODULUS) as u8,
            month: at.month() as u8,
            day: at.day() as u8,
            hours: at.hour() as u8,
            minutes: at.minute() as u8,
            seconds: at.second() as u8,
        }
    }

    fn octets(self) -> [u8; 6] {
        [
            self.year,
            self.month,
            self.day,
            self.hours,
            self.minutes,
            self.seconds,
        ]
    }
}

/// The Type 1 record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmaeCategory {
    pub category: u8,
    pub response_type: u8,
    pub severity: u8,
    pub urgency: u8,
    pub certainty: u8,
}

/// The Type 2 record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmaeIdentifier {
    pub identifier: u16,
    /// Low eight bits of the Service Category.
    pub alert_handling: u8,
    pub expires: CmaeExpires,
    pub language: u8,
    pub char_set: u8,
}

/// An alert to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmasAlert {
    /// One of the CMAS service categories, 0x1000 to 0x10FF.
    pub service_category: u16,
    pub identifier: u16,
    pub category: CmaeCategory,
    pub expires: CmaeExpires,
    pub language: u8,
    pub text: String,
}

/// A received CMAS Message. Records that were absent are `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CmasMessage {
    pub text: String,
    pub category: Option<CmaeCategory>,
    pub identifier: Option<CmaeIdentifier>,
}

impl CmasAlert {
    /// The CMAS Message octets and the User Data `MSG_ENCODING` they go with.
    pub fn encode(&self, layout: CmasAlertTextLayout) -> Result<UserOctets, CmasError> {
        let chars = self.text.chars().count();
        if chars == 0 {
            return Err(CmasError::EmptyText);
        }
        if chars > MAX_ALERT_TEXT_CHARS {
            return Err(CmasError::TextTooLong { chars });
        }
        if !service_category::is_cmas(self.service_category) {
            return Err(CmasError::NotCmas {
                category: self.service_category,
            });
        }
        let char_set = if self.text.is_ascii() {
            msg_encoding::ASCII_7BIT
        } else {
            msg_encoding::UNICODE
        };
        let (alert_text, user_msg_encoding) = match layout {
            CmasAlertTextLayout::Draft => (text_octets(&self.text, char_set), char_set),
            CmasAlertTextLayout::CharsetPrefixed => (
                charset_prefixed_text(&self.text, char_set),
                msg_encoding::OCTET,
            ),
        };
        let mut out = vec![CMAE_PROTOCOL_VERSION];
        push_record(&mut out, record_type::ALERT_TEXT, &alert_text);
        push_record(
            &mut out,
            record_type::CATEGORY,
            &category_record(&self.category),
        );
        push_record(
            &mut out,
            record_type::IDENTIFIER,
            &identifier_record(&CmaeIdentifier {
                identifier: self.identifier,
                alert_handling: self.service_category as u8,
                expires: self.expires,
                language: self.language,
                char_set,
            }),
        );
        Ok(UserOctets {
            msg_encoding: user_msg_encoding,
            octets: out,
        })
    }
}

/// Builds the Transport Layer octets of a CMAS broadcast and its address.
/// `PRIORITY` is Emergency in both, as TIA-1149-0 §3.2 requires.
pub fn build_cmas_broadcast(
    alert: &CmasAlert,
    zone_id: u8,
    layout: CmasAlertTextLayout,
) -> Result<(SmsBroadcastAddress, Vec<u8>), CmasError> {
    let user_octets = alert.encode(layout)?;
    let address = SmsBroadcastAddress::try_new(
        priority::EMERGENCY,
        (alert.identifier & ADDRESS_MESSAGE_ID_MASK) as u8,
        zone_id,
        alert.service_category,
        alert.language,
    )?;
    let mut bearer = BroadcastBearerData::new(alert.identifier, alert.text.clone());
    bearer.user_octets = Some(user_octets);
    bearer.priority = Some(priority::EMERGENCY);
    bearer.language = Some(alert.language);
    let fields = SmsBroadcastMessage {
        service_category: alert.service_category,
        bearer_data: bearer.encode(),
    }
    .encode()?;
    Ok((address, fields))
}

impl CmasMessage {
    /// Decodes the CMAS Message in `user_data`. The layout follows from the
    /// User Data `MSG_ENCODING`: octet means the Type 0 record starts with its
    /// own character set. Unknown records are skipped (TIA-1149-0 §4.4).
    pub fn decode(user_data: &UserOctets) -> Result<Self, CmasError> {
        let (&version, mut rest) = user_data
            .octets
            .split_first()
            .ok_or(CmasError::UnknownVersion { version: 0xFF })?;
        if version != CMAE_PROTOCOL_VERSION {
            return Err(CmasError::UnknownVersion { version });
        }
        let mut alert_text = None;
        let mut category = None;
        let mut identifier = None;
        while let [record_type, len, tail @ ..] = rest {
            let len = usize::from(*len);
            let value = tail.get(..len).ok_or(CmasError::Truncated {
                record_type: *record_type,
            })?;
            match *record_type {
                record_type::ALERT_TEXT => alert_text = Some(value),
                record_type::CATEGORY if len >= CATEGORY_RECORD_LEN => {
                    category = Some(CmaeCategory {
                        category: value[0],
                        response_type: value[1],
                        severity: value[2] >> NIBBLE_BITS,
                        urgency: value[2] & 0x0F,
                        certainty: value[3] >> NIBBLE_BITS,
                    });
                }
                record_type::IDENTIFIER if len >= IDENTIFIER_RECORD_LEN => {
                    identifier = Some(CmaeIdentifier {
                        identifier: u16::from_be_bytes([value[0], value[1]]),
                        alert_handling: value[2],
                        expires: CmaeExpires {
                            year: value[3],
                            month: value[4],
                            day: value[5],
                            hours: value[6],
                            minutes: value[7],
                            seconds: value[8],
                        },
                        language: value[9],
                        char_set: value[10] >> (8 - CHAR_SET_BITS),
                    });
                }
                _ => {}
            }
            rest = &tail[len..];
        }
        let text = alert_text
            .map(|octets| {
                if user_data.msg_encoding == msg_encoding::OCTET {
                    decode_charset_prefixed(octets)
                } else {
                    decode_text_octets(octets, user_data.msg_encoding)
                }
            })
            .unwrap_or_default();
        Ok(Self {
            text,
            category,
            identifier,
        })
    }
}

fn push_record(out: &mut Vec<u8>, record_type: u8, value: &[u8]) {
    out.push(record_type);
    out.push(value.len().min(usize::from(u8::MAX)) as u8);
    out.extend_from_slice(&value[..value.len().min(usize::from(u8::MAX))]);
}

/// CMAE_category(8) CMAE_response_type(8) CMAE_severity(4) CMAE_urgency(4)
/// CMAE_certainty(4) RESERVED(4).
fn category_record(c: &CmaeCategory) -> Vec<u8> {
    let mut bs = Bitstream::new();
    bs.write_u8(c.category, 8);
    bs.write_u8(c.response_type, 8);
    bs.write_u8(c.severity, NIBBLE_BITS);
    bs.write_u8(c.urgency, NIBBLE_BITS);
    bs.write_u8(c.certainty, NIBBLE_BITS);
    bs.write_u8(0, NIBBLE_BITS);
    bs.to_packed_bytes()
}

/// CMAE_identifier(16) CMAE_alert_handling(8) CMAE_expires(48)
/// CMAE_language(8) CMAE_char_set(5) RESERVED(3).
fn identifier_record(r: &CmaeIdentifier) -> Vec<u8> {
    let mut out = r.identifier.to_be_bytes().to_vec();
    out.push(r.alert_handling);
    out.extend_from_slice(&r.expires.octets());
    out.push(r.language);
    out.push((r.char_set & CHAR_SET_MASK) << (8 - CHAR_SET_BITS));
    out
}

fn text_octets(text: &str, char_set: u8) -> Vec<u8> {
    if char_set == msg_encoding::UNICODE {
        text.encode_utf16().flat_map(u16::to_be_bytes).collect()
    } else {
        text.bytes().collect()
    }
}

fn charset_prefixed_text(text: &str, char_set: u8) -> Vec<u8> {
    let mut bs = Bitstream::new();
    bs.write_u8(char_set, CHAR_SET_BITS);
    if char_set == msg_encoding::UNICODE {
        for unit in text.encode_utf16() {
            bs.write_u32(u32::from(unit), UNICODE_CHAR_BITS);
        }
    } else {
        for b in text.bytes() {
            bs.write_u8(b & 0x7F, ASCII_7BIT_CHAR_BITS);
        }
        // The record has no character count, so a handset reads a character
        // from every whole 7 bits. Zero padding that long shows as '@' on
        // handsets that use the GSM 7-bit alphabet, so it is a space instead.
        let spare_bits = (u8::BITS as usize - bs.len() % u8::BITS as usize) % u8::BITS as usize;
        if spare_bits >= ASCII_7BIT_CHAR_BITS {
            bs.write_u8(PAD_CHAR, ASCII_7BIT_CHAR_BITS);
        }
    }
    bs.to_packed_bytes()
}

fn decode_text_octets(octets: &[u8], char_set: u8) -> String {
    if char_set == msg_encoding::UNICODE {
        let units: Vec<u16> = octets
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        octets.iter().map(|b| char::from(b & 0x7F)).collect()
    }
}

/// Characters are read until fewer bits than one character remain, so the
/// zero padding after the last one is dropped.
fn decode_charset_prefixed(octets: &[u8]) -> String {
    let mut bs = Bitstream::new_bytes(octets);
    let Ok(char_set) = bs.read_bits(CHAR_SET_BITS) else {
        return String::new();
    };
    let char_bits = if char_set as u8 == msg_encoding::UNICODE {
        UNICODE_CHAR_BITS
    } else {
        ASCII_7BIT_CHAR_BITS
    };
    let mut units = Vec::new();
    while bs.len() >= char_bits {
        let Ok(unit) = bs.read_bits(char_bits) else {
            break;
        };
        units.push(unit as u16);
    }
    if char_bits == UNICODE_CHAR_BITS {
        String::from_utf16_lossy(&units)
    } else {
        let text: String = units.iter().map(|u| char::from(*u as u8)).collect();
        text.trim_end_matches(['\0', char::from(PAD_CHAR)])
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(text: &str) -> CmasAlert {
        CmasAlert {
            service_category: service_category::CMAS_EXTREME,
            identifier: 0x0105,
            category: CmaeCategory {
                category: category::MET,
                response_type: response_type::SHELTER,
                severity: severity::EXTREME,
                urgency: urgency::IMMEDIATE,
                certainty: certainty::OBSERVED,
            },
            expires: CmaeExpires {
                year: 26,
                month: 12,
                day: 6,
                hours: 18,
                minutes: 30,
                seconds: 0,
            },
            language: crate::sms_broadcast::language::ENGLISH,
            text: text.to_string(),
        }
    }

    #[test]
    fn category_record_packs_the_nibbles() {
        let encoded = alert("A").encode(CmasAlertTextLayout::Draft).unwrap();
        let records = &encoded.octets[1..];
        let type1 = records.windows(2).position(|w| w == [0x01, 0x04]).unwrap();
        assert_eq!(
            &records[type1..type1 + 6],
            &[0x01, 0x04, 0x01, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn draft_layout_holds_text_octets_and_sets_the_user_data_encoding() {
        let encoded = alert("TORNADO").encode(CmasAlertTextLayout::Draft).unwrap();
        assert_eq!(encoded.msg_encoding, msg_encoding::ASCII_7BIT);
        let mut expected = vec![CMAE_PROTOCOL_VERSION, record_type::ALERT_TEXT, 7];
        expected.extend_from_slice(b"TORNADO");
        expected.extend_from_slice(&[record_type::CATEGORY, 4, 0x01, 0x00, 0x00, 0x00]);
        expected.extend_from_slice(&[
            record_type::IDENTIFIER,
            11,
            0x01,
            0x05,
            0x01,
            26,
            12,
            6,
            18,
            30,
            0,
            0x01,
            msg_encoding::ASCII_7BIT << 3,
        ]);
        assert_eq!(encoded.octets, expected);
        let decoded = CmasMessage::decode(&encoded).unwrap();
        assert_eq!(decoded.text, "TORNADO");
        assert_eq!(decoded.identifier.unwrap().identifier, 0x0105);
        assert_eq!(decoded.identifier.unwrap().alert_handling, 0x01);
    }

    #[test]
    fn charset_prefixed_layout_starts_the_text_record_with_its_encoding() {
        let encoded = alert("AB")
            .encode(CmasAlertTextLayout::CharsetPrefixed)
            .unwrap();
        assert_eq!(encoded.msg_encoding, msg_encoding::OCTET);
        // 00010 1000001 1000010 + 5 zero bits.
        assert_eq!(&encoded.octets[..5], &[0x00, 0x00, 3, 0x14, 0x18]);
        assert_eq!(encoded.octets[5], 0x40);
        assert_eq!(CmasMessage::decode(&encoded).unwrap().text, "AB");
    }

    #[test]
    fn spare_bits_for_a_whole_character_hold_a_space() {
        let encoded = alert("Test")
            .encode(CmasAlertTextLayout::CharsetPrefixed)
            .unwrap();
        // Version, then record type 0 and its length.
        let record_len = usize::from(encoded.octets[2]);
        let record = &encoded.octets[3..3 + record_len];
        assert_eq!(record_len, 5);
        // A handset reads (8 x length - 5) / 7 characters from the record.
        let chars = (record_len * 8 - CHAR_SET_BITS) / ASCII_7BIT_CHAR_BITS;
        let mut bs = Bitstream::new_bytes(record);
        bs.read_bits(CHAR_SET_BITS).unwrap();
        let text: String = (0..chars)
            .map(|_| char::from(bs.read_bits(ASCII_7BIT_CHAR_BITS).unwrap() as u8))
            .collect();
        assert_eq!(text, "Test ");
        assert_eq!(CmasMessage::decode(&encoded).unwrap().text, "Test");
    }

    #[test]
    fn unicode_text_round_trips_in_both_layouts() {
        for layout in [
            CmasAlertTextLayout::Draft,
            CmasAlertTextLayout::CharsetPrefixed,
        ] {
            let encoded = alert("Évacuez").encode(layout).unwrap();
            let decoded = CmasMessage::decode(&encoded).unwrap();
            assert_eq!(decoded.text, "Évacuez", "{layout:?}");
            assert_eq!(decoded.identifier.unwrap().char_set, msg_encoding::UNICODE);
        }
    }

    #[test]
    fn unknown_records_are_skipped_and_unknown_versions_refused() {
        let mut encoded = alert("FIRE").encode(CmasAlertTextLayout::Draft).unwrap();
        encoded.octets.splice(1..1, [0x7F, 2, 0xAA, 0xBB]);
        let decoded = CmasMessage::decode(&encoded).unwrap();
        assert_eq!(decoded.text, "FIRE");
        assert!(decoded.category.is_some());

        encoded.octets[0] = 1;
        assert_eq!(
            CmasMessage::decode(&encoded),
            Err(CmasError::UnknownVersion { version: 1 })
        );
    }

    #[test]
    fn text_limits_are_enforced() {
        assert_eq!(
            alert("").encode(CmasAlertTextLayout::Draft),
            Err(CmasError::EmptyText)
        );
        let long = "x".repeat(MAX_ALERT_TEXT_CHARS + 1);
        assert_eq!(
            alert(&long).encode(CmasAlertTextLayout::Draft),
            Err(CmasError::TextTooLong {
                chars: MAX_ALERT_TEXT_CHARS + 1
            })
        );
        let mut weather = alert("rain");
        weather.service_category = service_category::LOCAL_WEATHER;
        assert!(matches!(
            weather.encode(CmasAlertTextLayout::Draft),
            Err(CmasError::NotCmas { .. })
        ));
    }

    #[test]
    fn cmas_broadcast_uses_emergency_priority_and_the_identifier() {
        let (address, fields) =
            build_cmas_broadcast(&alert("SHELTER"), 0, CmasAlertTextLayout::default()).unwrap();
        assert_eq!(address.priority, priority::EMERGENCY);
        assert_eq!(address.message_id, 0x05);
        assert_eq!(address.service, service_category::CMAS_EXTREME);
        let message = SmsBroadcastMessage::decode(&fields).unwrap();
        let bearer = BroadcastBearerData::decode(&message.bearer_data);
        assert_eq!(bearer.message_id, 0x0105);
        assert_eq!(bearer.priority, Some(priority::EMERGENCY));
        let decoded = CmasMessage::decode(bearer.user_octets.as_ref().unwrap()).unwrap();
        assert_eq!(decoded.text, "SHELTER");
    }
}
