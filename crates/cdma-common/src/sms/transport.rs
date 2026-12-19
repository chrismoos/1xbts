//! C.S0015-B §3.4 transport messages and address parameters.
use super::{
    SmsCodecError,
    wire::{Reader, Writer, length, records, tlv},
};
use serde::{Deserialize, Serialize};

pub const MAX_TRANSPORT_MESSAGE_OCTETS: usize = 254;
const POINT_TO_POINT: u8 = 0;
const BROADCAST: u8 = 1;
const ACKNOWLEDGE: u8 = 2;
const TELESERVICE: u8 = 0;
const SERVICE_CATEGORY: u8 = 1;
const ORIGINATING: u8 = 2;
const DESTINATION: u8 = 4;
const REPLY_OPTION: u8 = 6;
const CAUSE_CODES: u8 = 7;
const BEARER: u8 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportMessage {
    PointToPoint(PointToPoint),
    Broadcast {
        service_category: u16,
        bearer_data: Option<Vec<u8>>,
    },
    Acknowledge {
        destination: Option<SmsAddress>,
        reply_seq: u8,
        error_class: u8,
        cause_code: Option<u8>,
    },
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PointToPoint {
    pub teleservice_id: u16,
    pub service_category: Option<u16>,
    pub originating: Option<SmsAddress>,
    pub destination: Option<SmsAddress>,
    pub bearer_reply_seq: Option<u8>,
    pub bearer_data: Option<Vec<u8>>,
    pub unknown: Vec<(u8, Vec<u8>)>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmsAddress {
    pub digits: String,
    pub digit_mode_ascii: bool,
    pub number_mode: bool,
    pub number_type: u8,
    pub number_plan: u8,
}
fn dtmf(ch: char) -> Option<u8> {
    match ch {
        '1'..='9' => Some(ch as u8 - b'0'),
        '0' => Some(10),
        '*' => Some(11),
        '#' => Some(12),
        _ => None,
    }
}
fn dtmf_char(value: u8) -> Result<char, SmsCodecError> {
    match value {
        1..=9 => Ok(char::from(b'0' + value)),
        10 => Ok('0'),
        11 => Ok('*'),
        12 => Ok('#'),
        _ => Err(SmsCodecError::InvalidField {
            field: "DTMF address",
            value: u32::from(value),
        }),
    }
}
impl SmsAddress {
    pub fn new(digits: &str) -> Result<Self, SmsCodecError> {
        if !digits.is_ascii() {
            return Err(SmsCodecError::InvalidField {
                field: "ASCII address",
                value: 0,
            });
        }
        length("address digits", digits.len())?;
        Ok(Self {
            digits: digits.to_owned(),
            digit_mode_ascii: !digits.chars().all(|ch| dtmf(ch).is_some()),
            number_mode: false,
            number_type: 0,
            number_plan: 0,
        })
    }
    pub(super) fn write_digits(&self, writer: &mut Writer) -> Result<(), SmsCodecError> {
        for ch in self.digits.chars() {
            if self.digit_mode_ascii {
                if !ch.is_ascii() {
                    return Err(SmsCodecError::InvalidField {
                        field: "ASCII address",
                        value: u32::from(ch),
                    });
                }
                writer.put(u32::from(ch), 8);
            } else {
                writer.put(
                    u32::from(dtmf(ch).ok_or(SmsCodecError::InvalidField {
                        field: "DTMF address",
                        value: u32::from(ch),
                    })?),
                    4,
                );
            }
        }
        Ok(())
    }
    pub(super) fn read_digits(
        reader: &mut Reader<'_>,
        ascii: bool,
        count: u8,
    ) -> Result<String, SmsCodecError> {
        let mut digits = String::new();
        for _ in 0..count {
            digits.push(if ascii {
                char::from(reader.get(8)? as u8)
            } else {
                dtmf_char(reader.get(4)? as u8)?
            });
        }
        Ok(digits)
    }
    fn encode(&self) -> Result<Vec<u8>, SmsCodecError> {
        let mut writer = Writer::default();
        writer.put(u32::from(self.digit_mode_ascii), 1);
        writer.put(u32::from(self.number_mode), 1);
        if self.digit_mode_ascii {
            if self.number_type > 7 || self.number_plan > 15 {
                return Err(SmsCodecError::InvalidField {
                    field: "number type or plan",
                    value: u32::from(self.number_type),
                });
            }
            writer.put(u32::from(self.number_type), 3);
            if !self.number_mode {
                writer.put(u32::from(self.number_plan), 4);
            }
        } else if self.number_mode {
            return Err(SmsCodecError::InvalidField {
                field: "number mode",
                value: 1,
            });
        }
        writer.put(u32::from(length("address digits", self.digits.len())?), 8);
        self.write_digits(&mut writer)?;
        Ok(writer.finish())
    }
    fn decode(bytes: &[u8]) -> Result<Self, SmsCodecError> {
        let mut reader = Reader::new(bytes);
        let digit_mode_ascii = reader.get(1)? != 0;
        let number_mode = reader.get(1)? != 0;
        let number_type = if digit_mode_ascii {
            reader.get(3)? as u8
        } else {
            0
        };
        let number_plan = if digit_mode_ascii && !number_mode {
            reader.get(4)? as u8
        } else {
            0
        };
        let count = reader.get(8)? as u8;
        let digits = Self::read_digits(&mut reader, digit_mode_ascii, count)?;
        Ok(Self {
            digits,
            digit_mode_ascii,
            number_mode,
            number_type,
            number_plan,
        })
    }
}
impl TransportMessage {
    pub fn encode(&self) -> Result<Vec<u8>, SmsCodecError> {
        let mut out = Vec::new();
        match self {
            Self::PointToPoint(message) => {
                out.push(POINT_TO_POINT);
                tlv(&mut out, TELESERVICE, &message.teleservice_id.to_be_bytes())?;
                if let Some(category) = message.service_category {
                    tlv(&mut out, SERVICE_CATEGORY, &category.to_be_bytes())?;
                }
                if let Some(address) = &message.originating {
                    tlv(&mut out, ORIGINATING, &address.encode()?)?;
                }
                if let Some(address) = &message.destination {
                    tlv(&mut out, DESTINATION, &address.encode()?)?;
                }
                if let Some(seq) = message.bearer_reply_seq {
                    if seq > 63 {
                        return Err(SmsCodecError::InvalidField {
                            field: "reply sequence",
                            value: u32::from(seq),
                        });
                    }
                    tlv(&mut out, REPLY_OPTION, &[seq << 2])?;
                }
                if let Some(bearer) = &message.bearer_data {
                    tlv(&mut out, BEARER, bearer)?;
                }
                for (id, value) in &message.unknown {
                    tlv(&mut out, *id, value)?;
                }
            }
            Self::Broadcast {
                service_category,
                bearer_data,
            } => {
                out.push(BROADCAST);
                tlv(&mut out, SERVICE_CATEGORY, &service_category.to_be_bytes())?;
                if let Some(bearer) = bearer_data {
                    tlv(&mut out, BEARER, bearer)?;
                }
            }
            Self::Acknowledge {
                destination,
                reply_seq,
                error_class,
                cause_code,
            } => {
                if *reply_seq > 63
                    || *error_class > 3
                    || (*error_class != 0 && cause_code.is_none())
                {
                    return Err(SmsCodecError::InvalidField {
                        field: "acknowledgment",
                        value: u32::from(*error_class),
                    });
                }
                out.push(ACKNOWLEDGE);
                if let Some(address) = destination {
                    tlv(&mut out, DESTINATION, &address.encode()?)?;
                }
                let mut cause = vec![reply_seq << 2 | error_class];
                if *error_class != 0 {
                    cause.extend(cause_code);
                }
                tlv(&mut out, CAUSE_CODES, &cause)?;
            }
        }
        if out.len() > MAX_TRANSPORT_MESSAGE_OCTETS {
            return Err(SmsCodecError::FieldTooLong {
                field: "transport payload",
                actual: out.len(),
                max: MAX_TRANSPORT_MESSAGE_OCTETS,
            });
        }
        Ok(out)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, SmsCodecError> {
        let (&kind, bytes) = bytes.split_first().ok_or(SmsCodecError::Truncated)?;
        let mut message = PointToPoint::default();
        let mut cause = None;
        let mut seen = std::collections::HashSet::new();
        for (id, value) in records(bytes)? {
            if !seen.insert(id) {
                return Err(SmsCodecError::DuplicateParameter(id));
            }
            match id {
                TELESERVICE | SERVICE_CATEGORY => {
                    if value.len() != 2 {
                        return Err(SmsCodecError::Truncated);
                    }
                    let code = u16::from_be_bytes([value[0], value[1]]);
                    if id == TELESERVICE {
                        message.teleservice_id = code;
                    } else {
                        message.service_category = Some(code);
                    }
                }
                ORIGINATING => message.originating = Some(SmsAddress::decode(value)?),
                DESTINATION => message.destination = Some(SmsAddress::decode(value)?),
                REPLY_OPTION => {
                    if value.len() != 1 {
                        return Err(SmsCodecError::Truncated);
                    }
                    message.bearer_reply_seq = Some(value[0] >> 2);
                }
                CAUSE_CODES => {
                    if value.is_empty()
                        || (value[0] & 3 != 0 && value.len() != 2)
                        || (value[0] & 3 == 0 && value.len() != 1)
                    {
                        return Err(SmsCodecError::Truncated);
                    }
                    cause = Some((value[0] >> 2, value[0] & 3, value.get(1).copied()));
                }
                BEARER => message.bearer_data = Some(value.to_vec()),
                _ => message.unknown.push((id, value.to_vec())),
            }
        }
        match kind {
            POINT_TO_POINT => Ok(Self::PointToPoint(message)),
            BROADCAST => Ok(Self::Broadcast {
                service_category: message.service_category.ok_or(SmsCodecError::Truncated)?,
                bearer_data: message.bearer_data,
            }),
            ACKNOWLEDGE => {
                let (reply_seq, error_class, cause_code) = cause.ok_or(SmsCodecError::Truncated)?;
                Ok(Self::Acknowledge {
                    destination: message.destination,
                    reply_seq,
                    error_class,
                    cause_code,
                })
            }
            _ => Err(SmsCodecError::InvalidField {
                field: "transport message type",
                value: u32::from(kind),
            }),
        }
    }
}
