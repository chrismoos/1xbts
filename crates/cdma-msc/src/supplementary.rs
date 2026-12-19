//! Call waiting and three-way calling party model (S.R0006-507, S.R0006-522).
//!
//! Everything here is pure. The runtime executes the returned actions.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use cdma_common::lac::info_records::{
    ReverseInfoRecordType, decode_keypad_facility, decode_reverse_called_party_number,
};
use cdma_common::lac::paging_messages::{InfoRecordType, InformationRecord, SignalInfoRecord};
use cdma_ios::{MsInformationRecord, MsInformationRecords};
use serde::{Deserialize, Serialize};

use crate::call_control::CallId;
use crate::circuit::M2mCall;
use crate::media_gateway::CallHandle;

/// C.S0005-E Table 3.7.5.5-1 SIGNAL_TYPE for a tone signal.
const SIGNAL_TYPE_TONE: u8 = 0b00;
/// C.S0005-E Table 3.7.5.5-2 ALERT_PITCH medium, required for tone signals.
const ALERT_PITCH_MEDIUM: u8 = 0b00;
const SIGNAL_TYPE_ISDN_ALERTING: u8 = 0b01;
const ISDN_ALERTING_PING_RING: u8 = 0b00_0100;
/// C.S0005-E Table 3.7.5.5-1 SIGNAL_TYPE for IS-54B alerting.
const SIGNAL_TYPE_IS54B_ALERTING: u8 = 0b10;
/// C.S0005-E Table 3.7.5.5-5 Short-Short-Long. S.R0006-507 and S.R0006-522
/// require a distinctive recall alert without fixing its cadence.
const IS54B_ALERTING_SHORT_SHORT_LONG: u8 = 0b00_0011;
/// C.S0005-E 3.7.5.23: CALL_WAITING_INDICATOR is the first bit, then seven reserved bits.
const CALL_WAITING_INDICATOR_ON: u8 = 0x80;
const CALL_WAITING_INDICATOR_OFF: u8 = 0x00;
/// C.S0005-E Table 3.7.5-1 lists the Call Waiting Indicator record from P_REV 7.
const CALL_WAITING_INDICATOR_MIN_P_REV: u32 = 7;
const FEATURE_CODE_PREFIX: char = '*';

/// SIGNAL values of C.S0005-E Table 3.7.5.5-3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToneSignal {
    DialTone = 0x00,
    Ringback = 0x01,
    AbbreviatedReorder = 0x05,
    Busy = 0x06,
    Confirm = 0x07,
    CallWaiting = 0x09,
    TonesOff = 0x3F,
}

/// Interval between repeated call waiting alerts.
pub(crate) const CALL_WAITING_REPEAT: Duration = Duration::from_secs(10);
/// How long the mobile is alerted again for a waiting caller after the
/// other party leaves.
pub(crate) const CALL_WAITING_RECALL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the MSC waits for the second party's digits after the first
/// three-way calling flash.
pub(crate) const ADDING_ON_TIMEOUT: Duration = Duration::from_secs(20);
/// T62 of A.S0014-D Table 5.2-1.
pub(crate) const FLASH_ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// Flash with Information resends after T62 expires.
pub(crate) const FLASH_RESEND_LIMIT: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CallWaitingConfig {
    pub enabled: bool,
    pub no_answer_timeout_ms: u64,
    pub inband_tone: bool,
    pub cancel_feature_code: String,
}

impl Default for CallWaitingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            no_answer_timeout_ms: 30_000,
            inband_tone: false,
            cancel_feature_code: "*70".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ThreeWayCallingConfig {
    pub enabled: bool,
}

