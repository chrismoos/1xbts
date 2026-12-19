//! SMS broadcast to the cells of attached base stations with A1 ADDS Page and
//! a Broadcast Address identity (A.S0014-D §2.6.1.1).

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use cdma_common::cmas::{
    CmaeCategory, CmaeExpires, CmasAlert, CmasAlertTextLayout, build_cmas_broadcast,
};
use cdma_common::sms_broadcast::{
    BroadcastBearerData, BroadcastTimeStamp, SmsBroadcastAddress, build_text_broadcast,
    service_category,
};
use cdma_ios::{
    AddsPageAckMessage, AddsPageMessage, AddsUserPart, BroadcastAddress, CellId,
    CellIdentifierList, EncodedA1Message, Message, MessageType, Tag,
};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base_station::{BaseStationId, MscA1Endpoint};
use crate::grpc::events_proto::v1 as events_proto;
use crate::management::ManagementError;
use cdma_rpc_error::ErrorReason;

/// A.S0014-D §5.2.1.14 T3113 default.
const ADDS_PAGE_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const ADDS_PAGE_RETRIES: u32 = 2;
/// Broadcasts with repetitions or acknowledgments outstanding at once.
const MAX_ACTIVE: usize = 8;
/// ZONE_ID of the broadcast address. The network is one broadcast zone.
const ZONE_ID: u8 = 0;
const DEFAULT_MAX_SLOT_CYCLE_INDEX: u8 = 2;
const HISTORY_LIMIT: usize = 64;
/// MESSAGE_ID of the broadcast address is 6 bits (C.S0015-B §3.3.1).
const MESSAGE_ID_MODULUS: u8 = 64;
/// NUM_FIELDS of the Data Burst is 8 bits (C.S0005-E §3.7.2.3.2.9).
const MAX_PAYLOAD_OCTETS: usize = u8::MAX as usize;
/// The handset discard window is 16 × 2^`MAX_SLOT_CYCLE_INDEX` slots of 80 ms
/// (C.S0005-E §2.6.2.1.1.3.4). A repetition inside it reaches nobody new.
const SLOTS_PER_CYCLE_UNIT: u64 = 16;
const SLOT_MILLIS: u64 = 80;
const DISCARD_WINDOW_MARGIN: u64 = 2;
/// Broadcast tags are kept apart from SMS tags, which count up from 1, and
/// OTASP tags, which have the high bit set.
const TAG_BASE: u32 = 0x4000_0000;
const TAG_MASK: u32 = 0x3FFF_FFFF;
const BCD_YEAR_MODULUS: i32 = 100;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepeatPolicy {
    pub count: u32,
    pub interval_secs: u32,
}

