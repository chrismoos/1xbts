use chrono::{DateTime, Utc};
use uuid::Uuid;

/// Result of upserting a row in `mobiles_seen`.
#[derive(Debug, Clone)]
pub struct MobileSeenUpsert {
    /// True if this is the first time we've seen this mobile.
    pub is_new: bool,
    /// The `last_seen_at` value before this upsert (None if new).
    pub previous_last_seen_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobileAdmissionClass {
    Admitted,
    Limited,
    Provisioning,
    RegistrationOnly,
    Denied,
}

impl MobileAdmissionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Limited => "limited",
            Self::Provisioning => "provisioning",
            Self::RegistrationOnly => "registration_only",
            Self::Denied => "denied",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "admitted" => Self::Admitted,
            "limited" => Self::Limited,
            "provisioning" => Self::Provisioning,
            "registration_only" => Self::RegistrationOnly,
            "denied" => Self::Denied,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MobileAdmission {
    pub class: MobileAdmissionClass,
    /// Snake-case reason name, empty when none.
    pub reason: String,
    pub base_station: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MobileSeen {
    pub imsi: Option<String>,
    pub esn: Option<u32>,
    pub meid: Option<String>,
    pub mob_p_rev: Option<u8>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub admission_class: Option<MobileAdmissionClass>,
    pub admission_reason: Option<String>,
    pub admission_at: Option<DateTime<Utc>>,
    pub admission_base_station: Option<String>,
    pub denied_count: u32,
    pub last_denied_at: Option<DateTime<Utc>>,
    pub last_denial_reason: Option<String>,
    pub last_denied_base_station: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MobileSeenFilter {
    #[default]
    All,
    CurrentlyDenied,
    CurrentlyRestricted,
    EverDenied,
}

pub const IMSI_LEN: usize = 15;
pub const MEID_HEX_LEN: usize = 14;
pub const MAX_PHONE_LEN: usize = 15;

/// A provisioned subscriber record from the HLR.
#[derive(Debug, Clone)]
pub struct Subscriber {
    pub subscriber_id: Uuid,
    pub phone_number: String,
    pub display_name: String,
    pub status: SubscriberStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub number_type: NumberType,
    pub number_plan: NumberPlan,
    /// True when a custom ringtone is stored for this subscriber.
    pub has_ringtone: bool,
    /// Duration of the stored ringtone in milliseconds (if any).
    pub ringtone_duration_ms: Option<u64>,
    /// Optional per-subscriber PRL override. When set, OTASP `*228`
    /// pushes this PRL instead of the system default.
    pub prl_override_id: Option<Uuid>,
    /// Custom 6-digit Service Programming Code for this subscriber's
    /// device. `None` means the device uses the IS-95 default "000000"
    /// and OTASP Verify SPC will use that.
    pub service_programming_code: Option<String>,
    /// Per-subscriber FIRSTCHP override (analog first paging/control
    /// channel, 0–2047). `None` means OTASP preserves the handset's
    /// existing value instead of overwriting it.
    pub firstchp_override: Option<u16>,
}

/// A row from the `prls` table — the canonical artifact + cached
/// columns used for list filtering. The decoded tree is recomputed on
/// demand via `cdma_otasp::param::prl::decode` / `prl_ext::decode`.
#[derive(Debug, Clone)]
pub struct Prl {
    pub prl_id: Uuid,
    pub name: String,
    pub pr_list_id: i32,
    pub sspr_p_rev: i16,
    pub is_default: bool,
    pub raw_bytes: Vec<u8>,
    pub notes: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Reasons a soft-delete might be refused, surfaced via gRPC
/// `FAILED_PRECONDITION` with structured details.
#[derive(Debug, Clone)]
pub enum PrlDeleteBlocked {
    /// At least one subscriber references this PRL as their override.
    /// Sample IDs are returned for the operator UI to display.
    Referenced { count: u32, sample: Vec<Uuid> },
}

/// Reasons a CreatePrl / UpdatePrl byte payload was rejected.
#[derive(Debug, Clone)]
pub enum PrlValidationFailure {
    DecodeFailed(String),
    CrcMismatch { ms_crc: u16, computed_crc: u16 },
    UnsupportedRev(u8),
    EncodeFailed(String),
}

/// Filter passed to `list_prls`.
#[derive(Debug, Clone, Default)]
pub struct PrlListFilter {
    pub pr_list_id: Option<u32>,
    pub sspr_p_rev: Option<u32>,
}

/// One row of the `otasp_sessions` table. Cached columns let list
/// queries run without unpacking `events_proto`; the blob carries the
/// prost-encoded `events.v1.OtaspRecordedEvents` for the timeline.
#[derive(Debug, Clone)]
pub struct OtaspSessionRow {
    pub session_id: Uuid,
    pub subscriber_id: Option<Uuid>,
    pub esn: Option<u32>,
    pub meid: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// `events.v1.OtaspSessionOutcome` discriminant.
    pub outcome: i16,
    pub feature_code: Option<String>,
    pub service_option: Option<i32>,
    pub completed_blocks: i32,
    pub event_count: i32,
    pub events_proto: Vec<u8>,
}

/// Filter passed to `list_otasp_sessions`. Empty filter returns every
/// session newest-first.
#[derive(Debug, Clone, Default)]
pub struct OtaspSessionFilter {
    pub subscriber_id: Option<Uuid>,
    pub esn: Option<u32>,
    pub meid: Option<String>,
}

/// AWIM Calling Party Number Type per C.S0005-E 3.7.5.3 / ANSI T1.607.
/// `to_wire()` returns the 3-bit on-air value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "number_type", rename_all = "snake_case")]
pub enum NumberType {
    Unknown,
    International,
    National,
    NetworkSpecific,
    Subscriber,
    Abbreviated,
}

impl NumberType {
    pub fn to_wire(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::International => 1,
            Self::National => 2,
            Self::NetworkSpecific => 3,
            Self::Subscriber => 4,
            Self::Abbreviated => 6,
        }
    }
}

impl Default for NumberType {
    fn default() -> Self {
        Self::NetworkSpecific
    }
}

/// AWIM Calling Party Numbering Plan per C.S0005-E 3.7.5.3 / ANSI T1.607.
/// `to_wire()` returns the 4-bit on-air value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "number_plan", rename_all = "snake_case")]
pub enum NumberPlan {
    Unknown,
    IsdnE164,
    Data,
    Telex,
    Private,
}

impl NumberPlan {
    pub fn to_wire(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::IsdnE164 => 1,
            Self::Data => 3,
            Self::Telex => 4,
            Self::Private => 9,
        }
    }
}

impl Default for NumberPlan {
    fn default() -> Self {
        Self::IsdnE164
    }
}

/// Per-codec ringtone blob row.
#[derive(Debug, Clone)]
pub struct SubscriberRingtoneCodecBlob {
    pub codec: String,
    pub encoded_frames: Vec<u8>,
    pub frame_count: u64,
    pub duration_ms: u64,
}

/// Per-codec summary returned by `set_ringtone` after preencode.
#[derive(Debug, Clone)]
pub struct SetRingtoneCodecOutcome {
    pub codec: String,
    pub encoded_bytes: u32,
    pub frame_count: u64,
}

/// Result of a successful `set_ringtone`: per-codec summaries plus the
/// canonical duration of the stored audio in milliseconds.
#[derive(Debug, Clone)]
pub struct SetRingtoneOutcome {
    pub codecs: Vec<SetRingtoneCodecOutcome>,
    pub duration_ms: u64,
}

/// Lifecycle status of a subscriber account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriberStatus {
    Active,
    Suspended,
    Disabled,
}

impl SubscriberStatus {
    /// Returns the canonical DB/wire string for this status.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Disabled => "disabled",
        }
    }

    /// Parses a status string as stored in the database.
    pub fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "active" => Ok(Self::Active),
            "suspended" => Ok(Self::Suspended),
            "disabled" => Ok(Self::Disabled),
            _ => Err(format!("unknown subscriber status: {s}")),
        }
    }
}

