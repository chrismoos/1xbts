use crate::config::{ConcatPolicy, TextEncoding, UnencodablePolicy};
use cdma_common::sms::{MsgEncoding, SmsCodecError, segment::ConcatMethod, text::fits};

pub struct EncodingChoice {
    pub encoding: MsgEncoding,
    pub text: String,
    pub degraded: bool,
}
pub fn choose_encoding(
    text: &str,
    selection: TextEncoding,
    unencodable: UnencodablePolicy,
) -> Result<EncodingChoice, SmsCodecError> {
    let encoding = match selection {
        TextEncoding::Auto if fits(MsgEncoding::Ascii7, text) => MsgEncoding::Ascii7,
        TextEncoding::Auto | TextEncoding::Unicode => MsgEncoding::Unicode,
        TextEncoding::Ascii => MsgEncoding::Ascii7,
        TextEncoding::Latin => MsgEncoding::Latin,
        TextEncoding::Gsm7 => MsgEncoding::Gsm7,
    };
    if let Some(character) = text.chars().find(|ch| !fits(encoding, &ch.to_string())) {
        if unencodable == UnencodablePolicy::Reject {
            return Err(SmsCodecError::Unencodable {
                encoding,
                character,
            });
        }
        let text = text
            .chars()
            .map(|ch| {
                let character = ch.to_string();
                if fits(encoding, &character) {
                    character
                } else {
                    transliterate(&character)
                }
            })
            .collect();
        return Ok(EncodingChoice {
            encoding,
            text,
            degraded: true,
        });
    }
    Ok(EncodingChoice {
        encoding,
        text: text.to_owned(),
        degraded: false,
    })
}
pub fn choose_concat(policy: ConcatPolicy) -> ConcatMethod {
    match policy {
        ConcatPolicy::Header => ConcatMethod::Header,
        ConcatPolicy::TextPrefix => ConcatMethod::TextPrefix,
        ConcatPolicy::Off => ConcatMethod::None,
    }
}

fn transliterate(text: &str) -> String {
    let groups = [
        ('A', "ÀÁÂÃÄÅĀĂĄ"),
        ('a', "àáâãäåāăą"),
        ('C', "ÇĆĈĊČ"),
        ('c', "çćĉċč"),
        ('D', "ÐĎĐ"),
        ('d', "ðďđ"),
        ('E', "ÈÉÊËĒĔĖĘĚ"),
        ('e', "èéêëēĕėęě"),
        ('G', "ĜĞĠĢ"),
        ('g', "ĝğġģ"),
        ('H', "ĤĦ"),
        ('h', "ĥħ"),
        ('I', "ÌÍÎÏĨĪĬĮİ"),
        ('i', "ìíîïĩīĭįı"),
        ('J', "Ĵ"),
        ('j', "ĵ"),
        ('K', "Ķ"),
        ('k', "ķĸ"),
        ('L', "ĹĻĽĿŁ"),
        ('l', "ĺļľŀł"),
        ('N', "ÑŃŅŇŊ"),
        ('n', "ñńņňŋ"),
        ('O', "ÒÓÔÕÖØŌŎŐ"),
        ('o', "òóôõöøōŏő"),
        ('R', "ŔŖŘ"),
        ('r', "ŕŗř"),
        ('S', "ŚŜŞŠ"),
        ('s', "śŝşšſ"),
        ('T', "ŢŤŦ"),
        ('t', "ţťŧ"),
        ('U', "ÙÚÛÜŨŪŬŮŰŲ"),
        ('u', "ùúûüũūŭůűų"),
        ('W', "Ŵ"),
        ('w', "ŵ"),
        ('Y', "ÝŶŸ"),
        ('y', "ýÿŷ"),
        ('Z', "ŹŻŽ"),
        ('z', "źżž"),
    ];
    let mut out = String::new();
    for ch in text.chars() {
        if fits(MsgEncoding::Ascii7, &ch.to_string()) {
            out.push(ch);
            continue;
        }
        if let Some((ascii, _)) = groups.iter().find(|(_, letters)| letters.contains(ch)) {
            out.push(*ascii);
            continue;
        }
        out.push_str(match ch {
            'Æ' => "AE",
            'æ' => "ae",
            'Œ' => "OE",
            'œ' => "oe",
            'ß' => "ss",
            'Þ' => "TH",
            'þ' => "th",
            '‘' | '’' | '‚' => "'",
            '“' | '”' | '„' => "\"",
            '–' | '—' | '−' => "-",
            '…' => "...",
            '\u{a0}' => " ",
            _ => "?",
        });
    }
    out
}

