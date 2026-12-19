use crate::{
    config::{TextOptions, TimestampPolicy},
    encoding::{choose_concat, choose_encoding},
    model::SmsSubmission,
};
use cdma_common::sms::{
    BearerData, EncodedUserData, MessageType, MsgEncoding, SmsCodecError, TELESERVICE_WAP,
    TELESERVICE_WEMT, TELESERVICE_WMT,
    bearer::{
        AlertPriority, CallbackNumber, DisplayMode, MessageStatus, Priority, Privacy, ReplyOption,
        SmsTimestamp,
    },
    segment::{SegmentPolicy, TextSegment, segment_text},
    text::encode_text_with_header,
};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MtSegment {
    pub message_id: u16,
    pub teleservice_id: u16,
    pub bearer_data: Vec<u8>,
}
#[derive(Debug)]
pub struct BuiltMessage {
    pub segments: Vec<MtSegment>,
    pub encoding: Option<MsgEncoding>,
    pub degraded: bool,
}

pub fn build_mt_segments(
    submission: &SmsSubmission,
    settings: &TextOptions,
) -> Result<BuiltMessage, SmsCodecError> {
    if !submission.metadata.mt_segments.is_empty() {
        return Ok(BuiltMessage {
            segments: submission.metadata.mt_segments.clone(),
            encoding: submission.metadata.mt_encoding.map(MsgEncoding::from_code),
            degraded: submission.metadata.degraded,
        });
    }
    let options = &submission.metadata.options;
    let kind = MessageType::try_from(submission.metadata.mt_message_type)?;
    let binary = submission.raw_user_data.as_ref();
    let choice = if binary.is_some() || options.category_program_data.is_some() {
        choose_encoding(
            "",
            crate::config::TextEncoding::Auto,
            crate::config::UnencodablePolicy::Reject,
        )?
    } else {
        choose_encoding(
            &submission.text,
            options.text_encoding.unwrap_or(settings.encoding),
            options.unencodable.unwrap_or(settings.unencodable),
        )?
    };
    let reference = u16::from(submission.sms_id.as_bytes()[2]);
    let binary_parts = binary
        .map(|bytes| {
            if submission.teleservice_id == Some(TELESERVICE_WAP) {
                cdma_common::sms::wdp::segment_datagram(
                    bytes,
                    crate::config::SEGMENT_OCTETS,
                    settings.max_segments,
                )
            } else {
                Ok(vec![bytes.clone()])
            }
        })
        .transpose()?;
    let parts = if let Some(parts) = &binary_parts {
        parts
            .iter()
            .map(|_| TextSegment {
                text: String::new(),
                header: None,
            })
            .collect()
    } else if binary.is_some()
        || kind != MessageType::Deliver
        || options.category_program_data.is_some()
    {
        vec![TextSegment {
            text: choice.text.clone(),
            header: None,
        }]
    } else {
        segment_text(
            &choice.text,
            choice.encoding,
            choose_concat(options.concat.unwrap_or(settings.concat)),
            &SegmentPolicy {
                segment_octets: crate::config::SEGMENT_OCTETS,
                max_segments: settings.max_segments,
            },
            reference,
        )?
    };
    let total = parts.len();
    let mut segments = Vec::new();
    for (index, part) in parts.into_iter().enumerate() {
        let teleservice_id = if part.header.is_some() {
            TELESERVICE_WEMT
        } else {
            submission.teleservice_id.unwrap_or(TELESERVICE_WMT)
        };
        let message_id = if kind == MessageType::Deliver {
            let bytes = submission.sms_id.as_bytes();
            u16::from_le_bytes([bytes[0], bytes[1]]).wrapping_add(index as u16)
        } else {
            options
                .origin_message_id
                .ok_or(SmsCodecError::InvalidField {
                    field: "acknowledged message ID",
                    value: 0,
                })?
        };
        let user_data = if let Some(parts) = &binary_parts {
            let preserved = submission
                .metadata
                .original_user_data
                .as_ref()
                .filter(|_| teleservice_id != TELESERVICE_WAP);
            Some(match preserved {
                Some(data) => data.clone(),
                None => EncodedUserData::octets(&parts[index])?,
            })
        } else if options.category_program_data.is_some() {
            None
        } else {
            Some(encode_text_with_header(
                choice.encoding,
                &part.text,
                part.header.as_ref(),
            )?)
        };
        let mut bearer = BearerData {
            message_type: Some(kind),
            message_id,
            header_ind: part.header.is_some() || options.header_ind,
            user_data,
            ..Default::default()
        };
        if teleservice_id != TELESERVICE_WAP {
            bearer.timestamp = timestamp(submission.created_at, settings)?;
            bearer.priority = options.priority.map(Priority::try_from).transpose()?;
            bearer.privacy = options.privacy.map(Privacy::try_from).transpose()?;
            bearer.callback_number =
                options
                    .callback_number
                    .as_ref()
                    .map(|digits| CallbackNumber {
                        digits: digits.clone(),
                        number_type: 0,
                        number_plan: 0,
                    });
            bearer.language = options.language;
            bearer.alert_priority = options
                .alert_priority
                .map(AlertPriority::try_from)
                .transpose()?;
            bearer.display_mode = options
                .display_mode
                .map(DisplayMode::try_from)
                .transpose()?;
            bearer.user_response_code = options.user_response_code;
            bearer.number_of_messages = options.number_of_messages;
            bearer.message_status = options.message_status;
            bearer.category_program_data = options.category_program_data.clone();
            if index + 1 == total && (options.user_ack_requested || options.read_ack_requested) {
                bearer.reply_option = Some(ReplyOption {
                    user_ack: options.user_ack_requested,
                    read_ack: options.read_ack_requested,
                    ..Default::default()
                });
            }
            if kind == MessageType::DeliveryAck && bearer.message_status.is_none() {
                bearer.message_status = Some(MessageStatus {
                    error_class: 0,
                    code: 2,
                });
            }
        }
        segments.push(MtSegment {
            message_id,
            teleservice_id,
            bearer_data: bearer.encode()?,
        });
    }
    Ok(BuiltMessage {
        segments,
        encoding: Some(if let Some(program) = &options.category_program_data {
            program.encoding
        } else if binary.is_some() {
            submission
                .metadata
                .original_user_data
                .as_ref()
                .filter(|_| submission.teleservice_id != Some(TELESERVICE_WAP))
                .map_or(MsgEncoding::Octet, |data| data.encoding)
        } else {
            choice.encoding
        }),
        degraded: binary.is_none() && options.category_program_data.is_none() && choice.degraded,
    })
}
fn timestamp(
    created: chrono::DateTime<chrono::Utc>,
    settings: &TextOptions,
) -> Result<Option<SmsTimestamp>, SmsCodecError> {
    let value = match settings.timestamp {
        TimestampPolicy::Off => return Ok(None),
        TimestampPolicy::Utc => created.naive_utc(),
        TimestampPolicy::Local => match settings.utc_offset_minutes {
            Some(minutes) => created
                .with_timezone(
                    &chrono::FixedOffset::east_opt(minutes * 60)
                        .ok_or(SmsCodecError::InvalidTimestamp)?,
                )
                .naive_local(),
            None => created.with_timezone(&chrono::Local).naive_local(),
        },
    };
    let value = SmsTimestamp::from_datetime(value);
    value.datetime()?;
    Ok(Some(value))
}

