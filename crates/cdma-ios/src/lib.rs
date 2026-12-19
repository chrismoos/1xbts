//! A1/IOS signaling codec primitives between the BSC and MSC.

use std::fmt::{Display, Formatter};

/// A1 message encoding and decoding (TIA/EIA/IS-2001).
pub mod a1_message;
/// `FemtoInterfaceMsg` A1-over-SIP body codec (3GPP2 X.S0059-200 §8.1.1.2).
pub mod femto_interface_msg;
/// Conversion between A1 MS Information Records and air information record lists.
pub mod info_records;
/// A1 call-control procedures (origination, paging, assignment, release).
pub mod procedures;

pub mod sua;
/// Well-known A1 port and address constants.
pub mod transport;
/// Strongly-typed A1 information element structs.
pub mod typed;
/// RTP voice bearer management for BSC–voice-gateway media paths.
pub mod voice_bearer;

/// Errors returned by the A1 codec helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    EmptyMessage,
    UnknownMessageType(u8),
    UnknownInformationElement(u8),
    Truncated {
        needed: usize,
        actual: usize,
    },
    InvalidLength {
        expected: usize,
        actual: usize,
    },
    InvalidValue {
        context: &'static str,
        reason: &'static str,
    },
    ReservedValue {
        context: &'static str,
        value: u8,
    },
    DuplicateElement {
        message_type: u8,
        id: u8,
    },
    MissingRequiredElement {
        message_type: u8,
        id: u8,
    },
}

/// Result type used by the `cdma-ios` crate.
pub type Result<T> = std::result::Result<T, Error>;

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