impl TryFrom<i32> for crate::config::TextEncoding {
    type Error = SmsCodecError;
    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match crate::proto::SmsTextEncoding::try_from(value) {
            Ok(crate::proto::SmsTextEncoding::Auto) => Ok(Self::Auto),
            Ok(crate::proto::SmsTextEncoding::Ascii) => Ok(Self::Ascii),
            Ok(crate::proto::SmsTextEncoding::Latin) => Ok(Self::Latin),
            Ok(crate::proto::SmsTextEncoding::Unicode) => Ok(Self::Unicode),
            Ok(crate::proto::SmsTextEncoding::Gsm7) => Ok(Self::Gsm7),
            _ => Err(SmsCodecError::InvalidField {
                field: "text encoding",
                value: value as u32,
            }),
        }
    }
}
impl From<crate::config::TextEncoding> for i32 {
    fn from(value: crate::config::TextEncoding) -> Self {
        match value {
            crate::config::TextEncoding::Auto => crate::proto::SmsTextEncoding::Auto as i32,
            crate::config::TextEncoding::Ascii => crate::proto::SmsTextEncoding::Ascii as i32,
            crate::config::TextEncoding::Latin => crate::proto::SmsTextEncoding::Latin as i32,
            crate::config::TextEncoding::Unicode => crate::proto::SmsTextEncoding::Unicode as i32,
            crate::config::TextEncoding::Gsm7 => crate::proto::SmsTextEncoding::Gsm7 as i32,
        }
    }
}

impl TryFrom<i32> for crate::config::ConcatPolicy {
    type Error = SmsCodecError;
    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match crate::proto::SmsConcatMethod::try_from(value) {
            Ok(crate::proto::SmsConcatMethod::Header) => Ok(Self::Header),
            Ok(crate::proto::SmsConcatMethod::TextPrefix) => Ok(Self::TextPrefix),
            Ok(crate::proto::SmsConcatMethod::Off) => Ok(Self::Off),
            _ => Err(SmsCodecError::InvalidField {
                field: "concatenation method",
                value: value as u32,
            }),
        }
    }
}
impl From<crate::config::ConcatPolicy> for i32 {
    fn from(value: crate::config::ConcatPolicy) -> Self {
        match value {
            crate::config::ConcatPolicy::Header => crate::proto::SmsConcatMethod::Header as i32,
            crate::config::ConcatPolicy::TextPrefix => {
                crate::proto::SmsConcatMethod::TextPrefix as i32
            }
            crate::config::ConcatPolicy::Off => crate::proto::SmsConcatMethod::Off as i32,
        }
    }
}

impl TryFrom<i32> for crate::config::UnencodablePolicy {
    type Error = SmsCodecError;
    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match crate::proto::SmsUnencodablePolicy::try_from(value) {
            Ok(crate::proto::SmsUnencodablePolicy::Reject) => Ok(Self::Reject),
            Ok(crate::proto::SmsUnencodablePolicy::Replace) => Ok(Self::Replace),
            _ => Err(SmsCodecError::InvalidField {
                field: "unencodable policy",
                value: value as u32,
            }),
        }
    }
}
impl From<crate::config::UnencodablePolicy> for i32 {
    fn from(value: crate::config::UnencodablePolicy) -> Self {
        match value {
            crate::config::UnencodablePolicy::Reject => {
                crate::proto::SmsUnencodablePolicy::Reject as i32
            }
            crate::config::UnencodablePolicy::Replace => {
                crate::proto::SmsUnencodablePolicy::Replace as i32
            }
        }
    }
}