/// A resolved subscriber plus the auxiliary data callers typically need
/// in the same breath: the full identity list, the primary identity
/// (convenience accessor — same one that's in `identities`), and the
/// current registration binding. Returned by the read methods on
/// `HlrRepository` so callers don't have to chase a second RPC.
#[derive(Debug, Clone)]
pub struct ResolvedSubscriber {
    pub subscriber: Subscriber,
    pub identities: Vec<SubscriberIdentity>,
    pub primary_identity: Option<SubscriberIdentity>,
    pub binding: Option<RegistrationBinding>,
}

/// Complete mobile identity forms that can identify a subscriber.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MobileIdentityKey {
    ImsiEsn {
        imsi: String,
        esn: u32,
    },
    ImsiMeid {
        imsi: String,
        meid: String,
    },
    ImsiEsnMeid {
        imsi: String,
        esn: u32,
        meid: String,
    },
}

impl MobileIdentityKey {
    pub fn from_parts(
        imsi: Option<&str>,
        esn: Option<u32>,
        meid: Option<&str>,
    ) -> Result<Self, String> {
        let imsi = imsi.ok_or_else(|| "identity key requires IMSI".to_string())?;
        validate_imsi(imsi)?;
        let meid = meid.map(normalize_meid).transpose()?;
        match (esn, meid) {
            (Some(esn), Some(meid)) => Ok(Self::ImsiEsnMeid {
                imsi: imsi.to_string(),
                esn,
                meid,
            }),
            (Some(esn), None) => Ok(Self::ImsiEsn {
                imsi: imsi.to_string(),
                esn,
            }),
            (None, Some(meid)) => Ok(Self::ImsiMeid {
                imsi: imsi.to_string(),
                meid,
            }),
            (None, None) => Err("identity key requires ESN or MEID with IMSI".to_string()),
        }
    }