impl Default for ThreeWayCallingConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HoldSource {
    #[default]
    Silence,
    #[serde(alias = "pip")]
    Tone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupplementaryConfig {
    pub call_waiting: CallWaitingConfig,
    pub three_way_calling: ThreeWayCallingConfig,
    pub hold_source: HoldSource,
    pub message_waiting: crate::message_waiting::MessageWaitingConfig,
    pub feature_codes: crate::feature_codes::FeatureCodesConfig,
    pub forwarding: crate::forwarding::ForwardingConfig,
    pub voicemail: crate::forwarding::VoicemailConfig,
}

impl Default for SupplementaryConfig {
    fn default() -> Self {
        Self {
            call_waiting: CallWaitingConfig::default(),
            three_way_calling: ThreeWayCallingConfig::default(),
            hold_source: HoldSource::default(),
            message_waiting: Default::default(),
            feature_codes: Default::default(),
            forwarding: Default::default(),
            voicemail: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FarEnd {
    Sip(CallHandle),
    Mobile(CallId),
}

/// S.R0006-507 Tables 2-4 and S.R0006-522 Tables 1-4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeatureState {
    TwoWay,
    CwNotification,
    CwHeld,
    AddingOn,
    HoldingTwoWay,
    ThreeWay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InboundSip {
    pub session_id: String,
    pub codec: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FarEndInfo {
    /// The identity offered to the controlling mobile. When unset, the
    /// number alone is offered.
    pub identity: Option<crate::caller_identity::CallerIdentity>,
    pub number: Option<String>,
    /// Set for an inbound SIP session the MSC still has to answer or reject.
    pub inbound_sip: Option<InboundSip>,
    pub answered: bool,
    /// A third party the controlling mobile called.
    pub outgoing: bool,
}

impl FarEndInfo {
    pub(crate) fn caller(&self) -> crate::caller_identity::CallerIdentity {
        self.identity
            .clone()
            .unwrap_or_else(|| crate::caller_identity::CallerIdentity::number(self.number.clone()))
    }

    pub(crate) fn answered(number: Option<String>) -> Self {
        Self {
            identity: None,
            number,
            inbound_sip: None,
            answered: true,
            outgoing: false,
        }
    }

    pub(crate) fn third_party(number: String) -> Self {
        Self {
            identity: None,
            number: Some(number),
            inbound_sip: None,
            answered: false,
            outgoing: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartyTimer {
    CwRepeat,
    CwNoAnswer,
    AddingOn,
}

#[derive(Debug, Clone)]
pub(crate) struct Party {
    pub mob_p_rev: Option<u32>,
    pub selected: Option<FarEnd>,
    pub held: Option<FarEnd>,
    pub waiting: Option<FarEnd>,
    /// The third party of three-way calling, the last one added.
    pub added: Option<FarEnd>,
    pub state: FeatureState,
    pub far_ends: HashMap<FarEnd, FarEndInfo>,
    pub cw_cancelled_for_call: bool,
    pub cw_offered_at: Option<Instant>,
    pub deadline: Option<(Instant, PartyTimer)>,
    /// The mobile-to-mobile link this party replaced, restored when it dissolves.
    pub original_m2m: Option<M2mCall>,
    /// The controlling mobile is alerting for the waiting caller after the
    /// selected far end left.
    pub realerting: bool,
}

impl Party {
    pub(crate) fn new(first: FarEnd, info: FarEndInfo, mob_p_rev: Option<u32>) -> Self {
        Self {
            mob_p_rev,
            selected: Some(first),
            held: None,
            waiting: None,
            added: None,
            state: FeatureState::TwoWay,
            far_ends: HashMap::from([(first, info)]),
            cw_cancelled_for_call: false,
            cw_offered_at: None,
            deadline: None,
            original_m2m: None,
            realerting: false,
        }
    }

    /// A party in two-way conversation with one far end has no feature state left.
    pub(crate) fn is_plain(&self) -> bool {
        self.state == FeatureState::TwoWay && self.far_ends.len() <= 1
    }

    /// Members of the conference bridge besides the controlling mobile.
    pub(crate) fn conference_members(&self) -> Option<[FarEnd; 2]> {
        match (self.state, self.held, self.added) {
            (FeatureState::ThreeWay, Some(held), Some(added)) => Some([held, added]),
            _ => None,
        }
    }

    /// The far end the controlling mobile's circuit is routed to. A conference
    /// is routed by the bridge instead.
    pub(crate) fn routed(&self) -> Option<FarEnd> {
        if self.state == FeatureState::ThreeWay {
            None
        } else {
            self.selected
        }
    }

    fn resume_held(&mut self) {
        self.selected = self.held.take();
        self.added = None;
        self.deadline = None;
        self.state = FeatureState::TwoWay;
    }

    pub(crate) fn cwi_allowed(&self) -> bool {
        self.mob_p_rev
            .is_some_and(|p_rev| p_rev >= CALL_WAITING_INDICATOR_MIN_P_REV)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CwRefusal {
    Disabled,
    NotAuthorized,
    NotActive,
    Cancelled,
    NotInConversation,
    AlreadyWaiting,
}

/// S.R0006-507 1.1 invocation conditions that depend only on the party.
pub(crate) fn may_offer_call_waiting(
    party: &Party,
    profile: &cdma_hlr::model::ServiceProfile,
) -> Result<(), CwRefusal> {
    if !profile.call_waiting_authorized {
        return Err(CwRefusal::NotAuthorized);
    }
    if !profile.call_waiting_active {
        return Err(CwRefusal::NotActive);
    }
    if party.cw_cancelled_for_call {
        return Err(CwRefusal::Cancelled);
    }
    if party.state != FeatureState::TwoWay || party.held.is_some() {
        return Err(CwRefusal::AlreadyWaiting);
    }
    if party.waiting.is_some() {
        return Err(CwRefusal::AlreadyWaiting);
    }
    if party.selected.is_none() {
        return Err(CwRefusal::NotInConversation);
    }
    Ok(())
}

pub(crate) fn offer_call_waiting(
    party: &mut Party,
    far_end: FarEnd,
    info: FarEndInfo,
    now: Instant,
) {
    party.far_ends.insert(far_end, info);
    party.waiting = Some(far_end);
    party.state = FeatureState::CwNotification;
    party.cw_offered_at = Some(now);
    party.deadline = Some((now + CALL_WAITING_REPEAT, PartyTimer::CwRepeat));
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FlashInput {
    Bare,
    Digits(String),
    FeatureCode(String),
}

/// Digits from the Keypad Facility record, else the Called Party Number record,
/// else the legacy Called Party BCD Number element (A.S0014-D 3.1.15).
pub(crate) fn classify_flash(
    flash: &cdma_ios::FlashWithInformationMessage,
    legacy_digits: Option<String>,
) -> FlashInput {
    let records = flash
        .ms_information_records
        .as_ref()
        .map(|records| records.records.as_slice())
        .unwrap_or_default();
    let find = |kind: ReverseInfoRecordType| {
        records
            .iter()
            .find(|record| record.record_type == kind as u8)
    };
    let digits = find(ReverseInfoRecordType::KeypadFacility)
        .and_then(|record| decode_keypad_facility(&record.content).ok())
        .or_else(|| {
            find(ReverseInfoRecordType::CalledPartyNumber)
                .and_then(|record| decode_reverse_called_party_number(&record.content).ok())
                .map(|number| number.digits)
        })
        .or(legacy_digits)
        .filter(|digits| !digits.is_empty());
    match digits {
        None => FlashInput::Bare,
        Some(digits) if digits.starts_with(FEATURE_CODE_PREFIX) => FlashInput::FeatureCode(digits),
        Some(digits) => FlashInput::Digits(digits),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InCallFeature {
    CancelCallWaiting,
}

/// In-call feature codes. The values are implementation choices because no
/// available standard defines them.
#[derive(Debug, Clone, Default)]
pub(crate) struct FeatureCodeRegistry {
    in_call: Vec<(String, InCallFeature)>,
}

impl FeatureCodeRegistry {
    pub(crate) fn from_config(config: &SupplementaryConfig) -> Self {
        let mut in_call = Vec::new();
        if !config.call_waiting.cancel_feature_code.is_empty() {
            in_call.push((
                config.call_waiting.cancel_feature_code.clone(),
                InCallFeature::CancelCallWaiting,
            ));
        }
        Self { in_call }
    }

    /// The longest matching code and the digits after it.
    pub(crate) fn match_in_call<'a>(&self, digits: &'a str) -> Option<(InCallFeature, &'a str)> {
        self.in_call
            .iter()
            .filter(|(code, _)| digits.starts_with(code.as_str()))
            .max_by_key(|(code, _)| code.len())
            .map(|(code, feature)| (*feature, &digits[code.len()..]))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Answered,
    Swapped,
    FeatureApplied,
    Denied,
    Held,
    Retrieved,
    ThirdPartyCalled,
    Conferenced,
    PartyDropped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    /// Answers a waiting far end. The party already selects it.
    Answer(FarEnd),
    Tone(ToneSignal),
    ApplyFeature(InCallFeature),
    ClearCwIndicator,
    /// Alerts the controlling mobile again for the waiting caller (7D).
    ReAlert,
    /// Calls a third party. The runtime attaches it with [`attach_third_party`].
    Originate(String),
    StartConference,
    StopConference,
    /// Releases a far end the controlling mobile is connected to or called.
    Release(FarEnd),
}

/// Applies a flash from the controlling mobile (S.R0006-507 Tables 2-4,
/// S.R0006-522 Tables 1-4). `three_way` is the adding-on timeout when the
/// subscriber may use three-way calling, `None` otherwise. Digits in the first
/// flash (A.S0013-D method 2) are treated as 3S followed by 4A.
pub(crate) fn on_flash(
    party: &mut Party,
    input: FlashInput,
    call_connected: bool,
    features: &FeatureCodeRegistry,
    three_way: Option<Duration>,
    now: Instant,
) -> (Outcome, Vec<Action>) {
    if !call_connected {
        return (Outcome::Denied, Vec::new());
    }
    match party.state {
        FeatureState::TwoWay => match (input, three_way) {
            (FlashInput::FeatureCode(code), _) => feature_code(features, &code, Vec::new()),
            (FlashInput::Bare, Some(timeout)) if party.selected.is_some() => {
                party.held = party.selected.take();
                party.state = FeatureState::AddingOn;
                party.deadline = Some((now + timeout, PartyTimer::AddingOn));
                (Outcome::Held, vec![Action::Tone(ToneSignal::DialTone)])
            }
            (FlashInput::Digits(digits), Some(_)) if party.selected.is_some() => {
                party.held = party.selected.take();
                party.state = FeatureState::HoldingTwoWay;
                (Outcome::ThirdPartyCalled, vec![Action::Originate(digits)])
            }
            _ => deny(),
        },
        FeatureState::AddingOn => {
            party.deadline = None;
            let tones_off = vec![Action::Tone(ToneSignal::TonesOff)];
            match input {
                FlashInput::Bare => {
                    party.resume_held();
                    (Outcome::Retrieved, tones_off)
                }
                FlashInput::Digits(digits) => {
                    party.state = FeatureState::HoldingTwoWay;
                    let mut actions = tones_off;
                    actions.push(Action::Originate(digits));
                    (Outcome::ThirdPartyCalled, actions)
                }
                FlashInput::FeatureCode(code) => {
                    party.state = FeatureState::HoldingTwoWay;
                    feature_code(features, &code, tones_off)
                }
            }
        }
        FeatureState::HoldingTwoWay => {
            if party.added.is_some() {
                party.state = FeatureState::ThreeWay;
                (Outcome::Conferenced, vec![Action::StartConference])
            } else {
                party.resume_held();
                (Outcome::Retrieved, Vec::new())
            }
        }
        FeatureState::ThreeWay => {
            let added = party.added.take();
            if let Some(added) = added {
                party.far_ends.remove(&added);
            }
            party.resume_held();
            let mut actions = vec![Action::StopConference];
            actions.extend(added.map(Action::Release));
            (Outcome::PartyDropped, actions)
        }
        FeatureState::CwNotification => {
            let Some(waiting) = party.waiting.take() else {
                party.state = FeatureState::TwoWay;
                return deny();
            };
            party.deadline = None;
            party.held = party.selected.take();
            party.selected = Some(waiting);
            party.state = if party.held.is_some() {
                FeatureState::CwHeld
            } else {
                FeatureState::TwoWay
            };
            if let Some(info) = party.far_ends.get_mut(&waiting) {
                info.answered = true;
            }
            (Outcome::Answered, vec![Action::Answer(waiting)])
        }
        FeatureState::CwHeld => {
            std::mem::swap(&mut party.selected, &mut party.held);
            (Outcome::Swapped, Vec::new())
        }
    }
}

fn feature_code(
    features: &FeatureCodeRegistry,
    code: &str,
    mut actions: Vec<Action>,
) -> (Outcome, Vec<Action>) {
    match features.match_in_call(code) {
        Some((feature, _)) => {
            actions.push(Action::ApplyFeature(feature));
            actions.push(Action::Tone(ToneSignal::Confirm));
            (Outcome::FeatureApplied, actions)
        }
        None => {
            actions.push(Action::Tone(ToneSignal::AbbreviatedReorder));
            (Outcome::Denied, actions)
        }
    }
}

/// The third party the runtime called for [`Action::Originate`]. The
/// controlling mobile hears it at once, so early media or ringback reaches it.
pub(crate) fn attach_third_party(party: &mut Party, far_end: FarEnd, info: FarEndInfo) {
    party.far_ends.insert(far_end, info);
    party.added = Some(far_end);
    party.selected = Some(far_end);
}

/// A third party call that could not be started (S.R0006-522 Table 3, 5T).
pub(crate) fn third_party_failed(party: &mut Party) -> Vec<Action> {
    if party.state == FeatureState::HoldingTwoWay && party.added.is_none() {
        party.resume_held();
    }
    vec![Action::Tone(ToneSignal::AbbreviatedReorder)]
}

/// The adding-on timer expired with no digits. The held party is retrieved.
pub(crate) fn on_adding_on_timeout(party: &mut Party) -> Vec<Action> {
    if party.state != FeatureState::AddingOn {
        return Vec::new();
    }
    party.resume_held();
    vec![Action::Tone(ToneSignal::TonesOff)]
}

fn deny() -> (Outcome, Vec<Action>) {
    (
        Outcome::Denied,
        vec![Action::Tone(ToneSignal::AbbreviatedReorder)],
    )
}

/// Applies the release of one far end (S.R0006-507 Tables 2-4, rows 7T, 7D,
/// 8H and 8D, S.R0006-522 Tables 2-4, rows 4H, 5T, 5H, 6T and 6D). Returns
/// `None` when the party had no feature state or the last far end left, so the
/// existing two-party release applies.
pub(crate) fn on_far_end_released(party: &mut Party, far_end: FarEnd) -> Option<Vec<Action>> {
    if party.is_plain() {
        return None;
    }
    if party.far_ends.len() == 1 && party.far_ends.contains_key(&far_end) {
        party.held = None;
        party.waiting = None;
        party.added = None;
        party.deadline = None;
        party.selected = Some(far_end);
        party.state = FeatureState::TwoWay;
        return None;
    }
    let info = party.far_ends.remove(&far_end);
    let mut actions = Vec::new();
    match party.state {
        FeatureState::HoldingTwoWay if party.added == Some(far_end) => {
            party.resume_held();
            if !info.is_some_and(|info| info.answered) {
                actions.push(Action::Tone(ToneSignal::AbbreviatedReorder));
            }
        }
        FeatureState::HoldingTwoWay if party.held == Some(far_end) => {
            party.held = None;
            party.added = None;
            party.state = FeatureState::TwoWay;
        }
        FeatureState::ThreeWay => {
            let remaining = if party.added == Some(far_end) {
                party.held
            } else {
                party.added
            };
            party.held = None;
            party.added = None;
            party.selected = remaining;
            party.state = FeatureState::TwoWay;
            actions.push(Action::StopConference);
        }
        FeatureState::CwNotification if party.waiting == Some(far_end) => {
            party.waiting = None;
            party.deadline = None;
            party.cw_offered_at = None;
            party.state = FeatureState::TwoWay;
            actions.push(Action::ClearCwIndicator);
        }
        FeatureState::CwNotification if party.selected == Some(far_end) => {
            party.selected = None;
            party.realerting = true;
            actions.push(Action::ReAlert);
        }
        FeatureState::CwHeld if party.held == Some(far_end) => {
            party.held = None;
            party.state = FeatureState::TwoWay;
        }
        FeatureState::CwHeld if party.selected == Some(far_end) => {
            party.selected = party.held.take();
            party.state = FeatureState::TwoWay;
        }
        _ => {
            if party.selected == Some(far_end) {
                party.selected = None;
            }
            if party.held == Some(far_end) {
                party.held = None;
            }
            if party.waiting == Some(far_end) {
                party.waiting = None;
            }
            if party.added == Some(far_end) {
                party.added = None;
            }
        }
    }
    Some(actions)
}

/// No answer to the waiting call (S.R0006-507 Table 2, timer expiry).
pub(crate) fn on_cw_no_answer(party: &mut Party) -> Option<FarEnd> {
    let waiting = party.waiting.take()?;
    party.far_ends.remove(&waiting);
    party.deadline = None;
    party.cw_offered_at = None;
    party.state = FeatureState::TwoWay;
    Some(waiting)
}

/// SIGNAL_TYPE `01` ISDN alerting with SIGNAL `000100` ping ring
/// (C.S0005-E Table 3.7.5.5-4).
pub(crate) fn ping_ring_record() -> MsInformationRecord {
    let record = InformationRecord::signal(SignalInfoRecord {
        signal_type: SIGNAL_TYPE_ISDN_ALERTING,
        alert_pitch: ALERT_PITCH_MEDIUM,
        signal: ISDN_ALERTING_PING_RING,
    });
    MsInformationRecord {
        record_type: record.record_type,
        content: record.data,
    }
}

/// The distinctive alert of a held or waiting party recalled to its
/// subscriber (S.R0006-522 4E, S.R0006-507 8E).
pub(crate) fn recall_alert_record() -> MsInformationRecord {
    let record = InformationRecord::signal(SignalInfoRecord {
        signal_type: SIGNAL_TYPE_IS54B_ALERTING,
        alert_pitch: ALERT_PITCH_MEDIUM,
        signal: IS54B_ALERTING_SHORT_SHORT_LONG,
    });
    MsInformationRecord {
        record_type: record.record_type,
        content: record.data,
    }
}

/// `records` with the recall alert first.
pub(crate) fn with_recall_alert(records: Option<MsInformationRecords>) -> MsInformationRecords {
    let mut records = records.unwrap_or(MsInformationRecords {
        records: Vec::new(),
    });
    records.records.insert(0, recall_alert_record());
    records
}

pub(crate) fn tone_record(signal: ToneSignal) -> MsInformationRecord {
    let record = InformationRecord::signal(SignalInfoRecord {
        signal_type: SIGNAL_TYPE_TONE,
        alert_pitch: ALERT_PITCH_MEDIUM,
        signal: signal as u8,
    });
    MsInformationRecord {
        record_type: record.record_type,
        content: record.data,
    }
}

pub(crate) fn call_waiting_indicator_record(on: bool) -> MsInformationRecord {
    MsInformationRecord {
        record_type: InfoRecordType::CallWaitingIndicator as u8,
        content: vec![if on {
            CALL_WAITING_INDICATOR_ON
        } else {
            CALL_WAITING_INDICATOR_OFF
        }],
    }
}

/// Signal (call waiting tone), then Calling Party Number when known, then
/// Call Waiting Indicator when the mobile's P_REV defines it.
pub(crate) fn call_waiting_records(
    calling_party: Option<MsInformationRecords>,
    cwi_allowed: bool,
) -> MsInformationRecords {
    let mut records = vec![tone_record(ToneSignal::CallWaiting)];
    if let Some(calling_party) = calling_party {
        records.extend(calling_party.records);
    }
    if cwi_allowed {
        records.push(call_waiting_indicator_record(true));
    }
    MsInformationRecords { records }
}

pub(crate) fn single_record(record: MsInformationRecord) -> MsInformationRecords {
    MsInformationRecords {
        records: vec![record],
    }
}

/// A Flash with Information sent with a Tag, waiting for its Ack (T62).
#[derive(Debug, Clone)]
pub(crate) struct PendingFlashAck {
    pub call_id: CallId,
    pub records: MsInformationRecords,
    pub attempts: u32,
    pub deadline: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct SupplementaryService {
    pub parties: HashMap<CallId, Party>,
    /// Gateway handle to the mobile context of the party that holds it.
    pub handle_owner: HashMap<CallHandle, CallId>,
    /// Mobile far end to the mobile context of the party that holds it.
    pub mobile_owner: HashMap<CallId, CallId>,
    pub pending_acks: HashMap<u32, PendingFlashAck>,
    next_tag: u32,
    pub features: FeatureCodeRegistry,
    pub origination_codes: crate::feature_codes::OriginationRegistry,
    /// Mobile far ends cleaned up without a release the party saw, with their owner.
    pub orphaned: Vec<(CallId, FarEnd)>,
    pub conferences: HashMap<CallId, crate::conference::ConferenceBridge>,
    /// Keyed by circuit.
    pub injections: HashMap<u16, crate::conference::Injection>,
    /// SIP far ends the gateway has been told to hold.
    pub sip_held: std::collections::HashSet<CallHandle>,
    /// Far ends kept after their controlling mobile released, to be offered
    /// again once its old context has cleared (A.S0013-D 3.6.2).
    pub reoffers: Vec<Reoffer>,
    /// Recall calls being offered, keyed by the new call.
    pub recalls: HashMap<CallId, Recall>,
    /// SIP far ends waiting for a recall, with no call routed to them.
    pub kept_handles: std::collections::HashSet<CallHandle>,
}

#[derive(Debug, Clone)]
pub(crate) struct Reoffer {
    pub owner: CallId,
    pub subscriber_id: uuid::Uuid,
    pub far_end: FarEnd,
    pub info: FarEndInfo,
    pub deadline: Instant,
}

#[derive(Debug, Clone)]
pub(crate) struct Recall {
    pub far_end: FarEnd,
    pub info: FarEndInfo,
    pub deadline: Instant,
}

/// The far end a controlling mobile's release keeps for recall: the waiting
/// caller during a notification, the held party otherwise (7E, 8E, 4E, 5E).
pub(crate) fn recall_far_end(party: &Party) -> Option<FarEnd> {
    match party.state {
        FeatureState::CwNotification => party.waiting,
        FeatureState::CwHeld | FeatureState::AddingOn | FeatureState::HoldingTwoWay => party.held,
        FeatureState::TwoWay | FeatureState::ThreeWay => None,
    }
}

impl SupplementaryService {
    /// True while a conference or an injection needs the 20 ms media tick.
    pub(crate) fn media_active(&self) -> bool {
        !self.conferences.is_empty() || !self.injections.is_empty()
    }

    pub(crate) fn new(config: &SupplementaryConfig) -> Self {
        Self {
            features: FeatureCodeRegistry::from_config(config),
            origination_codes: crate::feature_codes::OriginationRegistry::from_config(
                &config.feature_codes,
            ),
            ..Default::default()
        }
    }

    pub(crate) fn allocate_tag(&mut self) -> u32 {
        self.next_tag = self.next_tag.wrapping_add(1).max(1);
        self.next_tag
    }

    pub(crate) fn set_owner(&mut self, far_end: FarEnd, owner: CallId) {
        match far_end {
            FarEnd::Sip(handle) => {
                self.handle_owner.insert(handle, owner);
            }
            FarEnd::Mobile(call_id) => {
                self.mobile_owner.insert(call_id, owner);
            }
        }
    }

    pub(crate) fn clear_owner(&mut self, far_end: FarEnd) {
        match far_end {
            FarEnd::Sip(handle) => {
                self.handle_owner.remove(&handle);
                self.sip_held.remove(&handle);
            }
            FarEnd::Mobile(call_id) => {
                self.mobile_owner.remove(&call_id);
            }
        }
    }

    /// The waiting inbound SIP far end with this gateway session.
    pub(crate) fn waiting_inbound_session(&self, session_id: &str) -> Option<(CallId, FarEnd)> {
        self.parties.iter().find_map(|(owner, party)| {
            party.far_ends.iter().find_map(|(far_end, info)| {
                (!info.answered
                    && info
                        .inbound_sip
                        .as_ref()
                        .is_some_and(|sip| sip.session_id == session_id))
                .then_some((*owner, *far_end))
            })
        })
    }

    /// Removes every trace of a call that is gone. A mobile far end that goes
    /// this way is queued so its owner's party gets the release transition.
    pub(crate) fn forget_call(&mut self, call_id: CallId) {
        if let Some(party) = self.parties.remove(&call_id) {
            for far_end in party.far_ends.keys() {
                self.clear_owner(*far_end);
            }
        }
        self.conferences.remove(&call_id);
        self.pending_acks
            .retain(|_, pending| pending.call_id != call_id);
        if let Some(owner) = self.mobile_owner.get(&call_id).copied() {
            self.orphaned.push((owner, FarEnd::Mobile(call_id)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIP_B: FarEnd = FarEnd::Sip(CallHandle(1));
    const SIP_C: FarEnd = FarEnd::Sip(CallHandle(2));

    #[test]
    fn hold_source_tone_also_accepts_pip() {
        for value in ["\"tone\"", "\"pip\""] {
            let source: HoldSource = serde_json::from_str(value).unwrap();
            assert_eq!(source, HoldSource::Tone);
        }
        assert_eq!(
            serde_json::to_string(&HoldSource::Tone).unwrap(),
            "\"tone\""
        );
    }

    fn two_way() -> Party {
        Party::new(SIP_B, FarEndInfo::answered(None), Some(7))
    }

    fn waiting_party(now: Instant) -> Party {
        let mut party = two_way();
        offer_call_waiting(
            &mut party,
            SIP_C,
            FarEndInfo {
                identity: None,
                number: Some("5551234".into()),
                inbound_sip: None,
                answered: false,
                outgoing: false,
            },
            now,
        );
        party
    }

    fn registry() -> FeatureCodeRegistry {
        FeatureCodeRegistry::from_config(&SupplementaryConfig::default())
    }

    fn keypad(digits: &str) -> cdma_ios::FlashWithInformationMessage {
        cdma_ios::FlashWithInformationMessage {
            ms_information_records: Some(MsInformationRecords {
                records: vec![MsInformationRecord {
                    record_type: ReverseInfoRecordType::KeypadFacility as u8,
                    content: digits.as_bytes().to_vec(),
                }],
            }),
            ..Default::default()
        }
    }

    #[test]
    fn flash_input_classification() {
        let bare = cdma_ios::FlashWithInformationMessage::default();
        assert_eq!(classify_flash(&bare, None), FlashInput::Bare);
        assert_eq!(
            classify_flash(&bare, Some("123".into())),
            FlashInput::Digits("123".into())
        );
        assert_eq!(
            classify_flash(&keypad("5551234"), Some("9".into())),
            FlashInput::Digits("5551234".into())
        );
        assert_eq!(
            classify_flash(&keypad("*70"), None),
            FlashInput::FeatureCode("*70".into())
        );
    }

    #[test]
    fn flash_transitions_for_call_waiting() {
        let now = Instant::now();
        let features = registry();
        struct Row {
            name: &'static str,
            start: fn(Instant) -> Party,
            input: FlashInput,
            connected: bool,
            outcome: Outcome,
            actions: Vec<Action>,
            state: FeatureState,
            selected: Option<FarEnd>,
            held: Option<FarEnd>,
        }
        let rows = [
            Row {
                name: "two-way bare flash is denied",
                start: |_| two_way(),
                input: FlashInput::Bare,
                connected: true,
                outcome: Outcome::Denied,
                actions: vec![Action::Tone(ToneSignal::AbbreviatedReorder)],
                state: FeatureState::TwoWay,
                selected: Some(SIP_B),
                held: None,
            },
            Row {
                name: "flash before connect is ignored",
                start: waiting_party,
                input: FlashInput::Bare,
                connected: false,
                outcome: Outcome::Denied,
                actions: vec![],
                state: FeatureState::CwNotification,
                selected: Some(SIP_B),
                held: None,
            },
            Row {
                name: "two-way cancel code",
                start: |_| two_way(),
                input: FlashInput::FeatureCode("*70".into()),
                connected: true,
                outcome: Outcome::FeatureApplied,
                actions: vec![
                    Action::ApplyFeature(InCallFeature::CancelCallWaiting),
                    Action::Tone(ToneSignal::Confirm),
                ],
                state: FeatureState::TwoWay,
                selected: Some(SIP_B),
                held: None,
            },
            Row {
                name: "unknown code is denied",
                start: |_| two_way(),
                input: FlashInput::FeatureCode("*99".into()),
                connected: true,
                outcome: Outcome::Denied,
                actions: vec![Action::Tone(ToneSignal::AbbreviatedReorder)],
                state: FeatureState::TwoWay,
                selected: Some(SIP_B),
                held: None,
            },
            Row {
                name: "notification answer holds the active party",
                start: waiting_party,
                input: FlashInput::Digits("1".into()),
                connected: true,
                outcome: Outcome::Answered,
                actions: vec![Action::Answer(SIP_C)],
                state: FeatureState::CwHeld,
                selected: Some(SIP_C),
                held: Some(SIP_B),
            },
            Row {
                name: "held swap",
                start: |now| {
                    let mut party = waiting_party(now);
                    on_flash(
                        &mut party,
                        FlashInput::Bare,
                        true,
                        &registry(),
                        None,
                        Instant::now(),
                    );
                    party
                },
                input: FlashInput::Bare,
                connected: true,
                outcome: Outcome::Swapped,
                actions: vec![],
                state: FeatureState::CwHeld,
                selected: Some(SIP_B),
                held: Some(SIP_C),
            },
        ];
        for row in rows {
            let mut party = (row.start)(now);
            let (outcome, actions) =
                on_flash(&mut party, row.input, row.connected, &features, None, now);
            assert_eq!(outcome, row.outcome, "{}", row.name);
            assert_eq!(actions, row.actions, "{}", row.name);
            assert_eq!(party.state, row.state, "{}", row.name);
            assert_eq!(party.selected, row.selected, "{}", row.name);
            assert_eq!(party.held, row.held, "{}", row.name);
        }
    }

    #[test]
    fn release_table_for_call_waiting() {
        let now = Instant::now();
        let answered = |now| {
            let mut party = waiting_party(now);
            on_flash(
                &mut party,
                FlashInput::Bare,
                true,
                &registry(),
                None,
                Instant::now(),
            );
            party
        };

        let mut party = waiting_party(now);
        assert_eq!(
            on_far_end_released(&mut party, SIP_C),
            Some(vec![Action::ClearCwIndicator])
        );
        assert_eq!(
            (party.state, party.selected, party.waiting),
            (FeatureState::TwoWay, Some(SIP_B), None)
        );
        assert!(party.is_plain());

        let mut party = waiting_party(now);
        assert_eq!(
            on_far_end_released(&mut party, SIP_B),
            Some(vec![Action::ReAlert])
        );
        assert_eq!(
            (party.state, party.selected, party.realerting),
            (FeatureState::CwNotification, None, true)
        );
        let (outcome, actions) = on_flash(
            &mut party,
            FlashInput::Bare,
            true,
            &registry(),
            None,
            Instant::now(),
        );
        assert_eq!(outcome, Outcome::Answered);
        assert_eq!(actions, vec![Action::Answer(SIP_C)]);
        assert_eq!(
            (party.state, party.selected, party.held),
            (FeatureState::TwoWay, Some(SIP_C), None)
        );

        let mut party = answered(now);
        assert_eq!(on_far_end_released(&mut party, SIP_B), Some(vec![]));
        assert_eq!(
            (party.state, party.selected, party.held),
            (FeatureState::TwoWay, Some(SIP_C), None)
        );

        let mut party = answered(now);
        assert_eq!(on_far_end_released(&mut party, SIP_C), Some(vec![]));
        assert_eq!(
            (party.state, party.selected, party.held),
            (FeatureState::TwoWay, Some(SIP_B), None)
        );

        let mut plain = two_way();
        assert_eq!(on_far_end_released(&mut plain, SIP_B), None);
    }

    const ADDING_ON: Duration = Duration::from_secs(20);

    fn three_way_flash(party: &mut Party, input: FlashInput) -> (Outcome, Vec<Action>) {
        on_flash(
            party,
            input,
            true,
            &registry(),
            Some(ADDING_ON),
            Instant::now(),
        )
    }

    fn holding_with_third() -> Party {
        let mut party = two_way();
        three_way_flash(&mut party, FlashInput::Digits("5551234".into()));
        attach_third_party(&mut party, SIP_C, FarEndInfo::third_party("5551234".into()));
        party
    }

    #[test]
    fn flash_transitions_for_three_way_calling() {
        let mut party = two_way();
        let (outcome, actions) = three_way_flash(&mut party, FlashInput::Bare);
        assert_eq!(outcome, Outcome::Held);
        assert_eq!(actions, vec![Action::Tone(ToneSignal::DialTone)]);
        assert_eq!(
            (party.state, party.selected, party.held),
            (FeatureState::AddingOn, None, Some(SIP_B))
        );
        assert_eq!(
            party.deadline.map(|(_, timer)| timer),
            Some(PartyTimer::AddingOn)
        );

        let (outcome, actions) = three_way_flash(&mut party, FlashInput::Bare);
        assert_eq!(outcome, Outcome::Retrieved);
        assert_eq!(actions, vec![Action::Tone(ToneSignal::TonesOff)]);
        assert_eq!(
            (party.state, party.selected, party.held, party.deadline),
            (FeatureState::TwoWay, Some(SIP_B), None, None)
        );

        let mut party = two_way();
        three_way_flash(&mut party, FlashInput::Bare);
        let (outcome, actions) = three_way_flash(&mut party, FlashInput::Digits("5551234".into()));
        assert_eq!(outcome, Outcome::ThirdPartyCalled);
        assert_eq!(
            actions,
            vec![
                Action::Tone(ToneSignal::TonesOff),
                Action::Originate("5551234".into())
            ]
        );
        assert_eq!(party.state, FeatureState::HoldingTwoWay);

        let mut party = two_way();
        three_way_flash(&mut party, FlashInput::Bare);
        let (outcome, actions) = three_way_flash(&mut party, FlashInput::FeatureCode("*70".into()));
        assert_eq!(outcome, Outcome::FeatureApplied);
        assert_eq!(actions[0], Action::Tone(ToneSignal::TonesOff));
        assert_eq!(party.state, FeatureState::HoldingTwoWay);
        let (outcome, _) = three_way_flash(&mut party, FlashInput::Bare);
        assert_eq!(outcome, Outcome::Retrieved);
        assert_eq!(party.selected, Some(SIP_B));

        let mut party = holding_with_third();
        assert_eq!(
            (party.selected, party.held, party.added),
            (Some(SIP_C), Some(SIP_B), Some(SIP_C))
        );
        assert_eq!(party.routed(), Some(SIP_C));
        let (outcome, actions) = three_way_flash(&mut party, FlashInput::Bare);
        assert_eq!(outcome, Outcome::Conferenced);
        assert_eq!(actions, vec![Action::StartConference]);
        assert_eq!(party.state, FeatureState::ThreeWay);
        assert_eq!(party.conference_members(), Some([SIP_B, SIP_C]));
        assert_eq!(party.routed(), None);

        let (outcome, actions) = three_way_flash(&mut party, FlashInput::Digits("9".into()));
        assert_eq!(outcome, Outcome::PartyDropped);
        assert_eq!(
            actions,
            vec![Action::StopConference, Action::Release(SIP_C)]
        );
        assert_eq!(
            (party.state, party.selected, party.held, party.added),
            (FeatureState::TwoWay, Some(SIP_B), None, None)
        );
        assert!(party.is_plain());

        let mut party = two_way();
        let (outcome, _) = on_flash(
            &mut party,
            FlashInput::Bare,
            false,
            &registry(),
            Some(ADDING_ON),
            Instant::now(),
        );
        assert_eq!(outcome, Outcome::Denied);
        assert_eq!(party.state, FeatureState::TwoWay);
    }

    #[test]
    fn release_table_for_three_way_calling() {
        let mut party = two_way();
        three_way_flash(&mut party, FlashInput::Bare);
        assert_eq!(on_far_end_released(&mut party, SIP_B), None, "4H");
        assert!(party.is_plain());

        let mut party = holding_with_third();
        assert_eq!(
            on_far_end_released(&mut party, SIP_C),
            Some(vec![Action::Tone(ToneSignal::AbbreviatedReorder)]),
            "5T before answer"
        );
        assert_eq!(
            (party.state, party.selected, party.added),
            (FeatureState::TwoWay, Some(SIP_B), None)
        );

        let mut party = holding_with_third();
        party.far_ends.get_mut(&SIP_C).unwrap().answered = true;
        assert_eq!(on_far_end_released(&mut party, SIP_C), Some(vec![]), "5T");
        assert_eq!(party.selected, Some(SIP_B));

        let mut party = holding_with_third();
        assert_eq!(on_far_end_released(&mut party, SIP_B), Some(vec![]), "5H");
        assert_eq!(
            (party.state, party.selected, party.held, party.added),
            (FeatureState::TwoWay, Some(SIP_C), None, None)
        );

        for (leaving, remaining, row) in [(SIP_C, SIP_B, "6T"), (SIP_B, SIP_C, "6D")] {
            let mut party = holding_with_third();
            three_way_flash(&mut party, FlashInput::Bare);
            assert_eq!(
                on_far_end_released(&mut party, leaving),
                Some(vec![Action::StopConference]),
                "{row}"
            );
            assert_eq!(
                (party.state, party.selected, party.held, party.added),
                (FeatureState::TwoWay, Some(remaining), None, None),
                "{row}"
            );
        }

        let mut party = two_way();
        three_way_flash(&mut party, FlashInput::Digits("5551234".into()));
        assert_eq!(
            third_party_failed(&mut party),
            vec![Action::Tone(ToneSignal::AbbreviatedReorder)]
        );
        assert_eq!(
            (party.state, party.selected),
            (FeatureState::TwoWay, Some(SIP_B))
        );

        let mut party = two_way();
        three_way_flash(&mut party, FlashInput::Bare);
        assert_eq!(
            on_adding_on_timeout(&mut party),
            vec![Action::Tone(ToneSignal::TonesOff)]
        );
        assert_eq!(party.selected, Some(SIP_B));
    }

    #[test]
    fn three_way_states_refuse_call_waiting() {
        let profile = cdma_hlr::model::ServiceProfile::default();
        let mut adding = two_way();
        three_way_flash(&mut adding, FlashInput::Bare);
        let mut conference = holding_with_third();
        three_way_flash(&mut conference, FlashInput::Bare);
        for party in [adding, holding_with_third(), conference] {
            assert_eq!(
                may_offer_call_waiting(&party, &profile),
                Err(CwRefusal::AlreadyWaiting)
            );
        }
    }

    #[test]
    fn offer_conditions() {
        let profile = cdma_hlr::model::ServiceProfile::default();
        let now = Instant::now();
        assert_eq!(may_offer_call_waiting(&two_way(), &profile), Ok(()));
        assert_eq!(
            may_offer_call_waiting(&waiting_party(now), &profile),
            Err(CwRefusal::AlreadyWaiting)
        );
        let mut cancelled = two_way();
        cancelled.cw_cancelled_for_call = true;
        assert_eq!(
            may_offer_call_waiting(&cancelled, &profile),
            Err(CwRefusal::Cancelled)
        );
        let inactive = cdma_hlr::model::ServiceProfile {
            call_waiting_active: false,
            ..profile
        };
        assert_eq!(
            may_offer_call_waiting(&two_way(), &inactive),
            Err(CwRefusal::NotActive)
        );
        let party = waiting_party(now);
        assert_eq!(
            party.deadline.map(|(_, timer)| timer),
            Some(PartyTimer::CwRepeat)
        );
    }

    #[test]
    fn notification_records_follow_p_rev() {
        let caller = single_record(MsInformationRecord {
            record_type: InfoRecordType::CallingPartyNumber as u8,
            content: vec![0x21, 0x35],
        });
        let records = call_waiting_records(Some(caller.clone()), true);
        let types: Vec<u8> = records.records.iter().map(|r| r.record_type).collect();
        assert_eq!(types, vec![0x05, 0x03, 0x15]);
        assert_eq!(records.records[0].content, vec![0x02, 0x40]);
        assert_eq!(records.records[2].content, vec![0x80]);
        let legacy = call_waiting_records(Some(caller), false);
        assert_eq!(legacy.records.len(), 2);
        assert_eq!(tone_record(ToneSignal::Confirm).content, vec![0x01, 0xC0]);
    }

    #[test]
    fn feature_code_longest_match() {
        let mut config = SupplementaryConfig::default();
        config.call_waiting.cancel_feature_code = "*70".into();
        let registry = FeatureCodeRegistry::from_config(&config);
        assert_eq!(
            registry.match_in_call("*705551234"),
            Some((InCallFeature::CancelCallWaiting, "5551234"))
        );
        assert_eq!(registry.match_in_call("*71"), None);
        config.call_waiting.cancel_feature_code.clear();
        assert_eq!(
            FeatureCodeRegistry::from_config(&config).match_in_call("*70"),
            None
        );
    }
}