pub use a1_message::{A1TransportError, EncodedA1Message};
pub use procedures::{
    BsServiceProcedure, BsServiceState, BsServiceTimer, CallControlProcedure, CallControlState,
    CallControlTimer, EngineEvent, EngineTimer, MobilityManagementProcedure,
    MobilityManagementState, MobilityManagementTimer, ProcedureDirection, ProcedureEngine,
    ProcedureError, ProcedureMessage, SourceHandoffProcedure, SourceHandoffState,
    SourceHandoffTimer, TargetHandoffProcedure, TargetHandoffState, TargetHandoffTimer,
    TimerAction, Transition,
};
pub use typed::{
    A1Frame,
    A2pBearerFormatParams,
    A2pBearerSessionParams,
    AUTHENTICATION_EVENT_PARAMETERS_NOT_RECEIVED,
    AUTHENTICATION_EVENT_RANDC_MISMATCH,
    // ADDS messages (A.S0001 §6.1.7)
    AddsDeliverAckMessage,
    AddsDeliverMessage,
    AddsPageAckMessage,
    AddsPageMessage,
    AddsTransferAckMessage,
    AddsTransferMessage,
    AddsUserPart,
    AlertWithInformationMessage,
    AssignmentCompleteMessage,
    AssignmentFailureMessage,
    AssignmentRequestMessage,
    AuthSignatureType,
    AuthenticationChallengeParameter,
    AuthenticationConfirmationParameter,
    AuthenticationData,
    AuthenticationEvent,
    AuthenticationParameterCount,
    AuthenticationRequestBsmapMessage,
    AuthenticationRequestDtapMessage,
    AuthenticationRequestMessage,
    AuthenticationResponseBsmapMessage,
    AuthenticationResponseDtapMessage,
    AuthenticationResponseMessage,
    AuthenticationResponseParameter,
    BaseStationChallengeMessage,
    BaseStationChallengeResponseMessage,
    BearerFormatEntry,
    BroadcastAddress,
    BsServiceRequestMessage,
    BsServiceResponseMessage,
    CAUSE_AUTHENTICATION_FAILURE,
    CalledPartyBcdNumber,
    CallingPartyAsciiNumber,
    Cause,
    CauseLayer3,
    CellId,
    CellIdentifierList,
    ChannelNumber,
    ChannelType,
    CircuitIdentityCode,
    CircuitIdentityCodeExtension,
    ClassmarkInformationType2,
    ClearCommandMessage,
    ClearCompleteMessage,
    ClearRequestMessage,
    CmServiceRequestMessage,
    CmServiceType,
    CompleteLayer3InformationMessage,
    ConnectMessage,
    EncryptionInformation,
    EncryptionParameter,
    ExtendedHandoffDirectionParameters,
    FeatureNotificationAckMessage,
    FeatureNotificationMessage,
    FlashWithInformationAckMessage,
    FlashWithInformationMessage,
    HandoffCdmaServingOneWayDelay,
    HandoffCellIdentifier,
    HandoffCellIdentifierList,
    HandoffCommandMessage,
    HandoffCommencedMessage,
    HandoffCompleteMessage,
    HandoffDownlinkRadioEnvironment,
    HandoffDownlinkRadioEnvironmentRecord,
    HandoffFailureMessage,
    HandoffPerformedMessage,
    HandoffPowerLevel,
    HandoffRequestAcknowledgeMessage,
    HandoffRequestMessage,
    HandoffRequiredMessage,
    HandoffRequiredRejectMessage,
    HardHandoffParameters,
    Is95ChannelEntry,
    Is95ChannelIdentity,
    Is95MsMeasuredChannelIdentity,
    Is2000ChannelEntry,
    Is2000ChannelIdentity,
    Is2000MobileCapabilities,
    Is2000NonNegotiableServiceConfigurationRecord,
    Is2000PhysicalChannelType,
    Is2000RedirectionRecord,
    Is2000ServiceConfigurationRecord,
    Layer3Information,
    LocationAreaIdentification,
    LocationUpdatingAcceptMessage,
    LocationUpdatingRejectMessage,
    LocationUpdatingRequestMessage,
    MobileIdentity,
    MsInformationRecord,
    MsInformationRecords,
    PacaTimestamp,
    PagingRequestMessage,
    PagingResponseMessage,
    ParameterUpdateConfirmMessage,
    ParameterUpdateRequestMessage,
    PdsnIpAddress,
    Priority,
    PrivacyModeCommandMessage,
    PrivacyModeCompleteMessage,
    ProgressMessage,
    ProtocolType,
    QualityOfServiceParameters,
    REJECT_CAUSE_CONGESTION,
    REJECT_CAUSE_ILLEGAL_MS,
    REJECT_CAUSE_IMSI_UNKNOWN_IN_HLR,
    REJECT_CAUSE_NETWORK_FAILURE,
    REJECT_CAUSE_ROAMING_NOT_ALLOWED,
    RadioEnvironmentAndResources,
    RandomNumberType,
    RegistrationType,
    RejectCause,
    RfChannelIdentity,
    ServiceOption,
    ServiceRedirectionInfo,
    ServiceRedirectionMessage,
    Sid,
    Signal,
    SlotCycleIndex,
    SsdUpdateChallengeParameter,
    SsdUpdateRequestMessage,
    SsdUpdateResponseMessage,
    Tag,
    UserZoneId,
    UserZoneUpdateMessage,
    a1_frame_message_type,
    split_a1_frame,
};
pub use voice_bearer::{
    BearerEvent, BearerPayloadTypes, DtmfBearerEvent, EvrcFrameType, RtpSendState,
    VoiceBearerFormat, VoiceBearerFrame, VoiceBearerManager, VoiceBearerPayloadType,
};

/// Supported A1 message types used for dispatch.
///
/// The discriminants never appear on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageType {
    // BSMAP messages
    CompleteLayer3Information = 0x01,
    CmServiceRequest = 0x02,
    PagingRequest = 0x03,
    PagingResponse = 0x04,
    Connect = 0x0a,
    Progress = 0x0c,
    AssignmentRequest = 0x0f,
    AssignmentComplete = 0x10,
    AssignmentFailure = 0x11,
    ClearRequest = 0x14,
    ClearCommand = 0x15,
    ClearComplete = 0x16,
    AlertWithInformation = 0x18,
    BsServiceRequest = 0x1c,
    BsServiceResponse = 0x1d,
    UserZoneUpdate = 0x1e,
    ParameterUpdateRequest = 0x1f,
    ParameterUpdateConfirm = 0x20,
    PrivacyModeCommand = 0x21,
    PrivacyModeComplete = 0x22,
    LocationUpdatingAccept = 0x23,
    LocationUpdatingReject = 0x24,
    AuthenticationRequest = 0x25,
    AuthenticationResponse = 0x26,
    SsdUpdateRequest = 0x27,
    BaseStationChallenge = 0x28,
    BaseStationChallengeResponse = 0x29,
    SsdUpdateResponse = 0x2a,
    FlashWithInformation = 0x2b,
    FlashWithInformationAck = 0x2c,
    HandoffRequired = 0x40,
    HandoffRequest = 0x41,
    HandoffRequestAcknowledge = 0x42,
    HandoffFailure = 0x43,
    HandoffCommand = 0x44,
    HandoffRequiredReject = 0x45,
    HandoffCommenced = 0x46,
    HandoffComplete = 0x47,
    HandoffPerformed = 0x48,
    // ADDS messages (A.S0001 §6.1.7)
    AddsPage = 0x49,
    AddsTransfer = 0x4a,
    AddsPageAck = 0x4b,
    AddsDeliver = 0x4c,
    AddsDeliverAck = 0x4d,
    AddsTransferAck = 0x4e,
    FeatureNotification = 0x4f,
    FeatureNotificationAck = 0x50,
    ServiceRedirection = 0x51,
}