    pub fn imsi(&self) -> &str {
        match self {
            Self::ImsiEsn { imsi, .. }
            | Self::ImsiMeid { imsi, .. }
            | Self::ImsiEsnMeid { imsi, .. } => imsi,
        }
    }

    pub fn esn(&self) -> Option<u32> {
        match self {
            Self::ImsiEsn { esn, .. } | Self::ImsiEsnMeid { esn, .. } => Some(*esn),
            Self::ImsiMeid { .. } => None,
        }
    }

    pub fn meid(&self) -> Option<&str> {
        match self {
            Self::ImsiMeid { meid, .. } | Self::ImsiEsnMeid { meid, .. } => Some(meid.as_str()),
            Self::ImsiEsn { .. } => None,
        }
    }
}

/// A single complete identity associated with a subscriber.
#[derive(Debug, Clone)]
pub struct SubscriberIdentity {
    pub subscriber_identity_id: Uuid,
    pub subscriber_id: Uuid,
    pub imsi: Option<String>,
    pub esn: Option<u32>,
    pub meid: Option<String>,
    /// 15 decimal digits with a valid Luhn check digit.
    pub imei: Option<String>,
    pub is_primary: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthAlgorithm {
    #[default]
    None,
    Cave,
}

impl AuthAlgorithm {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Cave => "cave",
        }
    }

    pub fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "none" => Ok(Self::None),
            "cave" => Ok(Self::Cave),
            other => Err(format!("unknown auth algorithm: {other}")),
        }
    }
}

pub const AUTH_KEY_LEN: usize = 8;

/// The raw A-key is never returned.
#[derive(Debug, Clone)]
pub struct IdentityAuthState {
    pub subscriber_identity_id: Uuid,
    pub credentials_provisioned: bool,
    pub ssd_provisioned: bool,
    pub auth_algo: AuthAlgorithm,
    /// CAVE 6-bit call-history COUNT (0..=63).
    pub auth_count: u8,
    pub auth_failure_count: u32,
    pub last_auth_at: Option<DateTime<Utc>>,
}

pub fn validate_auth_key(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() != AUTH_KEY_LEN {
        return Err(format!(
            "auth key must be exactly {} bytes, got {}",
            AUTH_KEY_LEN,
            bytes.len()
        ));
    }
    Ok(())
}

/// Validates an IMSI: exactly 15 decimal digits (3GPP TS 23.003 / E.212).
pub fn validate_imsi(imsi: &str) -> Result<(), String> {
    if imsi.len() != IMSI_LEN {
        return Err(format!(
            "IMSI must be exactly {} digits, got {}",
            IMSI_LEN,
            imsi.len()
        ));
    }
    if !imsi.bytes().all(|b| b.is_ascii_digit()) {
        return Err("IMSI must contain only decimal digits".to_string());
    }
    Ok(())
}