impl RepeatPolicy {
    pub const ONCE: Self = Self {
        count: 1,
        interval_secs: 0,
    };
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BroadcastRepeatDefaults {
    pub presidential: RepeatPolicy,
    pub extreme: RepeatPolicy,
    pub severe: RepeatPolicy,
    pub amber: RepeatPolicy,
    pub other: RepeatPolicy,
}

impl Default for BroadcastRepeatDefaults {
    fn default() -> Self {
        let three_minutes = RepeatPolicy {
            count: 3,
            interval_secs: 60,
        };
        Self {
            presidential: three_minutes,
            extreme: three_minutes,
            severe: three_minutes,
            amber: RepeatPolicy {
                count: 2,
                interval_secs: 120,
            },
            other: RepeatPolicy::ONCE,
        }
    }
}

impl BroadcastRepeatDefaults {
    fn for_category(&self, category: u16) -> RepeatPolicy {
        match category {
            service_category::CMAS_PRESIDENTIAL => self.presidential,
            service_category::CMAS_EXTREME => self.extreme,
            service_category::CMAS_SEVERE => self.severe,
            service_category::CMAS_AMBER => self.amber,
            _ => self.other,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BroadcastConfig {
    pub enabled: bool,
    /// The largest MAX_SLOT_CYCLE_INDEX the cells broadcast. It sets the
    /// handset discard window that a repetition interval must exceed.
    pub max_slot_cycle_index: u8,
    pub repeat: BroadcastRepeatDefaults,
    pub cmas_alert_text_layout: CmasAlertTextLayout,
}

impl Default for BroadcastConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_slot_cycle_index: DEFAULT_MAX_SLOT_CYCLE_INDEX,
            repeat: BroadcastRepeatDefaults::default(),
            cmas_alert_text_layout: CmasAlertTextLayout::default(),
        }
    }
}

impl BroadcastConfig {
    fn minimum_interval(&self) -> Duration {
        let window_slots = SLOTS_PER_CYCLE_UNIT << self.max_slot_cycle_index;
        Duration::from_millis(DISCARD_WINDOW_MARGIN * window_slots * SLOT_MILLIS)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellTarget {
    pub node: BaseStationId,
    /// Empty selects every cell of the base station.
    pub cells: Vec<CellId>,
}

#[derive(Debug, Clone)]
pub struct BroadcastRequest {
    pub service_category: u16,
    pub language: u8,
    pub priority: u8,
    pub text: String,
    pub call_back_number: Option<String>,
    /// `None` sends to every cell of every attached base station.
    pub cells: Option<Vec<CellTarget>>,
    /// `None` uses the configured repetition for the service category.
    pub repeat: Option<RepeatPolicy>,
    /// Set for a CMAS alert. `priority` and `call_back_number` are then unused.
    pub cmas: Option<CmasFields>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmasFields {
    pub category: CmaeCategory,
    pub expires_minutes: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CmasSent {
    identifier: u16,
    category: CmaeCategory,
    expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BroadcastAccepted {
    pub id: Uuid,
    pub message_id: u8,
}

struct NodePage {
    node: BaseStationId,
    cells: Option<CellIdentifierList>,
}

struct Submission {
    id: Uuid,
    service_category: u16,
    message_id: u8,
    text: String,
    cmas: Option<CmasSent>,
    address: BroadcastAddress,
    payload: Vec<u8>,
    targets: Vec<NodePage>,
    repeat: RepeatPolicy,
    emissions: u32,
    next_repeat_at: Option<Instant>,
    submitted_at: chrono::DateTime<chrono::Utc>,
    acknowledged: Vec<String>,
    failed: Vec<String>,
    cancelled: bool,
}

impl Submission {
    fn active(&self, pending: &HashMap<u32, PendingAck>) -> bool {
        !self.cancelled
            && (self.next_repeat_at.is_some()
                || pending.values().any(|ack| ack.broadcast_id == self.id))
    }
}

struct PendingAck {
    broadcast_id: Uuid,
    node: BaseStationId,
    message: EncodedA1Message,
    deadline: Instant,
    retries_left: u32,
}

type BuiltBroadcast = (u8, SmsBroadcastAddress, Vec<u8>, Option<CmasSent>);

pub(crate) struct BroadcastCoordinator {
    config: BroadcastConfig,
    next_tag: u32,
    next_cmas_identifier: u16,
    message_ids: HashMap<u16, u8>,
    submissions: VecDeque<Submission>,
    pending: HashMap<u32, PendingAck>,
    events: tokio::sync::broadcast::Sender<events_proto::MscNetworkEvent>,
}

impl BroadcastCoordinator {
    pub(crate) fn new(
        config: BroadcastConfig,
        events: tokio::sync::broadcast::Sender<events_proto::MscNetworkEvent>,
    ) -> Self {
        Self {
            config,
            next_tag: 0,
            next_cmas_identifier: initial_cmas_identifier(),
            message_ids: HashMap::new(),
            submissions: VecDeque::new(),
            pending: HashMap::new(),
            events,
        }
    }

    pub(crate) fn has_tag(&self, tag: u32) -> bool {
        self.pending.contains_key(&tag)
    }

    fn alloc_tag(&mut self) -> u32 {
        self.next_tag = self.next_tag.wrapping_add(1) & TAG_MASK;
        TAG_BASE | self.next_tag
    }

    fn alloc_message_id(&mut self, category: u16) -> u8 {
        let next = self.message_ids.entry(category).or_insert(0);
        let id = *next;
        *next = (*next + 1) % MESSAGE_ID_MODULUS;
        id
    }

    fn active_count(&self) -> usize {
        self.submissions
            .iter()
            .filter(|s| s.active(&self.pending))
            .count()
    }

    pub(crate) async fn submit(
        &mut self,
        request: BroadcastRequest,
        a1: &dyn MscA1Endpoint,
    ) -> Result<BroadcastAccepted, ManagementError> {
        if !self.config.enabled {
            return Err(ManagementError::unavailable(
                ErrorReason::NotConfigured,
                "Broadcast is disabled in the MSC configuration",
            )
            .with("feature", "broadcast"));
        }
        if request.text.trim().is_empty() {
            return Err(ManagementError::rejected(
                ErrorReason::InvalidArgument,
                "The broadcast text must not be empty",
            ));
        }
        if self.active_count() >= MAX_ACTIVE {
            return Err(ManagementError::rejected(
                ErrorReason::InvalidArgument,
                "Too many broadcasts are active",
            )
            .with("max_active", MAX_ACTIVE));
        }
        let repeat = request
            .repeat
            .unwrap_or_else(|| self.config.repeat.for_category(request.service_category));
        let repeat = RepeatPolicy {
            count: repeat.count.max(1),
            ..repeat
        };
        let minimum = self.config.minimum_interval();
        if repeat.count > 1 && Duration::from_secs(u64::from(repeat.interval_secs)) < minimum {
            return Err(ManagementError::rejected(
                ErrorReason::InvalidArgument,
                "The repetition interval is shorter than the handset discard window",
            )
            .with("minimum_interval_secs", minimum.as_secs_f32().ceil() as u32));
        }
        let targets = self.targets(request.cells.as_deref(), a1);
        if targets.is_empty() {
            return Err(ManagementError::unavailable(
                ErrorReason::NotConfigured,
                "No selected base station is attached",
            ));
        }

        let (message_id, address, payload, cmas) = match request.cmas {
            Some(fields) => self.build_cmas(&request, fields)?,
            None => self.build_text(&request)?,
        };
        if payload.len() > MAX_PAYLOAD_OCTETS {
            return Err(ManagementError::rejected(
                ErrorReason::InvalidArgument,
                "The broadcast text does not fit one Data Burst",
            )
            .with("payload_octets", payload.len()));
        }

        let id = Uuid::new_v4();
        let submission = Submission {
            id,
            service_category: request.service_category,
            message_id,
            text: request.text,
            cmas,
            address: ios_address(&address),
            payload,
            targets,
            repeat,
            emissions: 0,
            next_repeat_at: None,
            submitted_at: chrono::Utc::now(),
            acknowledged: Vec::new(),
            failed: Vec::new(),
            cancelled: false,
        };
        info!(
            "MSC: broadcast {id} category=0x{:04X} message_id={message_id} to {} base station(s), {} time(s)",
            submission.service_category,
            submission.targets.len(),
            repeat.count
        );
        self.submissions.push_back(submission);
        while self.submissions.len() > HISTORY_LIMIT {
            self.submissions.pop_front();
        }
        self.emit(id, events_proto::BroadcastEventKind::Submitted, None, None);
        self.send_round(id, a1, Instant::now()).await;
        Ok(BroadcastAccepted { id, message_id })
    }

    fn build_text(
        &mut self,
        request: &BroadcastRequest,
    ) -> Result<BuiltBroadcast, ManagementError> {
        let message_id = self.alloc_message_id(request.service_category);
        let mut bearer = BroadcastBearerData::new(u16::from(message_id), request.text.clone());
        bearer.priority = Some(request.priority);
        bearer.language = Some(request.language);
        bearer.call_back_number = request.call_back_number.clone();
        bearer.time_stamp = Some(time_stamp_now());
        let (address, payload) =
            build_text_broadcast(request.service_category, ZONE_ID, message_id, &bearer).map_err(
                |e| ManagementError::rejected(ErrorReason::InvalidArgument, e.to_string()),
            )?;
        Ok((message_id, address, payload, None))
    }

    fn build_cmas(
        &mut self,
        request: &BroadcastRequest,
        fields: CmasFields,
    ) -> Result<BuiltBroadcast, ManagementError> {
        let identifier = self.next_cmas_identifier;
        let expires_at = chrono::Utc::now()
            + chrono::Duration::minutes(i64::from(fields.expires_minutes.max(1)));
        let alert = CmasAlert {
            service_category: request.service_category,
            identifier,
            category: fields.category,
            expires: CmaeExpires::from_utc(expires_at),
            language: request.language,
            text: request.text.clone(),
        };
        let (address, payload) =
            build_cmas_broadcast(&alert, ZONE_ID, self.config.cmas_alert_text_layout).map_err(
                |e| ManagementError::rejected(ErrorReason::InvalidArgument, e.to_string()),
            )?;
        self.next_cmas_identifier = identifier.wrapping_add(1);
        let sent = CmasSent {
            identifier,
            category: fields.category,
            expires_at,
        };
        Ok((address.message_id, address, payload, Some(sent)))
    }

    fn targets(&self, cells: Option<&[CellTarget]>, a1: &dyn MscA1Endpoint) -> Vec<NodePage> {
        match cells {
            None => a1
                .attached_nodes()
                .into_iter()
                .map(|node| NodePage { node, cells: None })
                .collect(),
            Some(targets) => targets
                .iter()
                .filter(|target| a1.is_attached(&target.node))
                .map(|target| NodePage {
                    node: target.node.clone(),
                    cells: (!target.cells.is_empty())
                        .then(|| CellIdentifierList::Cells(target.cells.clone())),
                })
                .collect(),
        }
    }

    async fn send_round(&mut self, id: Uuid, a1: &dyn MscA1Endpoint, now: Instant) {
        let Some(index) = self.submissions.iter().position(|s| s.id == id) else {
            return;
        };
        let pages: Vec<(BaseStationId, Option<CellIdentifierList>)> = self.submissions[index]
            .targets
            .iter()
            .map(|t| (t.node.clone(), t.cells.clone()))
            .collect();
        for (node, cells) in pages {
            let tag = self.alloc_tag();
            let submission = &self.submissions[index];
            let page = AddsPageMessage {
                mobile_identity: cdma_ios::MobileIdentity::BroadcastAddress(submission.address),
                adds_user_part: AddsUserPart {
                    burst_type: cdma_common::consts::BURST_TYPE_SMS,
                    data: submission.payload.clone(),
                },
                tag: Some(Tag(tag)),
                cell_identifier_list: cells,
                slot_cycle_index: None,
            };
            let message = match page.encode() {
                Ok(payload) => {
                    EncodedA1Message::from_message(&Message::new(MessageType::AddsPage, payload))
                }
                Err(e) => {
                    warn!("MSC: broadcast {id} ADDS Page did not encode: {e}");
                    continue;
                }
            };
            if let Err(e) = a1.send_to_node(&node, message.clone()).await {
                warn!("MSC: broadcast {id} ADDS Page to {node} failed: {e}");
                self.node_failed(id, &node, None);
                continue;
            }
            self.pending.insert(
                tag,
                PendingAck {
                    broadcast_id: id,
                    node,
                    message,
                    deadline: now + ADDS_PAGE_ACK_TIMEOUT,
                    retries_left: ADDS_PAGE_RETRIES,
                },
            );
        }
        let submission = &mut self.submissions[index];
        submission.emissions += 1;
        submission.next_repeat_at = (submission.emissions < submission.repeat.count)
            .then(|| now + Duration::from_secs(u64::from(submission.repeat.interval_secs)));
    }

    pub(crate) fn handle_adds_page_ack(&mut self, msg: &AddsPageAckMessage) {
        let Some(tag) = msg.tag else {
            return;
        };
        let Some(ack) = self.pending.remove(&tag.0) else {
            return;
        };
        match msg.cause {
            None => {
                info!(
                    "MSC: broadcast {} acknowledged by {}",
                    ack.broadcast_id, ack.node
                );
                if let Some(s) = self.submission_mut(ack.broadcast_id)
                    && !s.acknowledged.contains(&ack.node.0)
                {
                    s.acknowledged.push(ack.node.0.clone());
                }
                self.emit(
                    ack.broadcast_id,
                    events_proto::BroadcastEventKind::BsAcknowledged,
                    Some(&ack.node),
                    None,
                );
            }
            Some(cause) => {
                warn!(
                    "MSC: broadcast {} refused by {} cause=0x{:02X}",
                    ack.broadcast_id, ack.node, cause.0
                );
                self.node_failed(ack.broadcast_id, &ack.node, Some(cause.0));
            }
        }
        self.complete_if_done(ack.broadcast_id);
    }

    fn node_failed(&mut self, id: Uuid, node: &BaseStationId, cause: Option<u8>) {
        if let Some(s) = self.submission_mut(id)
            && !s.failed.contains(&node.0)
        {
            s.failed.push(node.0.clone());
        }
        self.emit(
            id,
            events_proto::BroadcastEventKind::BsFailed,
            Some(node),
            cause,
        );
    }

    /// T3113 expiry and due repetitions.
    pub(crate) async fn tick(&mut self, now: Instant, a1: &dyn MscA1Endpoint) {
        let expired: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, ack)| ack.deadline <= now)
            .map(|(tag, _)| *tag)
            .collect();
        for tag in expired {
            let Some(mut ack) = self.pending.remove(&tag) else {
                continue;
            };
            if ack.retries_left == 0 {
                warn!(
                    "MSC: broadcast {} not acknowledged by {} after T3113 retries",
                    ack.broadcast_id, ack.node
                );
                self.node_failed(ack.broadcast_id, &ack.node, None);
                self.complete_if_done(ack.broadcast_id);
                continue;
            }
            ack.retries_left -= 1;
            ack.deadline = now + ADDS_PAGE_ACK_TIMEOUT;
            if let Err(e) = a1.send_to_node(&ack.node, ack.message.clone()).await {
                warn!(
                    "MSC: broadcast {} resend to {} failed: {e}",
                    ack.broadcast_id, ack.node
                );
            }
            self.pending.insert(tag, ack);
        }

        let due: Vec<Uuid> = self
            .submissions
            .iter()
            .filter(|s| !s.cancelled && s.next_repeat_at.is_some_and(|at| at <= now))
            .map(|s| s.id)
            .collect();
        for id in due {
            if let Some(s) = self.submission_mut(id) {
                s.targets.retain(|t| a1.is_attached(&t.node));
            }
            self.send_round(id, a1, now).await;
            self.emit(id, events_proto::BroadcastEventKind::Repeated, None, None);
            self.complete_if_done(id);
        }
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        let acks = self.pending.values().map(|a| a.deadline);
        let repeats = self
            .submissions
            .iter()
            .filter(|s| !s.cancelled)
            .filter_map(|s| s.next_repeat_at);
        acks.chain(repeats).min()
    }

    pub(crate) fn cancel(&mut self, id: Uuid) -> bool {
        let Some(s) = self.submission_mut(id) else {
            return false;
        };
        if s.cancelled {
            return true;
        }
        s.cancelled = true;
        s.next_repeat_at = None;
        self.pending.retain(|_, ack| ack.broadcast_id != id);
        self.emit(id, events_proto::BroadcastEventKind::Cancelled, None, None);
        true
    }

    fn complete_if_done(&mut self, id: Uuid) {
        let done = self
            .submissions
            .iter()
            .find(|s| s.id == id)
            .is_some_and(|s| !s.cancelled && !s.active(&self.pending));
        if done {
            self.emit(id, events_proto::BroadcastEventKind::Completed, None, None);
        }
    }

    fn submission_mut(&mut self, id: Uuid) -> Option<&mut Submission> {
        self.submissions.iter_mut().find(|s| s.id == id)
    }

    pub(crate) fn summaries(&self) -> Vec<events_proto::BroadcastSummary> {
        self.submissions
            .iter()
            .rev()
            .map(|s| events_proto::BroadcastSummary {
                broadcast_id: s.id.to_string(),
                service_category: i32::from(s.service_category),
                message_id: u32::from(s.message_id),
                text: s.text.clone(),
                submitted_at: Some(timestamp(s.submitted_at)),
                acknowledged_base_stations: s.acknowledged.clone(),
                failed_base_stations: s.failed.clone(),
                emissions: s.emissions,
                repeat_count: s.repeat.count,
                repeat_interval_secs: s.repeat.interval_secs,
                active: s.active(&self.pending),
                cancelled: s.cancelled,
                cmas: s.cmas.map(cmas_info),
            })
            .collect()
    }

    fn emit(
        &self,
        id: Uuid,
        kind: events_proto::BroadcastEventKind,
        node: Option<&BaseStationId>,
        cause: Option<u8>,
    ) {
        let Some(s) = self.submissions.iter().find(|s| s.id == id) else {
            return;
        };
        let event = events_proto::BroadcastEvent {
            broadcast_id: id.to_string(),
            kind: kind as i32,
            service_category: i32::from(s.service_category),
            message_id: u32::from(s.message_id),
            base_station_id: node.map(|n| n.0.clone()).unwrap_or_default(),
            text: s.text.clone(),
            emissions: s.emissions,
            repeat_count: s.repeat.count,
            cause: cause.map(u32::from),
            timestamp: Some(timestamp(chrono::Utc::now())),
            cmas: s.cmas.map(cmas_info),
        };
        let _ = self.events.send(events_proto::MscNetworkEvent {
            event: Some(events_proto::msc_network_event::Event::Broadcast(event)),
        });
    }
}

/// The proto CMAS enums are the TIA-1149-0 values plus one.
/// A handset discards every later alert with a `CMAE_identifier` it has
/// already shown, with no time limit (TIA-1149-0 §4.3). Starting from the
/// clock keeps an MSC restart from reusing the identifiers of earlier alerts.
fn initial_cmas_identifier() -> u16 {
    chrono::Utc::now().timestamp() as u16
}

fn cmas_info(sent: CmasSent) -> events_proto::CmasInfo {
    let proto_value = |value: u8| i32::from(value) + 1;
    events_proto::CmasInfo {
        identifier: u32::from(sent.identifier),
        category: proto_value(sent.category.category),
        response_type: proto_value(sent.category.response_type),
        severity: proto_value(sent.category.severity),
        urgency: proto_value(sent.category.urgency),
        certainty: proto_value(sent.category.certainty),
        expires: Some(timestamp(sent.expires_at)),
    }
}

fn ios_address(address: &SmsBroadcastAddress) -> BroadcastAddress {
    BroadcastAddress {
        priority: address.priority,
        message_id: address.message_id,
        zone_id: address.zone_id,
        service: address.service,
        language: address.language,
    }
}

fn time_stamp_now() -> BroadcastTimeStamp {
    use chrono::{Datelike, Timelike};
    let now = chrono::Utc::now();
    BroadcastTimeStamp {
        year: now.year().rem_euclid(BCD_YEAR_MODULUS) as u8,
        month: now.month() as u8,
        day: now.day() as u8,
        hours: now.hour() as u8,
        minutes: now.minute() as u8,
        seconds: now.second() as u8,
    }
}

fn timestamp(at: chrono::DateTime<chrono::Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: at.timestamp(),
        nanos: at.timestamp_subsec_nanos() as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_station::{A1Event, ServedCell};
    use crate::call_control::CallId;
    use cdma_ios::A1TransportError;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeA1 {
        nodes: Vec<BaseStationId>,
        sent: Mutex<Vec<(BaseStationId, AddsPageMessage)>>,
    }

    impl FakeA1 {
        fn with_nodes(names: &[&str]) -> Self {
            Self {
                nodes: names.iter().map(|n| BaseStationId(n.to_string())).collect(),
                sent: Mutex::new(Vec::new()),
            }
        }

        fn take(&self) -> Vec<(BaseStationId, AddsPageMessage)> {
            std::mem::take(&mut *self.sent.lock().unwrap())
        }
    }

    #[async_trait::async_trait]
    impl MscA1Endpoint for FakeA1 {
        async fn recv(&self) -> Option<A1Event> {
            None
        }
        async fn send(&self, _: EncodedA1Message) -> Result<(), A1TransportError> {
            Ok(())
        }
        async fn send_to_node(
            &self,
            node: &BaseStationId,
            message: EncodedA1Message,
        ) -> Result<(), A1TransportError> {
            let decoded = message.decode().expect("A1 frame");
            assert_eq!(decoded.message_type, MessageType::AddsPage);
            let page = AddsPageMessage::decode(&decoded.payload).expect("ADDS Page");
            self.sent.lock().unwrap().push((node.clone(), page));
            Ok(())
        }
        fn bind_call(&self, _: CallId, _: &BaseStationId) {}
        fn release_call(&self, _: CallId) {}
        fn node_for_call(&self, _: CallId) -> Option<BaseStationId> {
            None
        }
        fn is_attached(&self, node: &BaseStationId) -> bool {
            self.nodes.contains(node)
        }
        fn attached_nodes(&self) -> Vec<BaseStationId> {
            self.nodes.clone()
        }
        fn served_cell(&self, _: &BaseStationId, _: CellId) -> Option<ServedCell> {
            None
        }
        fn serving_imsi_prefix(&self, _: &BaseStationId) -> Option<(String, String)> {
            None
        }
    }

    fn coordinator() -> (
        BroadcastCoordinator,
        tokio::sync::broadcast::Receiver<events_proto::MscNetworkEvent>,
    ) {
        let (tx, rx) = tokio::sync::broadcast::channel(64);
        (
            BroadcastCoordinator::new(BroadcastConfig::default(), tx),
            rx,
        )
    }

    fn request(text: &str) -> BroadcastRequest {
        BroadcastRequest {
            service_category: service_category::CMAS_EXTREME,
            language: cdma_common::sms_broadcast::language::ENGLISH,
            priority: cdma_common::sms_broadcast::priority::EMERGENCY,
            text: text.to_string(),
            call_back_number: None,
            cells: None,
            repeat: Some(RepeatPolicy::ONCE),
            cmas: None,
        }
    }

    fn kinds(
        rx: &mut tokio::sync::broadcast::Receiver<events_proto::MscNetworkEvent>,
    ) -> Vec<events_proto::BroadcastEventKind> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let Some(events_proto::msc_network_event::Event::Broadcast(b)) = event.event {
                out.push(b.kind());
            }
        }
        out
    }

    fn ack(page: &AddsPageMessage, cause: Option<u8>) -> AddsPageAckMessage {
        AddsPageAckMessage {
            mobile_identity: page.mobile_identity.clone(),
            tag: page.tag,
            mobile_identity_esn: None,
            cause: cause.map(cdma_ios::Cause),
        }
    }

    #[tokio::test]
    async fn broadcast_pages_every_attached_node_and_completes_on_acks() {
        let a1 = FakeA1::with_nodes(&["bsc-a", "bsc-b"]);
        let (mut coordinator, mut events) = coordinator();

        let accepted = coordinator
            .submit(request("Shelter now"), &a1)
            .await
            .unwrap();
        let sent = a1.take();
        assert_eq!(sent.len(), 2);
        for (_, page) in &sent {
            let cdma_ios::MobileIdentity::BroadcastAddress(address) = page.mobile_identity else {
                panic!("broadcast identity expected");
            };
            assert_eq!(address.service, service_category::CMAS_EXTREME);
            assert_eq!(address.message_id, accepted.message_id);
            assert_eq!(
                page.adds_user_part.burst_type,
                cdma_common::consts::BURST_TYPE_SMS
            );
            assert!(coordinator.has_tag(page.tag.unwrap().0));
            let decoded = cdma_common::sms::decode_mt_sms(&page.adds_user_part.data)
                .expect("broadcast decodes");
            assert_eq!(decoded.text, "Shelter now");
            assert_eq!(
                decoded.service_category,
                Some(service_category::CMAS_EXTREME)
            );
        }

        coordinator.handle_adds_page_ack(&ack(&sent[0].1, None));
        coordinator.handle_adds_page_ack(&ack(&sent[1].1, Some(0x21)));
        let summary = &coordinator.summaries()[0];
        assert_eq!(
            summary.acknowledged_base_stations,
            vec![sent[0].0.0.clone()]
        );
        assert_eq!(summary.failed_base_stations, vec![sent[1].0.0.clone()]);
        assert!(!summary.active);
        use events_proto::BroadcastEventKind as K;
        assert_eq!(
            kinds(&mut events),
            vec![K::Submitted, K::BsAcknowledged, K::BsFailed, K::Completed]
        );
    }

    #[tokio::test]
    async fn message_id_advances_per_category() {
        let a1 = FakeA1::with_nodes(&["bsc"]);
        let (mut coordinator, _events) = coordinator();
        let first = coordinator.submit(request("one"), &a1).await.unwrap();
        let second = coordinator.submit(request("two"), &a1).await.unwrap();
        let mut weather = request("rain");
        weather.service_category = service_category::LOCAL_WEATHER;
        let other = coordinator.submit(weather, &a1).await.unwrap();
        assert_eq!((first.message_id, second.message_id), (0, 1));
        assert_eq!(other.message_id, 0);
    }

    #[tokio::test]
    async fn unanswered_page_is_resent_after_t3113_then_fails() {
        let a1 = FakeA1::with_nodes(&["bsc"]);
        let (mut coordinator, mut events) = coordinator();
        coordinator.submit(request("test"), &a1).await.unwrap();
        let first = a1.take();
        let start = Instant::now();
        let timeout = ADDS_PAGE_ACK_TIMEOUT;

        coordinator.tick(start + timeout, &a1).await;
        let resent = a1.take();
        assert_eq!(resent.len(), 1);
        assert_eq!(resent[0].1.tag, first[0].1.tag);
        coordinator.tick(start + timeout * 2, &a1).await;
        assert_eq!(a1.take().len(), 1);
        coordinator.tick(start + timeout * 3, &a1).await;
        assert!(a1.take().is_empty());

        use events_proto::BroadcastEventKind as K;
        assert_eq!(
            kinds(&mut events),
            vec![K::Submitted, K::BsFailed, K::Completed]
        );
        assert_eq!(coordinator.next_deadline(), None);
    }

    #[tokio::test]
    async fn repetitions_follow_the_interval_and_stop_on_cancel() {
        let a1 = FakeA1::with_nodes(&["bsc"]);
        let (mut coordinator, mut events) = coordinator();
        let mut repeated = request("repeat");
        repeated.repeat = Some(RepeatPolicy {
            count: 3,
            interval_secs: 60,
        });
        let accepted = coordinator.submit(repeated, &a1).await.unwrap();
        let first = a1.take();
        coordinator.handle_adds_page_ack(&ack(&first[0].1, None));

        let start = Instant::now();
        coordinator.tick(start + Duration::from_secs(61), &a1).await;
        let second = a1.take();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].1.adds_user_part, first[0].1.adds_user_part);
        assert_ne!(second[0].1.tag, first[0].1.tag);