impl MessageType {
    /// Parses an A1 message type from the envelope prefix byte.
    pub fn from_u8(value: u8) -> Result<Self> {
        match value {
            0x01 => Ok(Self::CompleteLayer3Information),
            0x02 => Ok(Self::CmServiceRequest),
            0x03 => Ok(Self::PagingRequest),
            0x04 => Ok(Self::PagingResponse),
            0x0a => Ok(Self::Connect),
            0x0c => Ok(Self::Progress),
            0x0f => Ok(Self::AssignmentRequest),
            0x10 => Ok(Self::AssignmentComplete),
            0x11 => Ok(Self::AssignmentFailure),
            0x14 => Ok(Self::ClearRequest),
            0x15 => Ok(Self::ClearCommand),
            0x16 => Ok(Self::ClearComplete),
            0x18 => Ok(Self::AlertWithInformation),
            0x1c => Ok(Self::BsServiceRequest),
            0x1d => Ok(Self::BsServiceResponse),
            0x1e => Ok(Self::UserZoneUpdate),
            0x1f => Ok(Self::ParameterUpdateRequest),
            0x20 => Ok(Self::ParameterUpdateConfirm),
            0x21 => Ok(Self::PrivacyModeCommand),
            0x22 => Ok(Self::PrivacyModeComplete),
            0x23 => Ok(Self::LocationUpdatingAccept),
            0x24 => Ok(Self::LocationUpdatingReject),
            0x25 => Ok(Self::AuthenticationRequest),
            0x26 => Ok(Self::AuthenticationResponse),
            0x27 => Ok(Self::SsdUpdateRequest),
            0x28 => Ok(Self::BaseStationChallenge),
            0x29 => Ok(Self::BaseStationChallengeResponse),
            0x2a => Ok(Self::SsdUpdateResponse),
            0x2b => Ok(Self::FlashWithInformation),
            0x2c => Ok(Self::FlashWithInformationAck),
            0x40 => Ok(Self::HandoffRequired),
            0x41 => Ok(Self::HandoffRequest),
            0x42 => Ok(Self::HandoffRequestAcknowledge),
            0x43 => Ok(Self::HandoffFailure),
            0x44 => Ok(Self::HandoffCommand),
            0x45 => Ok(Self::HandoffRequiredReject),
            0x46 => Ok(Self::HandoffCommenced),
            0x47 => Ok(Self::HandoffComplete),
            0x48 => Ok(Self::HandoffPerformed),
            0x49 => Ok(Self::AddsPage),
            0x4a => Ok(Self::AddsTransfer),
            0x4b => Ok(Self::AddsPageAck),
            0x4c => Ok(Self::AddsDeliver),
            0x4d => Ok(Self::AddsDeliverAck),
            0x4e => Ok(Self::AddsTransferAck),
            0x4f => Ok(Self::FeatureNotification),
            0x50 => Ok(Self::FeatureNotificationAck),
            0x51 => Ok(Self::ServiceRedirection),
            other => Err(Error::UnknownMessageType(other)),
        }
    }
}

/// Minimal A1 envelope used by the migration work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub message_type: MessageType,
    pub payload: Vec<u8>,
}

impl Message {
    /// Creates an A1 message from its message type and encoded payload body.
    pub fn new(message_type: MessageType, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            message_type,
            payload: payload.into(),
        }
    }
}

#[must_use = "encoding produces a new buffer; the result should not be discarded"]
pub fn encode(message: &Message) -> Vec<u8> {
    message.payload.clone()
}

pub fn decode(input: &[u8]) -> Result<Message> {
    if input.is_empty() {
        return Err(Error::EmptyMessage);
    }
    Ok(Message::new(a1_frame_message_type(input)?, input.to_vec()))
}