pub(crate) fn validate_mt_payload(
    number: &str,
    text: &str,
    teleservice_id: Option<u16>,
    raw: Option<&[u8]>,
    metadata: &crate::model::SmsMetadata,
    settings: &crate::config::TextOptions,
) -> Result<(), SmsCodecError> {
    let now = chrono::Utc::now();
    let submission = SmsSubmission {
        metadata: metadata.clone(),
        sms_id: uuid::Uuid::new_v4(),
        message_idempotency_key: None,
        originating_number: number.to_string(),
        destination_number: None,
        destination_esn: None,
        destination_imsi: None,
        originating_subscriber_id: None,
        destination_subscriber_id: None,
        text: text.to_string(),
        state: crate::model::SmsState::Accepted,
        failure_reason: None,
        created_at: now,
        updated_at: now,
        teleservice_id,
        raw_user_data: raw.map(<[u8]>::to_vec),
        from_interconnect: false,
    };
    let built = build_mt_segments(&submission, settings)?;
    for segment in built.segments {
        cdma_common::sms::TransportMessage::PointToPoint(cdma_common::sms::PointToPoint {
            teleservice_id: segment.teleservice_id,
            originating: Some(cdma_common::sms::SmsAddress::new(number)?),
            bearer_data: Some(segment.bearer_data),
            bearer_reply_seq: settings.request_transport_ack.then_some(0),
            ..Default::default()
        })
        .encode()?;
    }
    Ok(())
}
