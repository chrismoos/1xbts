use crate::{
    model::{BearerOptions, SmsMetadata},
    proto,
};
use cdma_common::sms::{
    MsgEncoding, SmsCodecError,
    bearer::{
        AlertPriority, CategoryProgram, CategoryProgramData, DisplayMode, MessageStatus, Priority,
        Privacy,
    },
};
use chrono::{DateTime, Utc};

const CATEGORY_CLEAR_ALL: u32 = 2;
const CATEGORY_HIGH_ALERT_REPEAT: u32 = 11;

fn category_value(value: u32, maximum: u32, field: &'static str) -> Result<u8, SmsCodecError> {
    if value > maximum {
        return Err(SmsCodecError::InvalidField { field, value });
    }
    Ok(value as u8)
}

fn octet(value: Option<u32>, field: &'static str) -> Result<Option<u8>, SmsCodecError> {
    value
        .map(|value| u8::try_from(value).map_err(|_| SmsCodecError::InvalidField { field, value }))
        .transpose()
}
fn timestamp(
    value: &Option<prost_types::Timestamp>,
) -> Result<Option<DateTime<Utc>>, SmsCodecError> {
    value
        .as_ref()
        .map(|value| {
            let nanos = u32::try_from(value.nanos).map_err(|_| SmsCodecError::InvalidTimestamp)?;
            DateTime::from_timestamp(value.seconds, nanos).ok_or(SmsCodecError::InvalidTimestamp)
        })
        .transpose()
}
fn wire_timestamp(value: Option<DateTime<Utc>>) -> Option<prost_types::Timestamp> {
    value.map(|value| prost_types::Timestamp {
        seconds: value.timestamp(),
        nanos: value.timestamp_subsec_nanos() as i32,
    })
}

