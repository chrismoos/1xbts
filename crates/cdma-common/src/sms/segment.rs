use super::{
    MsgEncoding, SmsCodecError,
    text::{field_count, fits},
    udh::{ConcatInfo, UserDataHeader},
};
use serde::{Deserialize, Serialize};

pub const DEFAULT_SEGMENT_OCTETS: usize = 140;
pub const DEFAULT_MAX_SEGMENTS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcatMethod {
    None,
    Header,
    TextPrefix,
}
#[derive(Debug, Clone)]
pub struct SegmentPolicy {
    pub segment_octets: usize,
    pub max_segments: usize,
}
impl Default for SegmentPolicy {
    fn default() -> Self {
        Self {
            segment_octets: DEFAULT_SEGMENT_OCTETS,
            max_segments: DEFAULT_MAX_SEGMENTS,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSegment {
    pub text: String,
    pub header: Option<UserDataHeader>,
}

pub fn segment_text(
    text: &str,
    encoding: MsgEncoding,
    method: ConcatMethod,
    policy: &SegmentPolicy,
    reference: u16,
) -> Result<Vec<TextSegment>, SmsCodecError> {
    if policy.segment_octets == 0
        || policy.segment_octets > 200
        || policy.max_segments == 0
        || policy.max_segments > usize::from(u8::MAX)
    {
        return Err(SmsCodecError::InvalidField {
            field: "segment policy",
            value: policy.segment_octets as u32,
        });
    }
    if !fits(encoding, text) {
        return super::text::encode_text(encoding, text).map(|_| Vec::new());
    }
    let width = match encoding {
        MsgEncoding::Ascii7 | MsgEncoding::Ia5 | MsgEncoding::Gsm7 => 7,
        MsgEncoding::Unicode => 16,
        MsgEncoding::Latin => 8,
        _ => return Err(SmsCodecError::UnsupportedEncoding(encoding.code())),
    };
    let single_fields = (policy.segment_octets * 8 / width).min(usize::from(u8::MAX));
    if field_count(encoding, text) <= single_fields {
        return Ok(vec![TextSegment {
            text: text.to_string(),
            header: None,
        }]);
    }
    if method == ConcatMethod::None {
        return Err(SmsCodecError::MultipartDisabled);
    }
    let header_octets = if reference > u16::from(u8::MAX) { 7 } else { 6 };
    let mut expected_total = 2;
    loop {
        let mut parts = Vec::new();
        let mut remaining = text;
        while !remaining.is_empty() {
            if parts.len() == policy.max_segments {
                return Err(SmsCodecError::TooManySegments {
                    max: policy.max_segments,
                });
            }
            let prefix = if method == ConcatMethod::TextPrefix {
                format!("({}/{}) ", parts.len() + 1, expected_total)
            } else {
                String::new()
            };
            let overhead = if method == ConcatMethod::Header {
                (header_octets * 8usize).div_ceil(width)
            } else {
                field_count(encoding, &prefix)
            };
            let capacity = single_fields
                .checked_sub(overhead)
                .filter(|count| *count > 0)
                .ok_or(SmsCodecError::MultipartDisabled)?;
            let mut end = 0;
            let mut used = 0;
            for (offset, ch) in remaining.char_indices() {
                let cost = field_count(encoding, &ch.to_string());
                if used + cost > capacity {
                    break;
                }
                used += cost;
                end = offset + ch.len_utf8();
            }
            if end == 0 {
                return Err(SmsCodecError::MultipartDisabled);
            }
            if end < remaining.len()
                && let Some((offset, ch)) = remaining[..end]
                    .char_indices()
                    .rev()
                    .find(|(offset, ch)| *offset > 0 && ch.is_whitespace())
            {
                end = offset + ch.len_utf8();
            }
            let body = &remaining[..end];
            parts.push(TextSegment {
                text: format!("{prefix}{body}"),
                header: None,
            });
            remaining = &remaining[end..];
        }
        if method == ConcatMethod::TextPrefix && parts.len() != expected_total {
            expected_total = parts.len();
            continue;
        }
        if method == ConcatMethod::Header {
            let total = parts.len() as u8;
            for (index, part) in parts.iter_mut().enumerate() {
                part.header = Some(UserDataHeader::concatenation(ConcatInfo {
                    reference,
                    total,
                    sequence: (index + 1) as u8,
                })?);
            }
        }
        return Ok(parts);
    }
}