        assert!(coordinator.cancel(accepted.id));
        coordinator
            .tick(start + Duration::from_secs(200), &a1)
            .await;
        assert!(a1.take().is_empty());
        let summary = &coordinator.summaries()[0];
        assert_eq!(summary.emissions, 2);
        assert!(summary.cancelled);
        use events_proto::BroadcastEventKind as K;
        assert_eq!(
            kinds(&mut events),
            vec![K::Submitted, K::BsAcknowledged, K::Repeated, K::Cancelled]
        );
    }

    #[tokio::test]
    async fn interval_inside_the_discard_window_is_rejected() {
        let a1 = FakeA1::with_nodes(&["bsc"]);
        let (mut coordinator, _events) = coordinator();
        let mut quick = request("quick");
        quick.repeat = Some(RepeatPolicy {
            count: 2,
            interval_secs: 5,
        });
        assert!(coordinator.submit(quick, &a1).await.is_err());
        assert!(a1.take().is_empty());
    }

    #[tokio::test]
    async fn cell_targets_carry_a_cell_identifier_list() {
        let a1 = FakeA1::with_nodes(&["bsc", "other"]);
        let (mut coordinator, _events) = coordinator();
        let mut targeted = request("targeted");
        let cell = CellId {
            cell: 12,
            sector: 1,
        };
        targeted.cells = Some(vec![
            CellTarget {
                node: BaseStationId("bsc".into()),
                cells: vec![cell],
            },
            CellTarget {
                node: BaseStationId("detached".into()),
                cells: Vec::new(),
            },
        ]);
        coordinator.submit(targeted, &a1).await.unwrap();
        let sent = a1.take();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, BaseStationId("bsc".into()));
        assert_eq!(
            sent[0].1.cell_identifier_list,
            Some(CellIdentifierList::Cells(vec![cell]))
        );
    }

    #[tokio::test]
    async fn cmas_alert_keeps_its_identifier_on_every_repetition() {
        let a1 = FakeA1::with_nodes(&["bsc"]);
        let (mut coordinator, mut events) = coordinator();
        let mut alert = request("Tornado warning. Take shelter now.");
        alert.cmas = Some(CmasFields {
            category: CmaeCategory {
                category: cdma_common::cmas::category::MET,
                response_type: cdma_common::cmas::response_type::SHELTER,
                severity: cdma_common::cmas::severity::EXTREME,
                urgency: cdma_common::cmas::urgency::IMMEDIATE,
                certainty: cdma_common::cmas::certainty::OBSERVED,
            },
            expires_minutes: 60,
        });
        alert.repeat = Some(RepeatPolicy {
            count: 2,
            interval_secs: 60,
        });
        let initial = coordinator.next_cmas_identifier;
        coordinator.submit(alert.clone(), &a1).await.unwrap();
        let first = a1.take();
        coordinator
            .tick(Instant::now() + Duration::from_secs(61), &a1)
            .await;
        let second = a1.take();
        assert_eq!(second[0].1.adds_user_part, first[0].1.adds_user_part);

        let page = &first[0].1;
        let cdma_ios::MobileIdentity::BroadcastAddress(address) = page.mobile_identity else {
            panic!("broadcast identity expected");
        };
        assert_eq!(
            address.priority,
            cdma_common::sms_broadcast::priority::EMERGENCY
        );
        let decoded = cdma_common::sms::decode_mt_sms(&page.adds_user_part.data).unwrap();
        let cmas = decoded.cmas.expect("CMAS Message decodes");
        assert_eq!(cmas.text, "Tornado warning. Take shelter now.");
        assert_eq!(cmas.identifier.unwrap().identifier, initial);
        assert_eq!(
            cmas.category.unwrap().category,
            cdma_common::cmas::category::MET
        );

        let summary_cmas = coordinator.summaries()[0].cmas.unwrap();
        assert_eq!(summary_cmas.identifier, u32::from(initial));
        assert_eq!(summary_cmas.category(), events_proto::CmasCategory::Met);
        assert!(kinds(&mut events).contains(&events_proto::BroadcastEventKind::Repeated));

        coordinator.submit(alert, &a1).await.unwrap();
        let next = a1.take();
        let decoded = cdma_common::sms::decode_mt_sms(&next[0].1.adds_user_part.data).unwrap();
        assert_eq!(
            decoded.cmas.unwrap().identifier.unwrap().identifier,
            initial.wrapping_add(1)
        );
    }

    #[tokio::test]
    async fn cmas_alert_with_a_non_cmas_class_is_refused() {
        let a1 = FakeA1::with_nodes(&["bsc"]);
        let (mut coordinator, _events) = coordinator();
        let mut alert = request("x");
        alert.service_category = service_category::LOCAL_WEATHER;
        alert.cmas = Some(CmasFields {
            category: CmaeCategory {
                category: 0,
                response_type: 0,
                severity: 0,
                urgency: 0,
                certainty: 0,
            },
            expires_minutes: 60,
        });
        assert!(coordinator.submit(alert, &a1).await.is_err());
        assert!(a1.take().is_empty());
    }

    #[tokio::test]
    async fn disabled_broadcast_is_refused() {
        let a1 = FakeA1::with_nodes(&["bsc"]);
        let (tx, _rx) = tokio::sync::broadcast::channel(4);
        let mut coordinator = BroadcastCoordinator::new(
            BroadcastConfig {
                enabled: false,
                ..BroadcastConfig::default()
            },
            tx,
        );
        assert!(coordinator.submit(request("x"), &a1).await.is_err());
    }
}