pub fn metadata_from_options(
    value: Option<&proto::BearerOptions>,
) -> Result<SmsMetadata, SmsCodecError> {
    let Some(value) = value else {
        return Ok(SmsMetadata::default());
    };
    let priority = octet(value.priority, "priority")?;
    priority.map(Priority::try_from).transpose()?;
    let privacy = octet(value.privacy, "privacy")?;
    privacy.map(Privacy::try_from).transpose()?;
    let alert_priority = octet(value.alert_priority, "alert priority")?;
    alert_priority.map(AlertPriority::try_from).transpose()?;
    let display_mode = octet(value.display_mode, "display mode")?;
    display_mode.map(DisplayMode::try_from).transpose()?;
    let origin_message_id = value
        .origin_message_id
        .map(|value| {
            u16::try_from(value).map_err(|_| SmsCodecError::InvalidField {
                field: "message ID",
                value,
            })
        })
        .transpose()?;
    let message_status = match (value.message_status_class, value.message_status_code) {
        (Some(class), Some(code)) if class <= 3 && code <= 63 => Some(MessageStatus {
            error_class: class as u8,
            code: code as u8,
        }),
        (None, None) => None,
        _ => {
            return Err(SmsCodecError::InvalidField {
                field: "message status",
                value: value.message_status_code.unwrap_or(0),
            });
        }
    };
    let category_program_data = if value.categories.is_empty() {
        None
    } else {
        Some(CategoryProgramData {
            encoding: MsgEncoding::from_code(
                octet(value.category_encoding, "category encoding")?
                    .unwrap_or(MsgEncoding::Ascii7.code()),
            ),
            categories: value
                .categories
                .iter()
                .map(|entry| {
                    Ok(CategoryProgram {
                        operation: category_value(
                            entry.operation,
                            CATEGORY_CLEAR_ALL,
                            "category operation",
                        )?,
                        category: u16::try_from(entry.category).map_err(|_| {
                            SmsCodecError::InvalidField {
                                field: "category",
                                value: entry.category,
                            }
                        })?,
                        language: u8::try_from(entry.language).map_err(|_| {
                            SmsCodecError::InvalidField {
                                field: "language",
                                value: entry.language,
                            }
                        })?,
                        max_messages: u8::try_from(entry.max_messages).map_err(|_| {
                            SmsCodecError::InvalidField {
                                field: "maximum messages",
                                value: entry.max_messages,
                            }
                        })?,
                        alert: category_value(
                            entry.alert,
                            CATEGORY_HIGH_ALERT_REPEAT,
                            "alert option",
                        )?,
                        name: entry.name.clone(),
                    })
                })
                .collect::<Result<_, SmsCodecError>>()?,
        })
    };
    Ok(SmsMetadata {
        options: BearerOptions {
            text_encoding: value
                .text_encoding
                .map(crate::config::TextEncoding::try_from)
                .transpose()?,
            concat: value
                .concat
                .map(crate::config::ConcatPolicy::try_from)
                .transpose()?,
            unencodable: value
                .unencodable
                .map(crate::config::UnencodablePolicy::try_from)
                .transpose()?,
            priority,
            privacy,
            callback_number: value.callback_number.clone(),
            language: octet(value.language, "language")?,
            alert_priority,
            display_mode,
            user_ack_requested: value.user_ack_requested,
            read_ack_requested: value.read_ack_requested,
            delivery_ack_requested: value.delivery_ack_requested,
            user_response_code: octet(value.user_response_code, "user response code")?,
            number_of_messages: value
                .number_of_messages
                .map(|count| count.min(u32::from(cdma_common::sms::MAX_VMN_MESSAGE_COUNT)) as u8),
            origin_message_id,
            message_status,
            header_ind: value.header_ind,
            category_program_data,
        },
        expires_at: timestamp(&value.expires_at)?,
        not_before: timestamp(&value.not_before)?,
        ..Default::default()
    })
}
pub fn options_to_proto(metadata: &SmsMetadata) -> proto::BearerOptions {
    let options = &metadata.options;
    proto::BearerOptions {
        text_encoding: options.text_encoding.map(i32::from),
        concat: options.concat.map(i32::from),
        unencodable: options.unencodable.map(i32::from),
        priority: options.priority.map(u32::from),
        privacy: options.privacy.map(u32::from),
        callback_number: options.callback_number.clone(),
        language: options.language.map(u32::from),
        alert_priority: options.alert_priority.map(u32::from),
        display_mode: options.display_mode.map(u32::from),
        user_ack_requested: options.user_ack_requested,
        read_ack_requested: options.read_ack_requested,
        delivery_ack_requested: options.delivery_ack_requested,
        user_response_code: options.user_response_code.map(u32::from),
        number_of_messages: options.number_of_messages.map(u32::from),
        origin_message_id: options.origin_message_id.map(u32::from),
        expires_at: wire_timestamp(metadata.expires_at),
        not_before: wire_timestamp(metadata.not_before),
        message_status_class: options
            .message_status
            .map(|status| u32::from(status.error_class)),
        message_status_code: options.message_status.map(|status| u32::from(status.code)),
        header_ind: options.header_ind,
        categories: options
            .category_program_data
            .as_ref()
            .map(|program| {
                program
                    .categories
                    .iter()
                    .map(|entry| proto::CategoryProgram {
                        operation: u32::from(entry.operation),
                        category: u32::from(entry.category),
                        language: u32::from(entry.language),
                        max_messages: u32::from(entry.max_messages),
                        alert: u32::from(entry.alert),
                        name: entry.name.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        category_encoding: options
            .category_program_data
            .as_ref()
            .map(|program| u32::from(program.encoding.code())),
    }
}

pub fn metadata_from_bearer(
    bearer: &cdma_common::sms::BearerData,
    settings: &crate::config::TextOptions,
    now: DateTime<Utc>,
) -> Result<SmsMetadata, SmsCodecError> {
    let reply = bearer.reply_option.clone().unwrap_or_default();
    let expires_at = if let Some(absolute) = bearer.validity_absolute {
        Some(absolute_time(absolute, settings)?)
    } else {
        bearer
            .validity_relative
            .and_then(|value| relative_seconds(value, crate::config::IMMEDIATE_TTL_SECS))
            .map(|seconds| now + chrono::Duration::seconds(seconds))
    };
    let not_before = if let Some(absolute) = bearer.deferred_absolute {
        Some(absolute_time(absolute, settings)?)
    } else {
        bearer
            .deferred_relative
            .and_then(|value| relative_seconds(value, 0))
            .map(|seconds| now + chrono::Duration::seconds(seconds))
    };
    Ok(SmsMetadata {
        original_user_data: bearer.user_data.clone(),
        category_results: bearer.category_program_results.clone(),
        options: BearerOptions {
            priority: bearer.priority.map(|value| value as u8),
            privacy: bearer.privacy.map(|value| value as u8),
            callback_number: bearer
                .callback_number
                .as_ref()
                .map(|callback| callback.digits.clone()),
            language: bearer.language,
            alert_priority: bearer.alert_priority.map(|value| value as u8),
            display_mode: bearer.display_mode.map(|value| value as u8),
            user_ack_requested: reply.user_ack,
            read_ack_requested: reply.read_ack,
            delivery_ack_requested: reply.delivery_ack,
            user_response_code: bearer.user_response_code,
            number_of_messages: bearer.number_of_messages,
            origin_message_id: Some(bearer.message_id),
            message_status: bearer.message_status,
            header_ind: bearer.header_ind,
            category_program_data: None,
            ..Default::default()
        },
        expires_at,
        not_before,
        mo_encoding: bearer.user_data.as_ref().map(|data| data.encoding.code()),
        mt_message_type: match bearer.message_type {
            Some(cdma_common::sms::MessageType::UserAck) => 5,
            Some(cdma_common::sms::MessageType::ReadAck) => 6,
            _ => 1,
        },
        ..Default::default()
    })
}
fn absolute_time(
    value: cdma_common::sms::bearer::SmsTimestamp,
    settings: &crate::config::TextOptions,
) -> Result<DateTime<Utc>, SmsCodecError> {
    use chrono::TimeZone;
    let value = value.datetime()?;
    if settings.timestamp == crate::config::TimestampPolicy::Utc {
        return Ok(value.and_utc());
    }
    match settings.utc_offset_minutes {
        Some(minutes) => chrono::FixedOffset::east_opt(minutes * 60)
            .ok_or(SmsCodecError::InvalidTimestamp)?
            .from_local_datetime(&value)
            .single()
            .map(|time| time.with_timezone(&Utc))
            .ok_or(SmsCodecError::InvalidTimestamp),
        None => chrono::Local
            .from_local_datetime(&value)
            .single()
            .map(|time| time.with_timezone(&Utc))
            .ok_or(SmsCodecError::InvalidTimestamp),
    }
}
fn relative_seconds(value: u8, immediate: i64) -> Option<i64> {
    match value {
        0..=143 => Some((i64::from(value) + 1) * 5 * 60),
        144..=167 => Some(12 * 60 * 60 + (i64::from(value) - 143) * 30 * 60),
        168..=196 => Some((i64::from(value) - 166) * 24 * 60 * 60),
        197..=244 => Some((i64::from(value) - 192) * 7 * 24 * 60 * 60),
        246 => Some(immediate),
        _ => None,
    }
}