pub fn normalize_meid(meid: &str) -> Result<String, String> {
    let meid = meid.trim();
    if meid.len() != MEID_HEX_LEN {
        return Err(format!(
            "MEID must be exactly {} hex digits, got {}",
            MEID_HEX_LEN,
            meid.len()
        ));
    }
    if !meid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("MEID must contain only hexadecimal digits".to_string());
    }
    Ok(meid.to_ascii_lowercase())
}

const IMEI_DIGITS: usize = 15;
/// An IMEI without its check digit has the MEID's 14-digit length.
pub const IMEI_MEID_FORM_DIGITS: usize = 14;

/// Validates a 15-digit IMEI, including its Luhn check digit (3GPP TS 23.003 §6.2.1).
pub fn normalize_imei(imei: &str) -> Result<String, String> {
    let imei = imei.trim();
    if imei.len() != IMEI_DIGITS || !imei.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("IMEI must be exactly {IMEI_DIGITS} decimal digits"));
    }
    let sum: u32 = imei
        .bytes()
        .rev()
        .enumerate()
        .map(|(position, byte)| {
            let digit = u32::from(byte - b'0');
            if position % 2 == 1 {
                let doubled = digit * 2;
                doubled / 10 + doubled % 10
            } else {
                digit
            }
        })
        .sum();
    if sum % 10 != 0 {
        return Err("IMEI check digit is invalid".to_string());
    }
    Ok(imei.to_string())
}

/// Validates a phone number: 1–15 decimal digits (E.164 max).
pub fn validate_phone_number(phone_number: &str) -> Result<(), String> {
    if phone_number.is_empty() {
        return Err("phone number must contain at least one digit".to_string());
    }
    if phone_number.len() > MAX_PHONE_LEN {
        return Err(format!(
            "phone number must be at most {} digits, got {}",
            MAX_PHONE_LEN,
            phone_number.len()
        ));
    }
    if !phone_number.bytes().all(|b| b.is_ascii_digit()) {
        return Err("phone number must contain only decimal digits".to_string());
    }
    Ok(())
}

const NANP_COUNTRY_CODE: &str = "1";
const NANP_INTERNATIONAL_PREFIX: &str = "011";
const NANP_NATIONAL_LEN: usize = 10;

/// The 10-digit NANP national number for a `+1`, `1` or `011 1` prefixed
/// number, or `None` when the number has no such prefix.
pub fn nanp_national_number(phone_number: &str) -> Option<&str> {
    let international = phone_number
        .strip_prefix('+')
        .or_else(|| phone_number.strip_prefix(NANP_INTERNATIONAL_PREFIX))
        .unwrap_or(phone_number);
    let national = international.strip_prefix(NANP_COUNTRY_CODE)?;
    (national.len() == NANP_NATIONAL_LEN && national.bytes().all(|b| b.is_ascii_digit()))
        .then_some(national)
}

