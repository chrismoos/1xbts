#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SmsCodecError {
    #[error("SMS {field} is too long ({actual}, maximum {max})")]
    FieldTooLong {
        field: &'static str,
        actual: usize,
        max: usize,
    },
    #[error("Truncated SMS parameter")]
    Truncated,
    #[error("Invalid SMS {field}: {value}")]
    InvalidField { field: &'static str, value: u32 },
    #[error("Invalid SMS timestamp")]
    InvalidTimestamp,
    #[error("Character {character:?} cannot be encoded as {encoding:?}")]
    Unencodable {
        encoding: super::MsgEncoding,
        character: char,
    },
    #[error("Unsupported SMS encoding {0}")]
    UnsupportedEncoding(u8),
    #[error("Duplicate SMS parameter {0:#04x}")]
    DuplicateParameter(u8),
    #[error("SMS requires more than {max} parts")]
    TooManySegments { max: usize },
    #[error("Multipart SMS is disabled")]
    MultipartDisabled,
}
