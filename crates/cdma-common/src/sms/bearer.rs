//! C.S0015-B §4.5 bearer-data subparameters.
use chrono::{Datelike, NaiveDate, Timelike};
use serde::{Deserialize, Serialize};

use super::{
    EncodedUserData, SmsCodecError,
    wire::{Reader, Writer, records, tlv},
};

pub mod subparameter {
    pub const MESSAGE_IDENTIFIER: u8 = 0x00;
    pub const USER_DATA: u8 = 0x01;
    pub const USER_RESPONSE: u8 = 0x02;
    pub const TIMESTAMP: u8 = 0x03;
    pub const VALIDITY_ABSOLUTE: u8 = 0x04;
    pub const VALIDITY_RELATIVE: u8 = 0x05;
    pub const DEFERRED_ABSOLUTE: u8 = 0x06;
    pub const DEFERRED_RELATIVE: u8 = 0x07;
    pub const PRIORITY: u8 = 0x08;
    pub const PRIVACY: u8 = 0x09;
    pub const REPLY_OPTION: u8 = 0x0a;
    pub const NUMBER_OF_MESSAGES: u8 = 0x0b;
    pub const ALERT: u8 = 0x0c;
    pub const LANGUAGE: u8 = 0x0d;
    pub const CALLBACK: u8 = 0x0e;
    pub const DISPLAY: u8 = 0x0f;
    pub const MULTIPLE_ENCODING: u8 = 0x10;
    pub const DEPOSIT_INDEX: u8 = 0x11;
    pub const CATEGORY_PROGRAM: u8 = 0x12;
    pub const CATEGORY_RESULTS: u8 = 0x13;
    pub const MESSAGE_STATUS: u8 = 0x14;
    pub const TP_FAILURE: u8 = 0x15;
}