/// Current radio registration state of a subscriber at a BSC node.
#[derive(Debug, Clone)]
pub struct RegistrationBinding {
    pub subscriber_id: Uuid,
    pub serving_bs_id: String,
    pub state: RegistrationState,
    /// Authoritative IMSI string, sourced from `SubscriberIdentity`.
    pub imsi: Option<String>,
    pub esn: Option<u32>,
    pub meid: Option<String>,
    pub mob_p_rev: Option<u32>,
    pub pgslot: Option<u32>,
    pub slot_cycle_index: Option<u32>,
    pub last_msg_seq: Option<u32>,
    pub last_registered_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Registration lifecycle state stored in the HLR binding table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationState {
    Registered,
    Paged,
    PageResponseReceived,
    Stale,
}

impl RegistrationState {
    /// Returns the canonical DB/wire string for this state.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Paged => "paged",
            Self::PageResponseReceived => "page_response_received",
            Self::Stale => "stale",
        }
    }

    /// Parses a state string as stored in the database.
    pub fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "registered" => Ok(Self::Registered),
            "paged" => Ok(Self::Paged),
            "page_response_received" => Ok(Self::PageResponseReceived),
            "stale" => Ok(Self::Stale),
            other => Err(format!("unknown registration state: {other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn imei_requires_fifteen_digits_and_a_valid_check_digit() {
        assert_eq!(
            normalize_imei(" 990001242899516 ").as_deref(),
            Ok("990001242899516")
        );
        assert!(normalize_imei("990001242899515").is_err());
        assert!(normalize_imei("99000124289951").is_err());
        assert!(normalize_imei("99000124289951a").is_err());
    }

    use super::{
        MobileIdentityKey, nanp_national_number, normalize_imei, normalize_meid, validate_imsi,
        validate_phone_number,
    };

    #[test]
    fn nanp_prefixed_numbers_map_to_the_national_number() {
        for number in ["+17025550123", "17025550123", "01117025550123"] {
            assert_eq!(nanp_national_number(number), Some("7025550123"), "{number}");
        }
    }

    #[test]
    fn other_numbers_have_no_nanp_national_number() {
        for number in [
            "7025550123",
            "+442079460123",
            "011442079460123",
            "+1702555012",
            "+170255501235",
            "1001",
            "+1702555012a",
            "",
        ] {
            assert_eq!(nanp_national_number(number), None, "{number}");
        }
    }

    #[test]
    fn accepts_exact_15_digit_imsi() {
        assert!(validate_imsi("123456789012345").is_ok());
    }

    #[test]
    fn rejects_imsi_of_wrong_length() {
        assert!(validate_imsi("12345678901234").is_err());
        assert!(validate_imsi("1234567890").is_err());
        assert!(validate_imsi("1234567890123456").is_err());
    }

    #[test]
    fn rejects_non_digit_imsi() {
        assert!(validate_imsi("12345abcdef0123").is_err());
        assert!(validate_imsi("12345 6789012345").is_err());
    }

    #[test]
    fn normalizes_meid() {
        assert_eq!(normalize_meid("A000000123ABCD").unwrap(), "a000000123abcd");
    }

    #[test]
    fn rejects_partial_mobile_identity_key() {
        assert!(MobileIdentityKey::from_parts(Some("123456789012345"), None, None).is_err());
        assert!(MobileIdentityKey::from_parts(None, Some(0x12345678), None).is_err());
    }

    #[test]
    fn accepts_phone_number_up_to_15_digits() {
        assert!(validate_phone_number("1").is_ok());
        assert!(validate_phone_number("5550001").is_ok());
        assert!(validate_phone_number("123456789012345").is_ok());
    }

    #[test]
    fn rejects_phone_number_over_15_digits() {
        assert!(validate_phone_number("1234567890123456").is_err());
    }

    #[test]
    fn rejects_empty_or_non_digit_phone_number() {
        assert!(validate_phone_number("").is_err());
        assert!(validate_phone_number("555-0001").is_err());
        assert!(validate_phone_number("555 0001").is_err());
        assert!(validate_phone_number("abc").is_err());
    }

    #[test]
    fn auth_algorithm_round_trips_through_string() {
        use super::AuthAlgorithm;
        for algo in [AuthAlgorithm::None, AuthAlgorithm::Cave] {
            assert_eq!(AuthAlgorithm::from_str(algo.as_str()).unwrap(), algo);
        }
        assert!(AuthAlgorithm::from_str("md5").is_err());
        assert_eq!(AuthAlgorithm::default(), AuthAlgorithm::None);
    }

    #[test]
    fn validates_auth_key_length() {
        use super::{AUTH_KEY_LEN, validate_auth_key};
        assert!(validate_auth_key(&[0u8; AUTH_KEY_LEN]).is_ok());
        assert!(validate_auth_key(&[0u8; 7]).is_err());
        assert!(validate_auth_key(&[0u8; 9]).is_err());
        assert!(validate_auth_key(&[]).is_err());
    }
}

/// Supplementary service settings of one subscriber. A subscriber without a
/// stored profile has every service authorized and active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceProfile {
    pub call_waiting_authorized: bool,
    pub call_waiting_active: bool,
    pub three_way_calling_authorized: bool,
    /// Calling Number Identification Presentation (S.R0006-509).
    pub cnip_authorized: bool,
    /// Calling Name Presentation (S.R0006-526).
    pub cnap_authorized: bool,
    pub cnir_mode: CnirMode,
    pub do_not_disturb: bool,
    pub termination_denied: bool,
    pub origination_restriction: OriginationRestriction,
    pub voicemail_enabled: bool,
    pub caller_id_name: Option<String>,
    pub message_waiting_count: u8,
    /// The count last delivered to the mobile.
    pub message_waiting_notified: Option<u8>,
    /// One entry per condition with a stored row. A missing condition is
    /// authorized and inactive.
    pub forwarding: Vec<CallForwarding>,
}

