use async_trait::async_trait;
use uuid::Uuid;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IncomingSms {
    pub header_ind: bool,
    pub concat: Option<ConcatPart>,
    pub priority: Option<u8>,
    pub callback_number: Option<String>,
    pub source: String,
    pub destination: String,
    pub text: String,
    /// User Data octets for the specified C.S0015 teleservice.
    pub bearer_data: Option<Vec<u8>>,
    pub teleservice: Option<u16>,
}

#[async_trait]
pub trait MtSink: Send + Sync {
    async fn deliver(&self, message: IncomingSms) -> Result<Uuid, MtAcceptError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConcatPart {
    pub reference: u16,
    pub total: u8,
    pub sequence: u8,
}

#[derive(Debug)]
pub enum MtAcceptError {
    InvalidPayload(String),
    Storage(String),
}

impl std::fmt::Display for MtAcceptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPayload(reason) | Self::Storage(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for MtAcceptError {}