macro_rules! wire_enum {
    ($name:ident, $field:literal, {$($variant:ident = $code:literal),+ $(,)?}) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[repr(u8)]
        pub enum $name { $($variant = $code),+ }
        impl TryFrom<u8> for $name {
            type Error = SmsCodecError;
            fn try_from(value: u8) -> Result<Self, Self::Error> {
                match value { $($code => Ok(Self::$variant)),+, _ => Err(SmsCodecError::InvalidField { field: $field, value: u32::from(value) }) }
            }
        }
    }
}
wire_enum!(MessageType, "message type", {Deliver=1, Submit=2, Cancellation=3, DeliveryAck=4, UserAck=5, ReadAck=6, DeliverReport=7, SubmitReport=8});
wire_enum!(Priority, "priority", {Normal=0, Interactive=1, Urgent=2, Emergency=3});
wire_enum!(Privacy, "privacy", {NotRestricted=0, Restricted=1, Confidential=2, Secret=3});
wire_enum!(AlertPriority, "alert priority", {Default=0, Low=1, Medium=2, High=3});
wire_enum!(DisplayMode, "display mode", {Immediate=0, MobileDefault=1, UserInvoke=2});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmsTimestamp {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}
impl SmsTimestamp {
    pub fn from_datetime(value: chrono::NaiveDateTime) -> Self {
        Self {
            year: value.year() as u16,
            month: value.month() as u8,
            day: value.day() as u8,
            hour: value.hour() as u8,
            minute: value.minute() as u8,
            second: value.second() as u8,
        }
    }
    pub fn datetime(self) -> Result<chrono::NaiveDateTime, SmsCodecError> {
        if !(1996..=2095).contains(&self.year) {
            return Err(SmsCodecError::InvalidTimestamp);
        }
        NaiveDate::from_ymd_opt(
            i32::from(self.year),
            u32::from(self.month),
            u32::from(self.day),
        )
        .and_then(|date| {
            date.and_hms_opt(
                u32::from(self.hour),
                u32::from(self.minute),
                u32::from(self.second),
            )
        })
        .ok_or(SmsCodecError::InvalidTimestamp)
    }
    fn encode(self) -> Result<Vec<u8>, SmsCodecError> {
        self.datetime()?;
        Ok([
            (self.year % 100) as u8,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
        ]
        .into_iter()
        .map(|value| ((value / 10) << 4) | (value % 10))
        .collect())
    }
    fn decode(bytes: &[u8]) -> Result<Self, SmsCodecError> {
        exact(bytes, 6)?;
        let mut values = [0; 6];
        for (i, &b) in bytes.iter().enumerate() {
            values[i] = bcd(b)?;
        }
        let year = u16::from(values[0]) + if values[0] >= 96 { 1900 } else { 2000 };
        let timestamp = Self {
            year,
            month: values[1],
            day: values[2],
            hour: values[3],
            minute: values[4],
            second: values[5],
        };
        timestamp.datetime()?;
        Ok(timestamp)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyOption {
    pub user_ack: bool,
    pub delivery_ack: bool,
    pub read_ack: bool,
    pub report: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallbackNumber {
    pub digits: String,
    pub number_type: u8,
    pub number_plan: u8,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageStatus {
    pub error_class: u8,
    pub code: u8,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryProgram {
    pub operation: u8,
    pub category: u16,
    pub language: u8,
    pub max_messages: u8,
    pub alert: u8,
    pub name: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryProgramData {
    pub encoding: super::MsgEncoding,
    pub categories: Vec<CategoryProgram>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryProgramResult {
    pub category: u16,
    pub result: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BearerData {
    pub message_type: Option<MessageType>,
    pub message_id: u16,
    pub header_ind: bool,
    pub user_data: Option<EncodedUserData>,
    pub user_response_code: Option<u8>,
    pub timestamp: Option<SmsTimestamp>,
    pub validity_absolute: Option<SmsTimestamp>,
    pub validity_relative: Option<u8>,
    pub deferred_absolute: Option<SmsTimestamp>,
    pub deferred_relative: Option<u8>,
    pub priority: Option<Priority>,
    pub privacy: Option<Privacy>,
    pub reply_option: Option<ReplyOption>,
    pub number_of_messages: Option<u8>,
    pub alert_priority: Option<AlertPriority>,
    pub language: Option<u8>,
    pub callback_number: Option<CallbackNumber>,
    pub display_mode: Option<DisplayMode>,
    pub multi_encoding: Vec<EncodedUserData>,
    pub deposit_index: Option<u16>,
    pub category_program_data: Option<CategoryProgramData>,
    pub category_program_results: Vec<CategoryProgramResult>,
    pub message_status: Option<MessageStatus>,
    pub tp_failure_cause: Option<u8>,
    pub unknown: Vec<(u8, Vec<u8>)>,
}

fn exact(bytes: &[u8], length: usize) -> Result<(), SmsCodecError> {
    if bytes.len() != length {
        return Err(SmsCodecError::InvalidField {
            field: "subparameter length",
            value: bytes.len() as u32,
        });
    }
    Ok(())
}
fn octet(bytes: &[u8]) -> Result<u8, SmsCodecError> {
    exact(bytes, 1)?;
    Ok(bytes[0])
}
fn bcd(value: u8) -> Result<u8, SmsCodecError> {
    if value >> 4 > 9 || value & 15 > 9 {
        return Err(SmsCodecError::InvalidField {
            field: "BCD",
            value: u32::from(value),
        });
    }
    Ok((value >> 4) * 10 + (value & 15))
}
fn bits(value: u8, width: usize, field: &'static str) -> Result<u32, SmsCodecError> {
    if u32::from(value) >= 1 << width {
        return Err(SmsCodecError::InvalidField {
            field,
            value: u32::from(value),
        });
    }
    Ok(u32::from(value))
}

impl BearerData {
    pub fn encode(&self) -> Result<Vec<u8>, SmsCodecError> {
        use subparameter::*;
        let mut out = Vec::new();
        if let Some(kind) = self.message_type {
            let mut writer = Writer::default();
            writer.put(u32::from(kind as u8), 4);
            writer.put(u32::from(self.message_id), 16);
            writer.put(u32::from(self.header_ind), 1);
            writer.put(0, 3);
            tlv(&mut out, MESSAGE_IDENTIFIER, &writer.finish())?;
        }
        if let Some(data) = &self.user_data {
            tlv(&mut out, USER_DATA, &data.encode()?)?;
        }
        if let Some(value) = self.user_response_code {
            tlv(&mut out, USER_RESPONSE, &[value])?;
        }
        for (id, value) in [
            (TIMESTAMP, self.timestamp),
            (VALIDITY_ABSOLUTE, self.validity_absolute),
            (DEFERRED_ABSOLUTE, self.deferred_absolute),
        ] {
            if let Some(value) = value {
                tlv(&mut out, id, &value.encode()?)?;
            }
        }
        for (id, value) in [
            (VALIDITY_RELATIVE, self.validity_relative),
            (DEFERRED_RELATIVE, self.deferred_relative),
            (LANGUAGE, self.language),
            (TP_FAILURE, self.tp_failure_cause),
        ] {
            if let Some(value) = value {
                tlv(&mut out, id, &[value])?;
            }
        }
        for (id, value) in [
            (PRIORITY, self.priority.map(|v| v as u8)),
            (PRIVACY, self.privacy.map(|v| v as u8)),
            (ALERT, self.alert_priority.map(|v| v as u8)),
            (DISPLAY, self.display_mode.map(|v| v as u8)),
        ] {
            if let Some(value) = value {
                tlv(&mut out, id, &[value << 6])?;
            }
        }
        if let Some(reply) = &self.reply_option {
            let value = u8::from(reply.user_ack) << 7
                | u8::from(reply.delivery_ack) << 6
                | u8::from(reply.read_ack) << 5
                | u8::from(reply.report) << 4;
            if value != 0 {
                tlv(&mut out, REPLY_OPTION, &[value])?;
            }
        }
        if let Some(value) = self.number_of_messages {
            if value > 99 {
                return Err(SmsCodecError::InvalidField {
                    field: "message count",
                    value: u32::from(value),
                });
            }
            tlv(
                &mut out,
                NUMBER_OF_MESSAGES,
                &[((value / 10) << 4) | (value % 10)],
            )?;
        }
        if let Some(callback) = &self.callback_number {
            tlv(&mut out, CALLBACK, &callback.encode()?)?;
        }
        if !self.multi_encoding.is_empty() {
            return Err(SmsCodecError::UnsupportedEncoding(MULTIPLE_ENCODING));
        }
        if let Some(value) = self.deposit_index {
            tlv(&mut out, DEPOSIT_INDEX, &value.to_be_bytes())?;
        }
        if let Some(program) = &self.category_program_data {
            tlv(&mut out, CATEGORY_PROGRAM, &program.encode()?)?;
        }
        if !self.category_program_results.is_empty() {
            let mut writer = Writer::default();
            for entry in &self.category_program_results {
                writer.put(u32::from(entry.category), 16);
                writer.put(bits(entry.result, 4, "category result")?, 4);
                writer.put(0, 4);
            }
            tlv(&mut out, CATEGORY_RESULTS, &writer.finish())?;
        }
        if let Some(status) = self.message_status {
            tlv(
                &mut out,
                MESSAGE_STATUS,
                &[((bits(status.error_class, 2, "error class")? << 6)
                    | bits(status.code, 6, "message status")?) as u8],
            )?;
        }
        for (id, value) in &self.unknown {
            if *id <= TP_FAILURE {
                return Err(SmsCodecError::DuplicateParameter(*id));
            }
            tlv(&mut out, *id, value)?;
        }
        let mut ordered = records(&out)?;
        ordered.sort_by_key(|record| record.0);
        let mut result = Vec::new();
        for (id, value) in ordered {
            tlv(&mut result, id, value)?;
        }
        super::wire::length("bearer data", result.len())?;
        Ok(result)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, SmsCodecError> {
        use subparameter::*;
        let mut bearer = Self::default();
        let mut seen = std::collections::HashSet::new();
        for (id, value) in records(bytes)? {
            if !seen.insert(id) {
                return Err(SmsCodecError::DuplicateParameter(id));
            }
            match id {
                MESSAGE_IDENTIFIER => {
                    exact(value, 3)?;
                    let mut reader = Reader::new(value);
                    bearer.message_type = Some(MessageType::try_from(reader.get(4)? as u8)?);
                    bearer.message_id = reader.get(16)? as u16;
                    bearer.header_ind = reader.get(1)? != 0;
                }
                USER_DATA => bearer.user_data = Some(EncodedUserData::decode(value)?),
                USER_RESPONSE => bearer.user_response_code = Some(octet(value)?),
                TIMESTAMP => bearer.timestamp = Some(SmsTimestamp::decode(value)?),
                VALIDITY_ABSOLUTE => bearer.validity_absolute = Some(SmsTimestamp::decode(value)?),
                VALIDITY_RELATIVE => bearer.validity_relative = Some(octet(value)?),
                DEFERRED_ABSOLUTE => bearer.deferred_absolute = Some(SmsTimestamp::decode(value)?),
                DEFERRED_RELATIVE => bearer.deferred_relative = Some(octet(value)?),
                PRIORITY => bearer.priority = Some(Priority::try_from(octet(value)? >> 6)?),
                PRIVACY => bearer.privacy = Some(Privacy::try_from(octet(value)? >> 6)?),
                REPLY_OPTION => {
                    let value = octet(value)?;
                    bearer.reply_option = Some(ReplyOption {
                        user_ack: value & 0x80 != 0,
                        delivery_ack: value & 0x40 != 0,
                        read_ack: value & 0x20 != 0,
                        report: value & 0x10 != 0,
                    });
                }
                NUMBER_OF_MESSAGES => bearer.number_of_messages = Some(bcd(octet(value)?)?),
                ALERT => bearer.alert_priority = Some(AlertPriority::try_from(octet(value)? >> 6)?),
                LANGUAGE => bearer.language = Some(octet(value)?),
                CALLBACK => bearer.callback_number = Some(CallbackNumber::decode(value)?),
                DISPLAY => bearer.display_mode = Some(DisplayMode::try_from(octet(value)? >> 6)?),
                MULTIPLE_ENCODING => {
                    let mut reader = Reader::new(value);
                    while reader.remaining() >= 13 {
                        bearer
                            .multi_encoding
                            .push(EncodedUserData::read(&mut reader, false)?);
                    }
                }
                DEPOSIT_INDEX => {
                    exact(value, 2)?;
                    bearer.deposit_index = Some(u16::from_be_bytes([value[0], value[1]]));
                }
                CATEGORY_PROGRAM => {
                    bearer.category_program_data = Some(CategoryProgramData::decode(value)?)
                }
                CATEGORY_RESULTS => {
                    if !value.len().is_multiple_of(3) {
                        return Err(SmsCodecError::Truncated);
                    }
                    for item in value.chunks_exact(3) {
                        bearer.category_program_results.push(CategoryProgramResult {
                            category: u16::from_be_bytes([item[0], item[1]]),
                            result: item[2] >> 4,
                        });
                    }
                }
                MESSAGE_STATUS => {
                    let value = octet(value)?;
                    bearer.message_status = Some(MessageStatus {
                        error_class: value >> 6,
                        code: value & 0x3f,
                    });
                }
                TP_FAILURE => bearer.tp_failure_cause = Some(octet(value)?),
                _ => bearer.unknown.push((id, value.to_vec())),
            }
        }
        Ok(bearer)
    }
}

impl CallbackNumber {
    fn encode(&self) -> Result<Vec<u8>, SmsCodecError> {
        let address = super::transport::SmsAddress::new(&self.digits)?;
        let ascii = address.digit_mode_ascii;
        let mut writer = Writer::default();
        writer.put(u32::from(ascii), 1);
        if ascii {
            writer.put(bits(self.number_type, 3, "number type")?, 3);
            writer.put(bits(self.number_plan, 4, "number plan")?, 4);
        }
        writer.put(
            u32::from(super::wire::length("callback number", self.digits.len())?),
            8,
        );
        address.write_digits(&mut writer)?;
        Ok(writer.finish())
    }
    fn decode(bytes: &[u8]) -> Result<Self, SmsCodecError> {
        let mut reader = Reader::new(bytes);
        let ascii = reader.get(1)? != 0;
        let (number_type, number_plan) = if ascii {
            (reader.get(3)? as u8, reader.get(4)? as u8)
        } else {
            (0, 0)
        };
        let count = reader.get(8)? as u8;
        Ok(Self {
            digits: super::transport::SmsAddress::read_digits(&mut reader, ascii, count)?,
            number_type,
            number_plan,
        })
    }
}

impl CategoryProgramData {
    fn encode(&self) -> Result<Vec<u8>, SmsCodecError> {
        let mut writer = Writer::default();
        writer.put(u32::from(self.encoding.code()), 5);
        for entry in &self.categories {
            writer.put(bits(entry.operation, 4, "category operation")?, 4);
            writer.put(u32::from(entry.category), 16);
            writer.put(u32::from(entry.language), 8);
            writer.put(u32::from(entry.max_messages), 8);
            writer.put(bits(entry.alert, 4, "category alert")?, 4);
            let data = super::text::encode_text(self.encoding, &entry.name)?;
            writer.put(u32::from(data.num_fields), 8);
            writer.append(&data.chari, data.chari_bits);
        }
        Ok(writer.finish())
    }
    fn decode(bytes: &[u8]) -> Result<Self, SmsCodecError> {
        let mut reader = Reader::new(bytes);
        let encoding = super::MsgEncoding::from_code(reader.get(5)? as u8);
        let mut categories = Vec::new();
        while reader.remaining() >= 48 {
            let operation = reader.get(4)? as u8;
            let category = reader.get(16)? as u16;
            let language = reader.get(8)? as u8;
            let max_messages = reader.get(8)? as u8;
            let alert = reader.get(4)? as u8;
            let count = reader.get(8)? as u8;
            let mut header = Writer::default();
            header.put(u32::from(encoding.code()), 5);
            header.put(u32::from(count), 8);
            let width = match encoding {
                super::MsgEncoding::Ascii7 | super::MsgEncoding::Ia5 | super::MsgEncoding::Gsm7 => {
                    7
                }
                super::MsgEncoding::Unicode => 16,
                _ => 8,
            };
            let char_bits = usize::from(count) * width;
            let char_bits = if encoding == super::MsgEncoding::Gsm7 {
                char_bits.div_ceil(8) * 8
            } else {
                char_bits
            };
            let chars = reader.take(char_bits)?;
            header.append(&chars, char_bits);
            let name = EncodedUserData::decode(&header.finish())?.text();
            categories.push(CategoryProgram {
                operation,
                category,
                language,
                max_messages,
                alert,
                name,
            });
        }
        Ok(Self {
            encoding,
            categories,
        })
    }
}