pub const CALLER_ID_NAME_MAX_CHARS: usize = 32;

impl Default for ServiceProfile {
    fn default() -> Self {
        Self {
            call_waiting_authorized: true,
            call_waiting_active: true,
            three_way_calling_authorized: true,
            cnip_authorized: true,
            cnap_authorized: true,
            cnir_mode: CnirMode::AllowedDefault,
            do_not_disturb: false,
            termination_denied: false,
            origination_restriction: OriginationRestriction::Unrestricted,
            voicemail_enabled: true,
            caller_id_name: None,
            message_waiting_count: 0,
            message_waiting_notified: None,
            forwarding: Vec::new(),
        }
    }
}

/// Calling Number Identification Restriction mode (S.R0006-509 1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, sqlx::Type)]
#[sqlx(type_name = "cnir_mode", rename_all = "snake_case")]
pub enum CnirMode {
    NotAuthorized,
    #[default]
    AllowedDefault,
    RestrictedDefault,
    PermanentlyRestricted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type)]
#[sqlx(type_name = "forwarding_condition", rename_all = "snake_case")]
pub enum ForwardingCondition {
    Unconditional,
    Busy,
    NoAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "origination_restriction", rename_all = "snake_case")]
pub enum OriginationRestrictionKind {
    Unrestricted,
    Denied,
    SingleNumber,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum OriginationRestriction {
    #[default]
    Unrestricted,
    Denied,
    SingleNumber(String),
}

impl OriginationRestriction {
    pub fn kind(&self) -> OriginationRestrictionKind {
        match self {
            Self::Unrestricted => OriginationRestrictionKind::Unrestricted,
            Self::Denied => OriginationRestrictionKind::Denied,
            Self::SingleNumber(_) => OriginationRestrictionKind::SingleNumber,
        }
    }

    pub fn single_number(&self) -> Option<&str> {
        match self {
            Self::SingleNumber(number) => Some(number),
            _ => None,
        }
    }

    pub fn from_parts(kind: OriginationRestrictionKind, number: Option<String>) -> Self {
        match (kind, number) {
            (OriginationRestrictionKind::Unrestricted, _) => Self::Unrestricted,
            (OriginationRestrictionKind::Denied, _) => Self::Denied,
            (OriginationRestrictionKind::SingleNumber, Some(number)) => Self::SingleNumber(number),
            (OriginationRestrictionKind::SingleNumber, None) => Self::Denied,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallForwarding {
    pub condition: ForwardingCondition,
    pub authorized: bool,
    pub active: bool,
    pub forward_to: Option<String>,
    pub to_voicemail: bool,
    pub no_answer_seconds: Option<u16>,
}

impl CallForwarding {
    /// Busy and no-answer default to voicemail.
    pub fn default_for(condition: ForwardingCondition) -> Self {
        let to_voicemail = matches!(
            condition,
            ForwardingCondition::Busy | ForwardingCondition::NoAnswer
        );
        Self {
            condition,
            authorized: true,
            active: to_voicemail,
            forward_to: None,
            to_voicemail,
            no_answer_seconds: None,
        }
    }
}

impl ServiceProfile {
    pub fn call_waiting_enabled(&self) -> bool {
        self.call_waiting_authorized && self.call_waiting_active
    }

    /// The forwarding entry for `condition`, with the default when no row exists.
    pub fn forwarding_for(&self, condition: ForwardingCondition) -> CallForwarding {
        self.forwarding
            .iter()
            .find(|entry| entry.condition == condition)
            .cloned()
            .unwrap_or_else(|| CallForwarding::default_for(condition))
    }

    pub fn with_all_forwarding(mut self) -> Self {
        for condition in [
            ForwardingCondition::Unconditional,
            ForwardingCondition::Busy,
            ForwardingCondition::NoAnswer,
        ] {
            if !self.forwarding.iter().any(|row| row.condition == condition) {
                self.forwarding.push(CallForwarding::default_for(condition));
            }
        }
        self
    }
}
