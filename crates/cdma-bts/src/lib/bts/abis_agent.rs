//! BTS-side Abis agent: consumes decoded Abis control messages from the
//! TCP transport, dispatches to `TrafficResourceService`, and produces
//! response messages.
//!
//! One `AbisAgent` per BTS peer. It owns per-CCR session state and drives
//! `TrafficSetupProcedure` / `TrafficReleaseProcedure` instances for each
//! active call connection.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{debug, info, warn};

use cdma_abis::bearer::ChannelFamily;
use cdma_abis::bearer_transport::BearerTransport;
use cdma_abis::control::typed::{
    A3ConnectInformation, BurstCommitMessage, BurstRequestMessage, BurstResponseMessage, CellId,
    CellIdWithMscId, CellInfoRecord, ChannelElementStatus, CorrelationId, ForwardBurstRadioInfo,
    PhysicalChannelInfo, PhysicalChannelType, PilotGatingRate, TrafficChannelStatusMessage,
    TrafficCircuitId,
};
use cdma_abis::control::{
    AbisMessage, AbisTimerKind, BtsReleaseAckMessage, BtsReleaseMessage, BtsReleaseRequestMessage,
    BtsSetupAckMessage, BtsSetupMessage, CallConnectionReference, ConnectAckMessage,
    ConnectMessage, MessageType, PchMessageTransferAckMessage, PchMessageTransferMessage,
    RemoveAckMessage, RemoveMessage, TrafficReleaseProcedure, TrafficSetupProcedure,
    TrafficSetupState, TrafficSetupTimeoutAction,
};
use cdma_abis::control::{decode, encode};

use parking_lot::Mutex;

use super::paging_supplier::{PagingRetryEvent, PagingSupplierState, PendingPageRecord};
use super::resource_controller::TrafficResourceService;
use super::traffic_lac::{TrafficArqConfig, TrafficChannelArqState, TrafficLacEvent};
use crate::bts::AccessChannelEvent;
use crate::lac::message_types::{MessageId, WireChannel};
use crate::lac::paging_messages::{
    ChannelAssignmentMessage, ExtendedChannelAssignmentMessage, ForwardDataBurstMessage,
    GeneralPageMessage, MsAddress, MsPageAddress,
};
use crate::phy::coding::long_code::LongCodeGenerator;
use crate::receiver::access_layer3::AccessMessage;
use cdma_common::bits::Bitstream;
use cdma_common::consts::reverse_fch_gating_supported;
use cdma_common::sch::Rc3FschProfile;

pub(crate) fn abis_message_from_typed(bytes: &[u8]) -> Option<AbisMessage> {
    match decode(bytes) {
        Ok(msg) => Some(msg),
        Err(e) => {
            warn!("abis_agent: failed to build AbisMessage from typed: {e}");
            None
        }
    }
}

fn profile_from_sch_rate_index(index: u8) -> Option<Rc3FschProfile> {
    match index {
        0x1 => Rc3FschProfile::from_rate_bps(19_200),
        0x2 => Rc3FschProfile::from_rate_bps(38_400),
        0x3 => Rc3FschProfile::from_rate_bps(76_800),
        0x4 => Rc3FschProfile::from_rate_bps(153_600),
        _ => None,
    }
}

pub(super) fn cam_radio_config(
    cam: &ChannelAssignmentMessage,
    requested_service_option: Option<u16>,
) -> Result<(u8, u8), String> {
    cam.initial_radio_config(requested_service_option)
        .ok_or_else(|| {
            format!(
                "unsupported CAM ASSIGN_MODE=0b{:03b} GRANTED_MODE={:?} DEFAULT_CONFIG={:?} SO={:?}",
                cam.assign_mode, cam.granted_mode, cam.default_config, requested_service_option
            )
        })
}

struct CommitParameters {
    for_rc: u8,
    rev_rc: u8,
    fpc_subchan_gain: u8,
    rev_fch_gating_mode: bool,
    join: Option<cdma_common::traffic::TrafficJoin>,
}

fn commit_session(
    controller: &TrafficResourceService,
    ccr: CallConnectionReference,
    session: &mut Session,
    parameters: CommitParameters,
    events: &mut Vec<AbisAgentEvent>,
) {
    let CommitParameters {
        for_rc,
        rev_rc,
        fpc_subchan_gain,
        rev_fch_gating_mode,
        join,
    } = parameters;
    let walsh_code = session.walsh_code;
    let Some(lc_gen) = session.lc_gen.take() else {
        warn!(
            "abis_agent: session walsh {} already consumed lc_gen",
            walsh_code
        );
        return;
    };
    let rev_fch_gating_mode = rev_fch_gating_mode && reverse_fch_gating_supported(rev_rc);

    match for_rc {
        r if r >= 3 => {
            let channel = controller.commit_rc3_traffic(walsh_code, lc_gen, fpc_subchan_gain);
            channel.channel.set_rev_fch_gating_mode(rev_fch_gating_mode);
        }
        2 => {
            controller.commit_rc2_traffic(walsh_code, lc_gen, fpc_subchan_gain);
        }
        _ => {
            controller.commit_rc1_traffic(walsh_code, lc_gen, fpc_subchan_gain);
        }
    }

    controller.install_rx_request(super::handle::TrafficRxRequest {
        long_code_privacy: session.privacy.clone(),
        walsh_code,
        esn: session.esn,
        assigned_rev_rc: rev_rc,
        preamble_num_pcgs: None,
        rev_fch_gating_mode,
        join,
    });
    session.committed = true;

    if session.setup.state() == TrafficSetupState::Connected && session.traffic_lac.is_none() {
        session.traffic_lac = Some(TrafficChannelArqState::new(TrafficArqConfig::default()));
    }

    info!(
        "abis_agent: committed traffic channel walsh={} RC{}/{} for CCR {:?}{}",
        walsh_code,
        for_rc,
        rev_rc,
        ccr,
        if join.is_some() {
            " (soft handoff addition)"
        } else {
            ""
        }
    );

    events.push(AbisAgentEvent::TrafficConnected { ccr, walsh_code });
}

pub const RADIO_LINK_CHECK_INTERVAL: Duration = Duration::from_millis(100);
/// A channel with fewer than `RADIO_LINK_MIN_VALID_FRAMES` valid reverse frames
/// in this long is released.
const RADIO_LINK_LOSS: Duration = Duration::from_secs(4);
/// Noise passes the eighth-rate frame check about once a second, so one valid
/// frame does not prove the mobile is there.
const RADIO_LINK_MIN_VALID_FRAMES: usize = 10;
const _: () = assert!(RADIO_LINK_MIN_VALID_FRAMES <= super::power_control::VALID_FRAME_HISTORY);
const RADIO_LINK_NEVER_UP: Duration = Duration::from_secs(5);
/// A base station added in soft handoff finds the mobile within a few frames
/// or not at all, so it asks for release sooner. The BSC normally drops such
/// a leg first, on its own configured bound.
const JOIN_NEVER_UP: Duration = Duration::from_secs(4);
/// CDMA Serving One Way Delay is in units of 100 ns (A.S0003-A §7.24). §7.30
/// states no unit for CDMA Target One Way Delay, which is read the same way.
const ONE_WAY_DELAY_UNIT_NS: u64 = 100;
const NS_PER_SECOND: u64 = 1_000_000_000;
/// A.S0003-A §6.2.19 Trelreqb: the BTS resends a BTS Release Request the BSC
/// has not answered.
const RELEASE_REQUEST_RESEND: Duration = Duration::from_secs(5);
const RELEASE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-CCR session tracking on the BTS side.
struct Session {
    walsh_code: u8,
    esn: u32,
    lc_gen: Option<LongCodeGenerator>,
    privacy: Option<Arc<cdma_common::phy::long_code_privacy::LongCodePrivacy>>,
    committed: bool,
    setup: TrafficSetupProcedure,
    release: TrafficReleaseProcedure,
    traffic_lac: Option<TrafficChannelArqState>,
    /// F-SCH code allocated through the Abis Burst path for this FCH session,
    /// or `None` before supplemental allocation. Freed when the session is
    /// removed.
    sch_walsh_code: Option<u8>,
    sch_connect_pending: bool,
    /// Service option from the BTS Setup Service Option element.
    requested_service_option: Option<u16>,
    set_up_at: Instant,
    release_requested_at: Option<Instant>,
    release_request_resent: bool,
    /// Set for a soft handoff addition, which commits without a channel
    /// assignment message.
    join: Option<SessionJoin>,
}

#[derive(Debug, Clone, Copy)]
struct SessionJoin {
    for_rc: u8,
    rev_rc: u8,
    expected_delay_chips: u32,
}

/// Radio configuration of a call from the standard BTS Setup elements. The
/// first physical channel is IS-95 for RC1 and RC2, where the service option's
/// multiplex option tells them apart, and FCH for RC3.
fn join_radio_config(setup: &BtsSetupMessage) -> (u8, u8) {
    const RC3: u8 = 3;
    const RC1: u8 = 1;
    let is_95 = setup
        .physical_channel_info
        .as_ref()
        .and_then(|info| info.physical_channels.first())
        .is_some_and(|channel| *channel == PhysicalChannelType::Is95);
    if !is_95 {
        return (RC3, RC3);
    }
    let rc = setup
        .service_option
        .and_then(|so| crate::lac::paging_messages::service_option_default_rc(so.0))
        .unwrap_or(RC1);
    (rc, rc)
}

/// Chips the mobile's signal is expected behind system time at a base station
/// added in soft handoff: its transmit timing follows the serving cell's
/// forward path, and the signal then crosses the path to this one.
fn join_expected_delay_chips(serving_100ns: u16, target_100ns: u16) -> u32 {
    let delay_ns = (u64::from(serving_100ns) + u64::from(target_100ns)) * ONE_WAY_DELAY_UNIT_NS;
    let chips = delay_ns * cdma_common::consts::SR1_CHIP_RATE_HZ as u64 / NS_PER_SECOND;
    chips as u32
}

/// Events emitted by the agent to BTS-internal consumers.
#[derive(Debug)]
pub enum AbisAgentEvent {
    /// A traffic channel was successfully set up.
    TrafficConnected {
        ccr: CallConnectionReference,
        walsh_code: u8,
    },
    /// A traffic channel was released and deallocated.
    TrafficReleased {
        ccr: CallConnectionReference,
        walsh_code: u8,
    },
    BtsReleaseInitiated {
        ccr: CallConnectionReference,
        walsh_code: u8,
    },
    /// Forward traffic signaling frames ready for air-interface transmission.
    ForwardTrafficFrames {
        walsh_code: u8,
        frames: Vec<cdma_common::bits::Bitstream>,
    },
    /// A paging channel directed SDU failed delivery after exhausting retries.
    /// The caller should send the encoded Abis response messages.
    PagingRetryFailed { responses: Vec<AbisMessage> },
}

/// Configuration for the BTS Abis agent.
#[derive(Debug, Clone)]
pub struct AbisAgentConfig {
    /// BTS pilot PN offset (0..511), used in Connect information.
    pub pilot_pn: u16,
    /// Cell identifier (cell_id, sector) for this BTS.
    pub cell_id: CellId,
    /// MSC identifier used in TrafficChannelStatus reports.
    pub mscid: u32,
    pub radio_link_loss_release: bool,
}

/// BTS-side Abis message handler.
///
/// Processes incoming Abis control messages from the BSC, allocates/deallocates
/// BTS resources via `TrafficResourceService`, and returns response messages
/// to send back over the transport.
pub struct AbisAgent {
    config: AbisAgentConfig,
    controller: Arc<TrafficResourceService>,
    sessions: HashMap<CallConnectionReference, Session>,
    paging_state: Option<Arc<Mutex<PagingSupplierState>>>,
    bearer: Option<Arc<BearerTransport>>,
}

/// The BTS UDP port, or the code channel without a bearer transport.
fn traffic_circuit_id(
    bearer: &Option<Arc<BearerTransport>>,
    family: ChannelFamily,
    code: u8,
) -> TrafficCircuitId {
    let traffic_circuit_identifier = match bearer {
        Some(bearer) => match bearer.open_bearer(family, code as u32) {
            Ok(port) => port,
            Err(e) => {
                warn!("abis_agent: cannot open {family:?} bearer {code}: {e}");
                code as u16
            }
        },
        None => code as u16,
    };
    TrafficCircuitId {
        traffic_circuit_identifier,
        traffic_connection_identifier: 0,
    }
}

fn sch_connect(
    ccr: CallConnectionReference,
    config: &AbisAgentConfig,
    traffic_circuit_id: TrafficCircuitId,
    code: u8,
) -> Option<AbisMessage> {
    let connect = ConnectMessage {
        call_connection_reference: ccr,
        correlation_id: None,
        sdu_id: None,
        connect_information: vec![A3ConnectInformation {
            physical_channel_type: PhysicalChannelType::Sch,
            new_a3: true,
            cell_info_records: vec![CellInfoRecord {
                cell: config.cell_id,
                qof_mask: 0,
                new_cell: true,
                power_combine_indication: false,
                pilot_pn: config.pilot_pn,
                code_channel: code,
            }],
            traffic_circuit_id,
            extended_handoff_direction_parameters: None,
            channel_element_id: vec![code],
            a3_originating_id: 1,
            a7_destination_id: 0,
        }],
        physical_channel_info: PhysicalChannelInfo {
            frame_offset: 0,
            pilot_gating_rate: PilotGatingRate::Full,
            arfcn: 0,
            otd: false,
            physical_channels: vec![PhysicalChannelType::Sch],
        },
    };
    match connect.encode() {
        Ok(bytes) => abis_message_from_typed(&bytes),
        Err(e) => {
            warn!("abis_agent: SCH Connect encode failed: {e}");
            None
        }
    }
}

fn free_traffic(
    controller: &TrafficResourceService,
    bearer: &Option<Arc<BearerTransport>>,
    walsh_code: u8,
) {
    controller.deallocate_traffic(walsh_code);
    if let Some(bearer) = bearer {
        bearer.close_bearer(ChannelFamily::Fch, walsh_code as u32);
    }
}

fn free_sch(controller: &TrafficResourceService, bearer: &Option<Arc<BearerTransport>>, code: u8) {
    controller.deallocate_sch(code);
    if let Some(bearer) = bearer {
        bearer.close_bearer(ChannelFamily::Sch, code as u32);
    }
}

impl AbisAgent {
    /// Creates a new Abis agent backed by the given resource controller.
    pub fn new(config: AbisAgentConfig, controller: Arc<TrafficResourceService>) -> Self {
        Self {
            config,
            controller,
            sessions: HashMap::new(),
            paging_state: None,
            bearer: None,
        }
    }

    pub fn set_bearer_transport(&mut self, bearer: Arc<BearerTransport>) {
        self.bearer = Some(bearer);
    }

    /// Release every traffic channel and SCH this agent holds.
    ///
    /// The BSC that allocated them is gone, so nothing will ever send the
    /// Remove that would free them. Without this they keep transmitting for
    /// the life of the BTS process.
    pub fn release_all(&mut self) {
        for (ccr, session) in self.sessions.drain() {
            info!(
                "abis_agent: releasing walsh={} for CCR {:?} after Abis disconnect",
                session.walsh_code, ccr
            );
            free_traffic(&self.controller, &self.bearer, session.walsh_code);
            self.controller.request_rx_removal(session.walsh_code);
            if let Some(sch_walsh_code) = session.sch_walsh_code {
                free_sch(&self.controller, &self.bearer, sch_walsh_code);
            }
        }
        if let Some(state) = &self.paging_state {
            state.lock().clear_ack_notifications();
        }
    }

    /// Attach the paging supplier state for L2 ack notification tracking.
    pub fn set_paging_state(&mut self, state: Arc<Mutex<PagingSupplierState>>) {
        self.paging_state = Some(state);
    }

    /// Processes an incoming Abis message and returns response messages to send
    /// back to the BSC, plus any internal events for BTS consumers.
    pub fn handle_message(
        &mut self,
        message: &AbisMessage,
    ) -> (Vec<AbisMessage>, Vec<AbisAgentEvent>) {
        info!("BTS Abis: rx {:?}", message.message_type);
        let mut responses = Vec::new();
        let mut events = Vec::new();

        match message.message_type {
            MessageType::BtsSetup => {
                self.handle_bts_setup(message, &mut responses, &mut events);
            }
            MessageType::ConnectAck => {
                self.handle_connect_ack(message, &mut responses, &mut events);
            }
            MessageType::BtsRelease => {
                self.handle_bts_release(message, &mut responses, &mut events);
            }
            MessageType::Remove => {
                self.handle_remove(message, &mut responses, &mut events);
            }
            MessageType::PchMessageTransfer => {
                self.handle_pch_msg_transfer(message, &mut responses, &mut events);
            }
            MessageType::BurstRequest => {
                self.handle_burst_request(message, &mut responses);
            }
            MessageType::BurstCommit => {
                self.handle_burst_commit(message);
            }
            other => {
                warn!("abis_agent: unhandled message type {:?}", other);
            }
        }

        (responses, events)
    }

    /// Check if an access channel event carries a valid ACK that matches a
    /// pending Abis ack-notify request. Returns a `PchMessageTransferAck`
    /// response message with `bts_l2_termination=true` if so.
    pub fn check_access_ack_notify(&self, event: &AccessChannelEvent) -> Vec<AbisMessage> {
        if !event.valid_ack {
            return Vec::new();
        }
        let Some(ack_seq) = event.ack_seq else {
            return Vec::new();
        };
        let Some(ref paging_state) = self.paging_state else {
            return Vec::new();
        };
        let addr = access_event_to_ms_address(event);
        let Some(addr) = addr else {
            return Vec::new();
        };
        let corr_id = {
            let mut state = paging_state.lock();
            state.check_ack_notify(&addr, ack_seq).or_else(|| {
                event
                    .esn
                    .and_then(|esn| state.check_ack_notify(&MsAddress::Esn(esn), ack_seq))
            })
        };
        let Some(corr_id) = corr_id else {
            return Vec::new();
        };
        debug!(
            "abis_agent: L2 ack notify correlation_id={} ack_seq={}",
            corr_id, ack_seq
        );
        let l2_ack = PchMessageTransferAckMessage {
            correlation_id: Some(cdma_abis::control::CorrelationId(corr_id)),
            cause: None,
            bts_l2_termination: Some(true),
        };
        match l2_ack.encode() {
            Ok(bytes) => match abis_message_from_typed(&bytes) {
                Some(msg) => vec![msg],
                None => Vec::new(),
            },
            Err(_) => Vec::new(),
        }
    }

    /// Record the ARQ msg_seq from an access probe so the paging supplier
    /// can stamp valid_ack + ack_seq on the next directed SDU to this mobile.
    pub fn record_access_msg_seq(&self, event: &AccessChannelEvent) {
        let Some(msg_seq) = event.msg_seq else {
            return;
        };
        let Some(ref paging_state) = self.paging_state else {
            return;
        };
        let Some(addr) = access_event_to_ms_address(event) else {
            return;
        };
        let mut state = paging_state.lock();
        if event.imsi_class == Some(0)
            && let (Some(s1), Some(s2), Some(esn)) = (event.imsi_m_s1, event.imsi_m_s2, event.esn)
        {
            state.learn_mobile_identity(s1, s2, esn);
        }
        state.record_received_pdu(&addr, msg_seq, event.ack_req);
        // The BSC may address this mobile by ESN, and that message must
        // acknowledge the same access probe.
        if let Some(esn) = event.esn {
            state.record_received_pdu(&MsAddress::Esn(esn), msg_seq, event.ack_req);
        }
    }

    /// Cancel pending page records when a Page Response is received on the
    /// access channel. Called from the BTS access event handler.
    pub fn check_page_response_cancel(&self, event: &AccessChannelEvent) -> Vec<AbisMessage> {
        let Some(AccessMessage::PageResponse(_)) = event.decoded_l3 else {
            return Vec::new();
        };
        let Some(ref paging_state) = self.paging_state else {
            return Vec::new();
        };
        let page_addr = if let (Some(s1), Some(s2)) = (event.imsi_m_s1, event.imsi_m_s2) {
            Some(MsPageAddress::ImsiS {
                imsi_m_s1: s1,
                imsi_m_s2: s2,
                mcc: event.imsi_mcc,
                imsi_11_12: event.imsi_11_12,
            })
        } else if let Some(esn) = event.esn {
            Some(MsPageAddress::Esn(esn))
        } else {
            None
        };
        if let Some(addr) = page_addr {
            let correlations = paging_state.lock().complete_pages_for_address(&addr);
            if !correlations.is_empty() {
                info!(
                    "abis_agent: completed {} pending page record(s) on Page Response from {:?}",
                    correlations.len(),
                    addr,
                );
            }
            return correlations
                .into_iter()
                .filter_map(|correlation_id| {
                    let ack = PchMessageTransferAckMessage {
                        correlation_id: Some(CorrelationId(correlation_id)),
                        cause: None,
                        bts_l2_termination: Some(true),
                    };
                    ack.encode()
                        .ok()
                        .and_then(|bytes| abis_message_from_typed(&bytes))
                })
                .collect();
        }
        Vec::new()
    }

    /// Returns the number of active sessions.
    pub fn active_session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Returns the Walsh code allocated for a given CCR, if any.
    pub fn walsh_code_for(&self, ccr: &CallConnectionReference) -> Option<u8> {
        self.sessions.get(ccr).map(|s| s.walsh_code)
    }

    /// A.S0003-A §6.2.19 allows only OAM&P intervention, Packet Data Going
    /// Dormant and Equipment failure as causes, none of which is a lost radio
    /// link, so the cause is left out. The BSC reports Radio interface
    /// failure to the MSC.
    fn request_release(
        &mut self,
        ccr: CallConnectionReference,
        now: Instant,
        responses: &mut Vec<AbisMessage>,
        events: &mut Vec<AbisAgentEvent>,
    ) {
        let Some(session) = self.sessions.get_mut(&ccr) else {
            return;
        };
        let request = BtsReleaseRequestMessage {
            call_connection_reference: ccr,
            cause: None,
            manufacturer_specific_records: None,
        };
        match request.encode() {
            Ok(bytes) => {
                if let Some(msg) = abis_message_from_typed(&bytes) {
                    responses.push(msg);
                    session.release_requested_at.get_or_insert(now);
                    events.push(AbisAgentEvent::BtsReleaseInitiated {
                        ccr,
                        walsh_code: session.walsh_code,
                    });
                }
            }
            Err(e) => warn!("abis_agent: BtsReleaseRequest encode failed: {e}"),
        }
    }

    /// A lost channel the BSC has not released within `RELEASE_REQUEST_TIMEOUT` is
    /// freed locally, so a mobile the BTS can no longer hear is not kept
    /// transmitting.
    pub fn check_radio_links(&mut self, now: Instant) -> (Vec<AbisMessage>, Vec<AbisAgentEvent>) {
        let mut responses = Vec::new();
        let mut events = Vec::new();
        let mut lost = Vec::new();
        let mut resend = Vec::new();
        let mut unanswered = Vec::new();
        let power_control = self.controller.power_control();
        for (&ccr, session) in &self.sessions {
            if let Some(requested_at) = session.release_requested_at {
                let waited = now.saturating_duration_since(requested_at);
                if waited >= RELEASE_REQUEST_TIMEOUT {
                    unanswered.push(ccr);
                } else if waited >= RELEASE_REQUEST_RESEND && !session.release_request_resent {
                    resend.push(ccr);
                }
                continue;
            }
            if !self.config.radio_link_loss_release {
                continue;
            }
            let last_valid =
                power_control.valid_frame_at(session.walsh_code, RADIO_LINK_MIN_VALID_FRAMES - 1);
            let lost_link = match last_valid {
                Some(at) => now.saturating_duration_since(at) >= RADIO_LINK_LOSS,
                None => {
                    let never_up = if session.join.is_some() {
                        JOIN_NEVER_UP
                    } else {
                        RADIO_LINK_NEVER_UP
                    };
                    now.saturating_duration_since(session.set_up_at) >= never_up
                }
            };
            if lost_link {
                lost.push((ccr, session.walsh_code, last_valid));
            }
        }

        for (ccr, walsh_code, last_valid) in lost {
            match last_valid {
                Some(at) => warn!(
                    "abis_agent: walsh={} decoded fewer than {} valid reverse frames in {:.1}s, requesting release for CCR {:?}",
                    walsh_code,
                    RADIO_LINK_MIN_VALID_FRAMES,
                    now.saturating_duration_since(at).as_secs_f32(),
                    ccr
                ),
                None => warn!(
                    "abis_agent: walsh={} decoded fewer than {} valid reverse frames since setup, requesting release for CCR {:?}",
                    walsh_code, RADIO_LINK_MIN_VALID_FRAMES, ccr
                ),
            }
            self.controller
                .power_control()
                .enter_release_hold(self.controller.traffic_channels_pool(), walsh_code);
            self.request_release(ccr, now, &mut responses, &mut events);
        }

        for ccr in resend {
            if let Some(session) = self.sessions.get_mut(&ccr) {
                session.release_request_resent = true;
            }
            self.request_release(ccr, now, &mut responses, &mut events);
        }

        for ccr in unanswered {
            let Some(session) = self.sessions.remove(&ccr) else {
                continue;
            };
            warn!(
                "abis_agent: BSC did not release lost walsh={} for CCR {:?}, releasing it locally",
                session.walsh_code, ccr
            );
            self.controller.deallocate_traffic(session.walsh_code);
            self.controller.request_rx_removal(session.walsh_code);
            if let Some(w32) = session.sch_walsh_code {
                self.controller.deallocate_sch(w32);
            }
            events.push(AbisAgentEvent::TrafficReleased {
                ccr,
                walsh_code: session.walsh_code,
            });
        }

        (responses, events)
    }

    /// Processes a timer expiry for the given CCR and timer kind.
    ///
    /// Returns any messages that should be retransmitted. The caller is
    /// responsible for scheduling timers (e.g. via `tokio::time`) and
    /// calling this method when they fire.
    pub fn handle_timer_expiry(
        &mut self,
        ccr: &CallConnectionReference,
        timer: AbisTimerKind,
    ) -> Vec<AbisMessage> {
        let Some(session) = self.sessions.get_mut(ccr) else {
            warn!(
                "abis_agent: timer {:?} fired for unknown CCR {:?}",
                timer, ccr
            );
            return Vec::new();
        };

        match session.setup.on_timer_expiry(timer) {
            Ok(TrafficSetupTimeoutAction::ResendConnect) => {
                info!(
                    "abis_agent: Tconnb expired for CCR {:?}, resending Connect",
                    ccr
                );
                // Rebuild and return the Connect message stored in the session's
                // last outbound. For now, log and return empty — the agent
                // would need to cache the last Connect to resend it.
                warn!("abis_agent: Connect retransmit not yet cached");
                Vec::new()
            }
            Ok(action) => {
                info!(
                    "abis_agent: timer {:?} fired for CCR {:?}, action={:?}",
                    timer, ccr, action
                );
                Vec::new()
            }
            Err(e) => {
                warn!(
                    "abis_agent: timer {:?} expiry rejected for CCR {:?}: {}",
                    timer, ccr, e
                );
                Vec::new()
            }
        }
    }

    /// Returns all active CCRs and the BTS-side timers that the caller should
    /// schedule for each. Call after `handle_message` to know which timers to
    /// arm or rearm.
    pub fn pending_timers(&self) -> Vec<(CallConnectionReference, AbisTimerKind)> {
        let mut timers = Vec::new();
        for (&ccr, session) in &self.sessions {
            match session.setup.state() {
                TrafficSetupState::AwaitingConnectAck => {
                    timers.push((ccr, AbisTimerKind::Tconnb));
                }
                _ => {}
            }
        }
        timers
    }

    fn decode_typed<T, F>(&self, message: &AbisMessage, decode_fn: F) -> Option<T>
    where
        F: FnOnce(&[u8]) -> cdma_abis::Result<T>,
    {
        match encode(message) {
            Ok(bytes) => match decode_fn(&bytes) {
                Ok(typed) => Some(typed),
                Err(e) => {
                    warn!("abis_agent: typed decode failed: {e}");
                    None
                }
            },
            Err(e) => {
                warn!("abis_agent: encode for typed decode failed: {e}");
                None
            }
        }
    }

    fn handle_bts_setup(
        &mut self,
        message: &AbisMessage,
        responses: &mut Vec<AbisMessage>,
        _events: &mut Vec<AbisAgentEvent>,
    ) {
        let Some(setup) = self.decode_typed(message, BtsSetupMessage::decode) else {
            return;
        };
        let ccr = setup.call_connection_reference;
        info!("abis_agent: BtsSetup for CCR {:?}", ccr);

        let esn = setup
            .mobile_identities
            .iter()
            .find_map(|id| match id {
                cdma_abis::control::MobileIdentity::Esn(e) => Some(*e),
                _ => None,
            })
            .unwrap_or(0);

        let mut lc_gen = LongCodeGenerator::new_traffic_channel(esn);
        let private_mask = match setup
            .privacy_info
            .as_ref()
            .map(|info| info.private_long_code_mask())
            .transpose()
        {
            Ok(mask) => mask.flatten(),
            Err(error) => {
                warn!("BTS: invalid Privacy Info: {error}");
                return;
            }
        };
        let private_active = setup
            .privacy_info
            .as_ref()
            .is_some_and(|info| info.private_long_code_active());
        let privacy = private_mask.map(|mask| {
            use cdma_common::phy::long_code_privacy::LongCodePrivacy;
            Arc::new(if private_active {
                LongCodePrivacy::new_private(lc_gen.mask(), mask)
            } else {
                LongCodePrivacy::new(lc_gen.mask(), mask)
            })
        });
        lc_gen = lc_gen.with_privacy(privacy.clone());

        let Some(walsh_code) = self.controller.reserve_walsh() else {
            warn!("abis_agent: no Walsh codes available for CCR {:?}", ccr);
            return;
        };

        let sch_walsh_code: Option<u8> = None;
        let join = setup.cdma_target_one_way_delay.map(|target| {
            let (for_rc, rev_rc) = join_radio_config(&setup);
            SessionJoin {
                for_rc,
                rev_rc,
                expected_delay_chips: join_expected_delay_chips(
                    setup.cdma_serving_one_way_delay.delay_100ns,
                    target.0,
                ),
            }
        });
        match join {
            Some(join) => info!(
                "abis_agent: reserved Walsh code {} for CCR {:?}, soft handoff addition RC{}/{} expected delay {} chips",
                walsh_code, ccr, join.for_rc, join.rev_rc, join.expected_delay_chips
            ),
            None => info!(
                "abis_agent: reserved Walsh code {} for CCR {:?} (channel pending ECAM/SCH burst)",
                walsh_code, ccr
            ),
        }

        let mut setup_proc = TrafficSetupProcedure::new(ccr);
        if let Err(e) = setup_proc.start_setup(&setup) {
            warn!("abis_agent: setup procedure start failed: {e}");
            free_traffic(&self.controller, &self.bearer, walsh_code);
            return;
        }

        let connect_information = vec![A3ConnectInformation {
            physical_channel_type: PhysicalChannelType::Fch,
            new_a3: true,
            cell_info_records: vec![CellInfoRecord {
                cell: self.config.cell_id,
                qof_mask: 0,
                new_cell: true,
                power_combine_indication: false,
                pilot_pn: self.config.pilot_pn,
                code_channel: walsh_code,
            }],
            traffic_circuit_id: traffic_circuit_id(&self.bearer, ChannelFamily::Fch, walsh_code),
            extended_handoff_direction_parameters: None,
            channel_element_id: vec![walsh_code],
            a3_originating_id: 1,
            a7_destination_id: 0,
        }];
        let connect = ConnectMessage {
            call_connection_reference: ccr,
            correlation_id: None,
            sdu_id: None,
            connect_information,
            physical_channel_info: setup.physical_channel_info.unwrap_or(PhysicalChannelInfo {
                frame_offset: 0,
                pilot_gating_rate: PilotGatingRate::Full,
                arfcn: 0,
                otd: false,
                physical_channels: vec![PhysicalChannelType::Fch],
            }),
        };

        match connect.encode() {
            Ok(bytes) => {
                if let Some(msg) = abis_message_from_typed(&bytes) {
                    if let Err(e) = setup_proc.on_connect(&connect) {
                        warn!("abis_agent: setup procedure on_connect failed: {e}");
                        free_traffic(&self.controller, &self.bearer, walsh_code);
                        return;
                    }

                    self.sessions.insert(
                        ccr,
                        Session {
                            walsh_code,
                            esn,
                            lc_gen: Some(lc_gen),
                            privacy,
                            committed: false,
                            setup: setup_proc,
                            release: TrafficReleaseProcedure::new(ccr),
                            traffic_lac: None,
                            sch_walsh_code,
                            sch_connect_pending: false,
                            requested_service_option: setup.service_option.map(|so| so.0),
                            set_up_at: Instant::now(),
                            release_requested_at: None,
                            release_request_resent: false,
                            join,
                        },
                    );
                    responses.push(msg);
                }
            }
            Err(e) => {
                warn!("abis_agent: Connect encode failed: {e}");
                free_traffic(&self.controller, &self.bearer, walsh_code);
            }
        }
    }

    fn handle_burst_request(&mut self, message: &AbisMessage, responses: &mut Vec<AbisMessage>) {
        let Some(request) = self.decode_typed(message, BurstRequestMessage::decode) else {
            return;
        };
        let Some(ccr) = request.call_connection_reference else {
            warn!("abis_agent: BurstRequest missing CCR");
            return;
        };
        let Some(request_info) = request.forward_burst_radio_info else {
            warn!(
                "abis_agent: BurstRequest for CCR {:?} missing ForwardBurstRadioInfo",
                ccr
            );
            return;
        };
        let Some(profile) =
            profile_from_sch_rate_index(request_info.forward_supplemental_channel_rate)
        else {
            warn!(
                "abis_agent: BurstRequest for CCR {:?} unsupported F-SCH rate index {}",
                ccr, request_info.forward_supplemental_channel_rate
            );
            return;
        };
        let Some(session) = self.sessions.get_mut(&ccr) else {
            warn!("abis_agent: BurstRequest for unknown CCR {:?}", ccr);
            return;
        };
        if request_info.forward_supplemental_channel_duration == 0 {
            let release_code = if let Some(code) = session.sch_walsh_code.take() {
                free_sch(&self.controller, &self.bearer, code);
                info!(
                    "abis_agent: released F-SCH W({})={} for CCR {:?}",
                    profile.walsh_len, code, ccr
                );
                code
            } else {
                let code = request_info.forward_code_channel_index as u8;
                warn!(
                    "abis_agent: F-SCH release for CCR {:?} with no active SCH; requested code={}",
                    ccr, code
                );
                code
            };
            let mut response_info: ForwardBurstRadioInfo = request_info;
            response_info.forward_code_channel_index = release_code as u16;
            response_info.pilot_pn_code = self.config.pilot_pn;
            response_info.forward_supplemental_channel_rate = profile.num_bits_idx;
            let response = BurstResponseMessage {
                call_connection_reference: Some(ccr),
                correlation_id: request.correlation_id,
                committed_cell_identifier_list: request
                    .cell_identifier_list
                    .clone()
                    .or_else(|| Some(vec![self.config.cell_id])),
                uncommitted_cell_identifier_list: None,
                forward_burst_radio_info: Some(response_info),
                reverse_burst_radio_info: None,
                abis_destination_id: request.abis_destination_id.clone(),
            };
            if let Ok(bytes) = response.encode()
                && let Some(msg) = abis_message_from_typed(&bytes)
            {
                responses.push(msg);
            }
            return;
        }
        // The start time is chosen on the air clock that runs the F-SCH, so the
        // value the BSC copies into the ESCAM matches the frame the channel starts on.
        let start_time_mod32 = crate::channels::f_sch_rc3::sch_start_time_after(
            self.controller.air_clock().now_chip_or_host(),
            request_info.start_time_unit,
        );
        let sch_code = if let Some(code) = session.sch_walsh_code {
            code
        } else {
            let lc_gen = LongCodeGenerator::new_traffic_channel(session.esn);
            let sch_gain_linear = profile.nominal_gain_linear();
            match self.controller.allocate_rc3_sch(
                lc_gen,
                sch_gain_linear,
                profile,
                request_info.start_time_unit,
                start_time_mod32,
            ) {
                Some((code, _ch)) => {
                    session.sch_walsh_code = Some(code);
                    info!(
                        "abis_agent: allocated F-SCH W({})={} rate={} gain={:.3}",
                        profile.walsh_len, code, profile.rate_bps, sch_gain_linear
                    );
                    if self.bearer.is_some()
                        && let Some(msg) = sch_connect(
                            ccr,
                            &self.config,
                            traffic_circuit_id(&self.bearer, ChannelFamily::Sch, code),
                            code,
                        )
                    {
                        session.sch_connect_pending = true;
                        responses.push(msg);
                    }
                    code
                }
                None => {
                    warn!(
                        "abis_agent: BurstRequest for CCR {:?} no W({}) code available",
                        ccr, profile.walsh_len
                    );
                    return;
                }
            }
        };

        let mut response_info: ForwardBurstRadioInfo = request_info;
        response_info.forward_code_channel_index = sch_code as u16;
        response_info.pilot_pn_code = self.config.pilot_pn;
        response_info.forward_supplemental_channel_rate = profile.num_bits_idx;
        response_info.forward_supplemental_channel_start_time = start_time_mod32;
        let response = BurstResponseMessage {
            call_connection_reference: Some(ccr),
            correlation_id: request.correlation_id,
            committed_cell_identifier_list: request
                .cell_identifier_list
                .clone()
                .or_else(|| Some(vec![self.config.cell_id])),
            uncommitted_cell_identifier_list: None,
            forward_burst_radio_info: Some(response_info),
            reverse_burst_radio_info: None,
            abis_destination_id: request.abis_destination_id.clone(),
        };
        if let Ok(bytes) = response.encode()
            && let Some(msg) = abis_message_from_typed(&bytes)
        {
            info!(
                "abis_agent: BurstResponse CCR {:?} F-SCH W({})={} rate={} start_time_mod32={}",
                ccr, profile.walsh_len, sch_code, profile.rate_bps, start_time_mod32
            );
            responses.push(msg);
        }
    }

    fn handle_burst_commit(&mut self, message: &AbisMessage) {
        let Some(commit) = self.decode_typed(message, BurstCommitMessage::decode) else {
            return;
        };
        if let Some(ccr) = commit.call_connection_reference {
            info!("abis_agent: BurstCommit for CCR {:?}", ccr);
        }
    }

    fn handle_connect_ack(
        &mut self,
        message: &AbisMessage,
        responses: &mut Vec<AbisMessage>,
        _events: &mut Vec<AbisAgentEvent>,
    ) {
        let Some(ack) = self.decode_typed(message, ConnectAckMessage::decode) else {
            return;
        };
        let ccr = ack.call_connection_reference;

        let Some(session) = self.sessions.get_mut(&ccr) else {
            warn!("abis_agent: ConnectAck for unknown CCR {:?}", ccr);
            return;
        };
        if session.sch_connect_pending {
            session.sch_connect_pending = false;
            debug!(
                "abis_agent: ConnectAck for the SCH connection of CCR {:?}",
                ccr
            );
            return;
        }

        if let Err(e) = session.setup.on_connect_ack(&ack) {
            warn!("abis_agent: setup procedure on_connect_ack failed: {e}");
            return;
        }

        let setup_ack = BtsSetupAckMessage {
            call_connection_reference: ccr,
            connect_information: Vec::new(),
            abis_originating_id: None,
            abis_destination_id: None,
            cause: None,
        };
        if let Ok(bytes) = setup_ack.encode() {
            if let Some(msg) = abis_message_from_typed(&bytes) {
                if let Err(e) = session.setup.on_setup_ack(&setup_ack) {
                    warn!("abis_agent: setup procedure on_setup_ack failed: {e}");
                }
                responses.push(msg);
            }
        }

        let status = TrafficChannelStatusMessage {
            call_connection_reference: ccr,
            cell_identifier_list: vec![CellIdWithMscId {
                mscid: self.config.mscid,
                cell: self.config.cell_id.cell,
                sector: self.config.cell_id.sector,
            }],
            channel_element_status: ChannelElementStatus { transmit_on: true },
            sdu_id: None,
            a3_destination_id: None,
            a7_destination_id: None,
        };
        if let Ok(bytes) = status.encode() {
            if let Some(msg) = abis_message_from_typed(&bytes) {
                responses.push(msg);
            }
        }

        if let Some(join) = session.join
            && !session.committed
        {
            commit_session(
                &self.controller,
                ccr,
                session,
                CommitParameters {
                    for_rc: join.for_rc,
                    rev_rc: join.rev_rc,
                    fpc_subchan_gain: cdma_common::traffic::FPC_SUBCHAN_GAIN,
                    rev_fch_gating_mode: false,
                    join: Some(cdma_common::traffic::TrafficJoin {
                        expected_delay_chips: join.expected_delay_chips,
                    }),
                },
                _events,
            );
        }

        if session.setup.state() == TrafficSetupState::Connected {
            // Traffic LAC is activated once the channel is committed (after
            // ECAM decode). If already committed (shouldn't happen at
            // ConnectAck time in the normal flow), activate it now.
            if session.committed && session.traffic_lac.is_none() {
                session.traffic_lac =
                    Some(TrafficChannelArqState::new(TrafficArqConfig::default()));
            }
            info!(
                "abis_agent: Abis connected for CCR {:?} walsh={} (channel committed={})",
                ccr, session.walsh_code, session.committed
            );
        }
    }

    fn handle_bts_release(
        &mut self,
        message: &AbisMessage,
        responses: &mut Vec<AbisMessage>,
        _events: &mut Vec<AbisAgentEvent>,
    ) {
        let Some(release) = self.decode_typed(message, BtsReleaseMessage::decode) else {
            return;
        };
        let ccr = release.call_connection_reference;

        let Some(session) = self.sessions.get_mut(&ccr) else {
            warn!("abis_agent: BtsRelease for unknown CCR {:?}", ccr);
            return;
        };

        if let Err(e) = session.release.start_release(&release) {
            warn!("abis_agent: release procedure start failed: {e}");
            return;
        }

        let ack = BtsReleaseAckMessage {
            call_connection_reference: ccr,
            correlation_id: release.correlation_id,
        };
        if let Ok(bytes) = ack.encode() {
            if let Some(msg) = abis_message_from_typed(&bytes) {
                responses.push(msg);
            }
        }
    }

    fn handle_remove(
        &mut self,
        message: &AbisMessage,
        responses: &mut Vec<AbisMessage>,
        events: &mut Vec<AbisAgentEvent>,
    ) {
        let Some(remove) = self.decode_typed(message, RemoveMessage::decode) else {
            return;
        };
        let ccr = remove.call_connection_reference;

        let Some(session) = self.sessions.get_mut(&ccr) else {
            warn!("abis_agent: Remove for unknown CCR {:?}", ccr);
            return;
        };

        if let Err(e) = session.release.on_remove(&remove) {
            warn!("abis_agent: release procedure on_remove failed: {e}");
            return;
        }

        let walsh_code = session.walsh_code;
        let sch_walsh_code = session.sch_walsh_code;
        free_traffic(&self.controller, &self.bearer, walsh_code);
        self.controller.request_rx_removal(walsh_code);
        if let Some(w32) = sch_walsh_code {
            free_sch(&self.controller, &self.bearer, w32);
        }

        let ack = RemoveAckMessage {
            call_connection_reference: ccr,
            correlation_id: remove.correlation_id,
            a3_destination_id: None,
        };
        if let Ok(bytes) = ack.encode() {
            if let Some(msg) = abis_message_from_typed(&bytes) {
                responses.push(msg);
            }
        }

        info!(
            "abis_agent: traffic released for CCR {:?} walsh={} sch_w32={:?}",
            ccr, walsh_code, sch_walsh_code
        );
        events.push(AbisAgentEvent::TrafficReleased { ccr, walsh_code });
        self.sessions.remove(&ccr);
    }

    /// Queues an SMS broadcast Data Burst (C.S0005-E §3.6.2.4.1.1.2) and returns
    /// the PCH Msg Transfer Ack cause when it is refused.
    fn queue_broadcast(
        &self,
        address: &cdma_abis::control::typed::BroadcastAddress,
        aim: &cdma_abis::control::typed::AirInterfaceMessagePayload,
        correlation_id: Option<u32>,
        paging_state: &Arc<Mutex<PagingSupplierState>>,
    ) -> Option<u8> {
        let mut bs = Bitstream::new_bytes(&aim.message);
        let burst_type = match ForwardDataBurstMessage::from_sdu(&mut bs) {
            Ok(burst) => burst.burst_type,
            Err(err) => {
                warn!("abis_agent: broadcast PCH transfer is not a Data Burst, dropping: {err}");
                return None;
            }
        };
        let command = super::broadcast::BroadcastCommand {
            burst_type,
            bc_addr: super::broadcast::sms_broadcast_address(address)
                .to_octets()
                .to_vec(),
            data_burst_sdu: aim.message.clone(),
            correlation_id,
        };
        let queue = paging_state.lock().broadcast.clone();
        match queue.push(command) {
            Ok(()) => {
                info!("abis_agent: broadcast queued corr={correlation_id:?} address={address:?}");
                None
            }
            Err(super::broadcast::BroadcastRejection::TooLong) => {
                warn!(
                    "abis_agent: broadcast exceeds three paging slots (corr={:?} bytes={}), acking SMS_MESSAGE_TOO_LONG",
                    correlation_id,
                    aim.message.len()
                );
                Some(
                    cdma_abis::control::typed::pch_message_transfer_ack_cause::SMS_MESSAGE_TOO_LONG,
                )
            }
            Err(rejection) => {
                warn!("abis_agent: broadcast not queued (corr={correlation_id:?}): {rejection:?}");
                Some(cdma_abis::control::typed::pch_message_transfer_ack_cause::EQUIPMENT_FAILURE)
            }
        }
    }

    fn handle_pch_msg_transfer(
        &mut self,
        message: &AbisMessage,
        responses: &mut Vec<AbisMessage>,
        events: &mut Vec<AbisAgentEvent>,
    ) {
        let Some(pch) = self.decode_typed(message, PchMessageTransferMessage::decode) else {
            return;
        };

        // Ack cause is set to SMS_MESSAGE_TOO_LONG if the encapsulated PCH
        // capsule won't fit, telling the BSC to escalate to a dedicated
        // channel.
        let mut ack_cause: Option<u8> = None;

        // Check if this PchMessageTransfer carries a channel assignment
        // (ECAM or CAM) that should commit a pending traffic channel.
        let is_assignment = pch
            .air_interface_message
            .as_ref()
            .map(|aim| self.try_commit_from_assignment(aim, events))
            .unwrap_or(false);

        let ack_req = pch
            .layer2_ack_request_results
            .as_ref()
            .map(|r| r.layer2_ack)
            .unwrap_or(false);
        let correlation_id = pch.correlation_id.map(|c| c.0);
        let ack_notify = pch.abis_ack_notify.is_some();

        debug!(
            "abis_agent: PCH transfer accepted assignment={} corr={:?} l2_ack_req={} ack_notify={} mobiles={} aim_type={:?} aim_bytes={}",
            is_assignment,
            correlation_id,
            ack_req,
            ack_notify,
            pch.mobile_identities.len(),
            pch.air_interface_message
                .as_ref()
                .map(|aim| aim.message_type),
            pch.air_interface_message
                .as_ref()
                .map(|aim| aim.message.len())
                .unwrap_or(0),
        );

        if let (Some(aim), Some(paging_state)) = (&pch.air_interface_message, &self.paging_state) {
            let gpm_wire_type = MessageId::GeneralPage
                .wire_type(WireChannel::ForwardCommon)
                .unwrap();
            if aim.message_type == gpm_wire_type {
                let mut bs = Bitstream::new_bytes(&aim.message);
                match GeneralPageMessage::from_sdu(&mut bs) {
                    Ok(gpm) => {
                        let mut guard = paging_state.lock();
                        for record in gpm.page_records {
                            if guard
                                .pending_page_records
                                .iter()
                                .any(|p| p.record == record)
                            {
                                info!("abis_agent: de-duplicated GPM page record");
                                continue;
                            }
                            let Some(page_address) = record.page_address() else {
                                warn!(
                                    "abis_agent: GPM page record has no mobile page address, dropping: {:?}",
                                    record
                                );
                                continue;
                            };
                            info!(
                                "abis_agent: GPM page record queued: {:?} addr={:?} corr={:?}",
                                record, page_address, correlation_id,
                            );
                            guard.push_page_record(PendingPageRecord::new_with_correlation(
                                record,
                                page_address,
                                correlation_id,
                            ));
                        }
                    }
                    Err(e) => {
                        warn!("abis_agent: failed to decode GPM from Abis: {}", e);
                    }
                }
            } else if let Some(cdma_abis::control::typed::MobileIdentity::BroadcastAddress(
                address,
            )) = pch.mobile_identities.first()
            {
                ack_cause = self.queue_broadcast(address, aim, correlation_id, paging_state);
            } else {
                let identity = pch.mobile_identities.first();
                if let Some(identity) = identity {
                    let result = paging_state.lock().queue_directed_pch(
                        identity,
                        aim,
                        ack_req,
                        correlation_id,
                        ack_notify,
                    );
                    if let Err(super::paging_supplier::DirectedPchQueueError::Oversize(reason)) =
                        result
                    {
                        warn!(
                            "abis_agent: directed PCH oversized for F-PCH (corr={:?}): {} — acking SMS_MESSAGE_TOO_LONG",
                            correlation_id, reason
                        );
                        ack_cause = Some(
                            cdma_abis::control::typed::pch_message_transfer_ack_cause::SMS_MESSAGE_TOO_LONG,
                        );
                    }
                } else {
                    warn!("abis_agent: directed PCH with no mobile identity, dropping");
                }
            }
        } else if pch.air_interface_message.is_some() && self.paging_state.is_none() {
            warn!("abis_agent: PchMessageTransfer received but no paging state attached");
        }

        let ack = PchMessageTransferAckMessage {
            correlation_id: pch.correlation_id,
            cause: ack_cause,
            bts_l2_termination: None,
        };
        if let Ok(bytes) = ack.encode() {
            if let Some(msg) = abis_message_from_typed(&bytes) {
                responses.push(msg);
            }
        }
    }

    /// Attempt to decode a channel assignment from an air-interface message
    /// payload and commit the pending traffic channel. Returns `true` if the
    /// message was a channel assignment (ECAM/CAM).
    fn try_commit_from_assignment(
        &mut self,
        aim: &cdma_abis::control::typed::AirInterfaceMessagePayload,
        events: &mut Vec<AbisAgentEvent>,
    ) -> bool {
        let cam_wire = MessageId::ChannelAssignment
            .wire_type(WireChannel::ForwardCommon)
            .unwrap();
        let ecam_wire = MessageId::ExtChannelAssignment
            .wire_type(WireChannel::ForwardCommon)
            .unwrap();

        let (walsh_code, for_rc, rev_rc, fpc_subchan_gain, rev_fch_gating_mode, kind) =
            if aim.message_type == cam_wire {
                let mut bs = Bitstream::new_bytes(&aim.message);
                let cam = match ChannelAssignmentMessage::from_sdu(&mut bs) {
                    Ok(cam) => cam,
                    Err(e) => {
                        warn!("abis_agent: CAM decode failed: {e}");
                        return true;
                    }
                };
                let requested_service_option = self
                    .sessions
                    .values()
                    .find(|s| s.walsh_code == cam.code_chan && !s.committed)
                    .and_then(|s| s.requested_service_option);
                let (for_rc, rev_rc) = match cam_radio_config(&cam, requested_service_option) {
                    Ok(pair) => pair,
                    Err(e) => {
                        warn!("abis_agent: {e}");
                        return true;
                    }
                };
                (cam.code_chan, for_rc, rev_rc, 0, false, "CAM")
            } else if aim.message_type == ecam_wire {
                let mut bs = Bitstream::new_bytes(&aim.message);
                let ecam = match ExtendedChannelAssignmentMessage::from_sdu(&mut bs) {
                    Ok(e) => e,
                    Err(e) => {
                        warn!("abis_agent: ECAM decode failed: {e}");
                        return true;
                    }
                };
                let Some(walsh_code) = ecam.pilots.first().map(|p| p.code_chan_fch as u8) else {
                    warn!("abis_agent: ECAM has no pilot records");
                    return true;
                };
                (
                    walsh_code,
                    ecam.for_rc,
                    ecam.rev_rc,
                    ecam.fpc_subchan_gain,
                    ecam.rev_fch_gating_mode,
                    "ECAM",
                )
            } else {
                return false;
            };

        info!(
            "abis_agent: {} decoded walsh={} for_rc={} rev_rc={} fpc_subchan_gain={}",
            kind, walsh_code, for_rc, rev_rc, fpc_subchan_gain
        );

        let Some((ccr, session)) = self
            .sessions
            .iter_mut()
            .find(|(_, s)| s.walsh_code == walsh_code && !s.committed)
        else {
            warn!(
                "abis_agent: {} for walsh {} but no uncommitted session",
                kind, walsh_code
            );
            return true;
        };
        commit_session(
            &self.controller,
            *ccr,
            session,
            CommitParameters {
                for_rc,
                rev_rc,
                fpc_subchan_gain,
                rev_fch_gating_mode,
                join: None,
            },
            events,
        );
        true
    }

    /// Forwards a reverse-traffic ACK_SEQ to the matching session's traffic LAC.
    ///
    /// Returns any events produced (e.g. `Delivered` / `Failed` notifications).
    pub fn handle_reverse_ack_seq(&mut self, walsh_code: u8, ack_seq: u8) -> Vec<AbisAgentEvent> {
        let mut events = Vec::new();
        let Some((_ccr, session)) = self
            .sessions
            .iter_mut()
            .find(|(_, s)| s.walsh_code == walsh_code)
        else {
            return events;
        };
        let Some(ref mut traffic_lac) = session.traffic_lac else {
            return events;
        };
        let lac_events = traffic_lac.on_reverse_ack_seq(ack_seq);
        for lac_event in lac_events {
            match lac_event {
                TrafficLacEvent::FramesReady { frames } => {
                    events.push(AbisAgentEvent::ForwardTrafficFrames { walsh_code, frames });
                }
                TrafficLacEvent::Delivered { correlation_id } => {
                    info!(
                        "abis_agent: L3 SDU delivered (ack) corr={} walsh={}",
                        correlation_id, walsh_code
                    );
                }
                TrafficLacEvent::Failed { correlation_id } => {
                    warn!(
                        "abis_agent: L3 SDU delivery failed (ack) corr={} walsh={}",
                        correlation_id, walsh_code
                    );
                }
            }
        }
        events
    }

    /// Returns the current reverse ACK_SEQ for the session on `walsh_code`.
    pub fn current_reverse_ack_seq(&self, walsh_code: u8) -> u8 {
        self.sessions
            .values()
            .find(|s| s.walsh_code == walsh_code)
            .and_then(|s| s.traffic_lac.as_ref())
            .map(|lac| lac.current_reverse_ack_seq())
            .unwrap_or(0)
    }

    /// Submits an L3 SDU received via bearer signaling frame to the traffic LAC.
    ///
    /// This is the BTS-side entry point for forward traffic signaling: the BSC
    /// sends a blank-and-burst ForwardFchDcchFrame on the traffic connection,
    /// and the BTS routes it here for ARQ/SAR assembly.
    pub fn submit_bearer_l3_sdu(
        &mut self,
        walsh_code: u8,
        wire_msg_type: u8,
        sdu_body: cdma_common::bits::Bitstream,
        ack_seq: u8,
    ) -> Vec<AbisAgentEvent> {
        let mut events = Vec::new();
        let Some((_ccr, session)) = self
            .sessions
            .iter_mut()
            .find(|(_, s)| s.walsh_code == walsh_code)
        else {
            warn!("abis_agent: bearer L3 SDU for unknown walsh={}", walsh_code);
            return events;
        };
        let Some(ref mut traffic_lac) = session.traffic_lac else {
            warn!(
                "abis_agent: bearer L3 SDU for walsh={} but traffic LAC not active",
                walsh_code
            );
            return events;
        };

        let correlation_id = 0;
        let ack_req = true;

        info!(
            "abis_agent: bearer L3 SDU walsh={} msg_type=0x{:02x} sdu_bits={}",
            walsh_code,
            wire_msg_type,
            sdu_body.len()
        );

        let lac_events =
            traffic_lac.submit_l3_sdu(wire_msg_type, sdu_body, ack_seq, ack_req, correlation_id);
        for lac_event in lac_events {
            match lac_event {
                TrafficLacEvent::FramesReady { frames } => {
                    events.push(AbisAgentEvent::ForwardTrafficFrames { walsh_code, frames });
                }
                TrafficLacEvent::Delivered { correlation_id } => {
                    info!(
                        "abis_agent: bearer L3 SDU delivered corr={} walsh={}",
                        correlation_id, walsh_code
                    );
                }
                TrafficLacEvent::Failed { correlation_id } => {
                    warn!(
                        "abis_agent: bearer L3 SDU failed corr={} walsh={}",
                        correlation_id, walsh_code
                    );
                }
            }
        }
        events
    }

    /// Drains buffered paging retry failure events produced by slot-aligned
    /// retransmission in the paging supplier closure.
    pub fn tick_paging_retries(&self) -> Vec<AbisAgentEvent> {
        let Some(ref paging_state) = self.paging_state else {
            return Vec::new();
        };
        let (retry_events, broadcast) = {
            let mut guard = paging_state.lock();
            (guard.drain_retry_events(), guard.broadcast.clone())
        };
        for report in broadcast.drain_reports() {
            info!(
                "abis_agent: broadcast finished corr={:?} burst_type={} bc_addr={:02X?} outcome={:?}",
                report.correlation_id, report.burst_type, report.bc_addr, report.outcome
            );
        }
        let mut events = Vec::new();
        for retry_event in retry_events {
            match retry_event {
                PagingRetryEvent::Failed { correlation_id } => {
                    // A.S0003-A cause 0x07: send PchMessageTransferAck with
                    // cause to notify BSC of delivery failure.
                    let ack = PchMessageTransferAckMessage {
                        correlation_id: Some(cdma_abis::control::CorrelationId(correlation_id)),
                        cause: Some(0x07),
                        bts_l2_termination: None,
                    };
                    match ack.encode() {
                        Ok(bytes) => match abis_message_from_typed(&bytes) {
                            Some(msg) => {
                                events.push(AbisAgentEvent::PagingRetryFailed {
                                    responses: vec![msg],
                                });
                            }
                            None => {}
                        },
                        Err(e) => {
                            warn!("abis_agent: PchMessageTransferAck encode failed: {e}");
                        }
                    }
                }
                PagingRetryEvent::Acknowledged { .. } => {}
            }
        }
        events
    }

    /// Ticks all active traffic LAC sessions for retry timeouts.
    ///
    /// Returns any events produced (retransmission frames, delivery status).
    pub fn tick_all_sessions(&mut self) -> Vec<AbisAgentEvent> {
        let mut events = Vec::new();
        let now = std::time::Instant::now();
        for (_ccr, session) in &mut self.sessions {
            let Some(ref mut traffic_lac) = session.traffic_lac else {
                continue;
            };
            let walsh_code = session.walsh_code;
            let lac_events = traffic_lac.tick_retries(now);
            for lac_event in lac_events {
                match lac_event {
                    TrafficLacEvent::FramesReady { frames } => {
                        events.push(AbisAgentEvent::ForwardTrafficFrames { walsh_code, frames });
                    }
                    TrafficLacEvent::Delivered { correlation_id } => {
                        info!(
                            "abis_agent: L3 SDU delivered (tick) corr={} walsh={}",
                            correlation_id, walsh_code
                        );
                    }
                    TrafficLacEvent::Failed { correlation_id } => {
                        warn!(
                            "abis_agent: L3 SDU delivery failed (tick) corr={} walsh={}",
                            correlation_id, walsh_code
                        );
                    }
                }
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lac::paging_messages::{
        CHANNEL_DEFAULT_CONFIG_RC2_RC2, ChannelAssignmentMessage, ExtendedChannelAssignmentMessage,
        GeneralPageRecord,
    };
    use crate::receiver::access_layer3::{AccessMessageHeader, PageResponseMessage};
    use cdma_abis::control::typed::{
        A3ConnectAckInformation, AirInterfaceMessagePayload, CdmaServingOneWayDelay,
        Layer2AckRequestResults, MobileIdentity, ServiceOption,
    };
    use cdma_common::consts::{SERVICE_OPTION_PACKET_DATA_RC3, SERVICE_OPTION_SMS};

    fn test_config() -> AbisAgentConfig {
        AbisAgentConfig {
            pilot_pn: 0,
            cell_id: CellId {
                cell: 0x100,
                sector: 0x01,
            },
            mscid: 0x001234,
            radio_link_loss_release: true,
        }
    }

    #[test]
    fn cam_radio_config_distinguishes_legacy_rc1_and_requested_service_rc2() {
        let rc1 = ChannelAssignmentMessage::new_traffic_assignment(32, 0);
        assert_eq!(cam_radio_config(&rc1, None), Ok((1, 1)));

        let rc2 = ChannelAssignmentMessage::new_extended_traffic_assignment(
            33,
            0,
            CHANNEL_DEFAULT_CONFIG_RC2_RC2,
            crate::lac::paging_messages::ChannelAssignmentGrantedMode::RequestedService,
            false,
        );
        assert_eq!(cam_radio_config(&rc2, None), Ok((2, 2)));
    }

    fn minimal_access_event(imsi: &str, msg_seq: u8) -> AccessChannelEvent {
        let (imsi_m_s1, imsi_m_s2) = cdma_common::paging::imsi_s_from_imsi(imsi).unwrap();
        AccessChannelEvent {
            pilot_report: None,
            access_signal: Default::default(),
            event_id: "test-access".to_string(),
            chip_start: 0,
            absolute_chip_start: None,
            receive_time: None,
            preamble_frames: 0,
            pd: 1,
            message_id: MessageId::Order,
            msg_type_name: "Order Message".to_string(),
            address: None,
            resolved_address: None,
            subscriber_id: None,
            l3_summary: None,
            decoded_l3: None,
            pdu_summary: String::new(),
            cell: None,
            msg_seq: Some(msg_seq),
            ack_seq: Some(0),
            ack_req: true,
            valid_ack: false,
            msid_type: Some(0b011),
            esn: Some(0x808B_0B33),
            imsi: Some(imsi.to_string()),
            meid: None,
            imsi_m_s1: Some(imsi_m_s1),
            imsi_m_s2: Some(imsi_m_s2),
            imsi_class: Some(0),
            imsi_addr_num: None,
            imsi_mcc: None,
            imsi_11_12: Some(cdma_common::paging::imsi_11_12_from_digits(&imsi[3..5]).unwrap()),
            mob_p_rev: None,
            slot_cycle_index: None,
            scm: None,
            wall_clock_us: 0,
            rx_wall_time: None,
            rx_hw_time_ns: None,
            snr_db: None,
            signal_power_db: None,
            reverse_pilot_ec_io_db: None,
            raw_power_db: None,
            demod_quality_pct: None,
            pcg_signal_snr_db: None,
            active_pcg_mask: None,
            traffic_phy_valid: None,
            traffic_fqi_valid: None,
            traffic_tail_valid: None,
            traffic_fqi_bits: None,
            traffic_ml_tail_match: None,
            burst_type: None,
            data_burst_fields: None,
            data_burst_num_msgs: None,
            data_burst_msg_number: None,
            order_code: None,
            service_option: None,
            for_rc_pref: None,
            rev_rc_pref: None,
            rev_fch_gating_req: None,
            traffic_walsh_code: None,
            is_preamble_only: false,
            is_traffic_pcg_measurement: false,
            is_traffic_phy_status: false,
            traffic_measurement_age_chips: None,
            for_supported_rcs: Vec::new(),
            rev_supported_rcs: Vec::new(),
            decoded_rdsch: None,
            traffic_primary_bits: None,
            traffic_primary_rate_bps: None,
            traffic_primary_bearer_routed: false,
            traffic_voice_bits: None,
            traffic_voice_rate_bps: None,
            raw_pdu_bits: None,
            authentication: None,
        }
    }

    fn minimal_page_response_event(imsi: &str) -> AccessChannelEvent {
        let mut event = minimal_access_event(imsi, 0);
        event.message_id = MessageId::PageResponse;
        event.msg_type_name = "Page Response Message".to_string();
        event.decoded_l3 = Some(AccessMessage::PageResponse(PageResponseMessage {
            header: AccessMessageHeader {
                pd: 1,
                message_id: MessageId::PageResponse,
            },
            mob_term: true,
            slot_cycle_index: 0,
            mob_p_rev: 6,
            scm: 0,
            request_mode: 0,
            service_option: 6,
            pm: false,
            nar_an_cap: false,
            encryption_supported: None,
            num_alt_so: 0,
            alt_service_options: Vec::new(),
            uzid_incl: None,
            uzid: None,
            ch_ind: None,
            otd_supported: None,
            qpch_supported: None,
            enhanced_rc: None,
            for_rc_pref: None,
            rev_rc_pref: None,
            fch_supported: None,
            fch_capability: None,
            dcch_supported: None,
            dcch_capability: None,
            rev_fch_gating_req: None,
            sts_supported: None,
            cch_3x_supported: None,
            wll_incl: None,
            wll_device_type: None,
            hook_status: None,
            enc_info_incl: None,
            sig_encrypt_sup: None,
            d_sig_encrypt_req: None,
            c_sig_encrypt_req: None,
            new_sseq_h: None,
            new_sseq_h_sig: None,
            ui_encrypt_req: None,
            ui_encrypt_sup: None,
            sync_id_incl: None,
            sync_id_len: None,
            sync_id: None,
            so_bitmap_ind: None,
            so_group_num: None,
            so_bitmap: None,
            alt_band_class_sup: None,
            msg_int_info_incl: None,
            sig_integrity_sup_incl: None,
            sig_integrity_sup: None,
            sig_integrity_req: None,
            new_key_id: None,
            new_sseq_h_incl: None,
            for_pdch_supported: None,
            for_pdch_capability: None,
            ext_ch_ind: None,
            sign_slot_cycle_index: None,
            bcmc_incl: None,
            bcmc_pref_incl: None,
            bcmc: None,
            rev_pdch_supported: None,
            rev_pdch_capability: None,
            band_sub_rep_incl: None,
            num_band_subclass: None,
            band_subclass_sup: None,
            remaining_bits: 0,
        }));
        event
    }

    fn make_bts_setup(ccr: CallConnectionReference, esn: u32) -> AbisMessage {
        make_bts_setup_with_so(ccr, esn, None)
    }

    fn make_bts_setup_with_so(
        ccr: CallConnectionReference,
        esn: u32,
        service_option: Option<ServiceOption>,
    ) -> AbisMessage {
        let setup = BtsSetupMessage {
            call_connection_reference: ccr,
            band_class: None,
            privacy_info: None,
            sdu_id: None,
            mobile_identities: vec![MobileIdentity::Esn(esn)],
            physical_channel_info: Some(PhysicalChannelInfo {
                frame_offset: 0,
                pilot_gating_rate: PilotGatingRate::Full,
                arfcn: 283,
                otd: false,
                physical_channels: vec![PhysicalChannelType::Fch],
            }),
            service_option,
            paca_timestamp: None,
            quality_of_service_parameters: None,
            connect_information: Vec::new(),
            abis_originating_id: None,
            cdma_serving_one_way_delay: CdmaServingOneWayDelay {
                cell: CellId {
                    cell: 0x100,
                    sector: 0x01,
                },
                delay_100ns: 0,
            },
            cdma_target_one_way_delay: None,
            walsh_code_assignment_request: true,
        };
        let bytes = setup.encode().unwrap();
        decode(&bytes).unwrap()
    }

    /// A BTS Setup for a soft handoff addition: it includes a target one-way
    /// delay, and the physical channel type and service option give the RC.
    fn make_join_setup(
        ccr: CallConnectionReference,
        esn: u32,
        physical_channel: PhysicalChannelType,
        service_option: u16,
        serving_100ns: u16,
        target_100ns: u16,
    ) -> AbisMessage {
        let setup = BtsSetupMessage {
            call_connection_reference: ccr,
            band_class: None,
            privacy_info: None,
            sdu_id: None,
            mobile_identities: vec![MobileIdentity::Esn(esn)],
            physical_channel_info: Some(PhysicalChannelInfo {
                frame_offset: 0,
                pilot_gating_rate: PilotGatingRate::Full,
                arfcn: 283,
                otd: false,
                physical_channels: vec![physical_channel],
            }),
            service_option: Some(ServiceOption(service_option)),
            paca_timestamp: None,
            quality_of_service_parameters: None,
            connect_information: Vec::new(),
            abis_originating_id: None,
            cdma_serving_one_way_delay: CdmaServingOneWayDelay {
                cell: CellId {
                    cell: 0x100,
                    sector: 0x01,
                },
                delay_100ns: serving_100ns,
            },
            cdma_target_one_way_delay: Some(cdma_abis::control::typed::CdmaTargetOneWayDelay(
                target_100ns,
            )),
            walsh_code_assignment_request: true,
        };
        decode(&setup.encode().unwrap()).unwrap()
    }

    fn join_agent() -> (AbisAgent, Arc<TrafficResourceService>) {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        (
            AbisAgent::new(test_config(), controller.clone()),
            controller,
        )
    }

    #[test]
    fn a_soft_handoff_addition_to_a_private_call_starts_on_the_private_long_code() {
        use cdma_common::consts::SERVICE_OPTION_EVRC_A;
        const PRIVATE_MASK: u64 = 0x2AA_AAAA_AAAA;
        for active in [false, true] {
            let (mut agent, controller) = join_agent();
            let ccr = test_ccr();
            let mut setup = BtsSetupMessage::decode(
                &encode(&make_join_setup(
                    ccr,
                    0xBEEF,
                    PhysicalChannelType::Fch,
                    SERVICE_OPTION_EVRC_A,
                    0,
                    0,
                ))
                .unwrap(),
            )
            .unwrap();
            setup.privacy_info = Some(
                cdma_abis::control::typed::PrivacyInfo::private_long_code_with_status(
                    PRIVATE_MASK,
                    active,
                )
                .unwrap(),
            );
            agent.handle_message(&decode(&setup.encode().unwrap()).unwrap());
            let walsh_code = agent.walsh_code_for(&ccr).expect("reserved Walsh code");
            agent.handle_message(&make_connect_ack(ccr, walsh_code));
            let privacy = controller
                .long_code_privacy(walsh_code)
                .expect("privacy installed");
            assert_eq!(privacy.is_private_at(1), active);
            assert_eq!(privacy.mask_at(1) == PRIVATE_MASK, active);
            let requests = controller.traffic_rx_pool().lock().clone();
            let request_privacy = requests[0]
                .long_code_privacy
                .as_ref()
                .expect("receiver uses the same privacy");
            assert_eq!(request_privacy.is_private_at(1), active);
        }
    }

    #[test]
    fn a_soft_handoff_addition_commits_at_connect_ack_without_an_assignment() {
        use cdma_common::consts::SERVICE_OPTION_EVRC_A;
        let (mut agent, controller) = join_agent();
        let ccr = test_ccr();
        // 8138 ns is ten chips each way.
        agent.handle_message(&make_join_setup(
            ccr,
            0xBEEF,
            PhysicalChannelType::Fch,
            SERVICE_OPTION_EVRC_A,
            81,
            81,
        ));
        let walsh_code = agent.walsh_code_for(&ccr).expect("reserved Walsh code");
        assert!(controller.traffic_rx_pool().lock().is_empty());

        let (_, events) = agent.handle_message(&make_connect_ack(ccr, walsh_code));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AbisAgentEvent::TrafficConnected { .. }))
        );
        let requests = controller.traffic_rx_pool().lock().clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].assigned_rev_rc, 3);
        assert_eq!(requests[0].esn, 0xBEEF);
        let join = requests[0].join.expect("join request");
        assert_eq!(join.expected_delay_chips, 19);
    }

    #[test]
    fn a_soft_handoff_addition_takes_its_rc_from_the_channel_type_and_service_option() {
        use cdma_common::consts::{SERVICE_OPTION_EVRC_A, SERVICE_OPTION_QCELP13};
        for (channel, service_option, rev_rc) in [
            (PhysicalChannelType::Is95, SERVICE_OPTION_EVRC_A, 1),
            (PhysicalChannelType::Is95, SERVICE_OPTION_QCELP13, 2),
            (PhysicalChannelType::Fch, SERVICE_OPTION_EVRC_A, 3),
        ] {
            let (mut agent, controller) = join_agent();
            let ccr = test_ccr();
            agent.handle_message(&make_join_setup(ccr, 0xBEEF, channel, service_option, 0, 0));
            let walsh_code = agent.walsh_code_for(&ccr).unwrap();
            agent.handle_message(&make_connect_ack(ccr, walsh_code));
            let requests = controller.traffic_rx_pool().lock().clone();
            assert_eq!(requests[0].assigned_rev_rc, rev_rc);
        }
    }

    #[test]
    fn a_first_assignment_still_waits_for_the_assignment_message() {
        let (mut agent, controller) = join_agent();
        let ccr = test_ccr();
        agent.handle_message(&make_bts_setup(ccr, 0xBEEF));
        let walsh_code = agent.walsh_code_for(&ccr).unwrap();
        let (_, events) = agent.handle_message(&make_connect_ack(ccr, walsh_code));
        assert!(events.is_empty());
        assert!(controller.traffic_rx_pool().lock().is_empty());
    }

    #[test]
    fn a_soft_handoff_addition_that_never_decodes_is_released_sooner() {
        let (mut agent, _controller) = join_agent();
        let ccr = test_ccr();
        agent.handle_message(&make_join_setup(
            ccr,
            0xBEEF,
            PhysicalChannelType::Fch,
            cdma_common::consts::SERVICE_OPTION_EVRC_A,
            0,
            0,
        ));
        let walsh_code = agent.walsh_code_for(&ccr).unwrap();
        agent.handle_message(&make_connect_ack(ccr, walsh_code));
        let start = Instant::now();
        let (early, _) = agent.check_radio_links(start + JOIN_NEVER_UP / 2);
        assert!(early.is_empty());
        let (responses, _) = agent.check_radio_links(start + JOIN_NEVER_UP * 2);
        assert_eq!(responses.len(), 1, "expected one BTS Release Request");
        assert!(JOIN_NEVER_UP < RADIO_LINK_NEVER_UP);
    }

    fn make_connect_ack(ccr: CallConnectionReference, walsh_code: u8) -> AbisMessage {
        let ack = ConnectAckMessage {
            call_connection_reference: ccr,
            correlation_id: None,
            connect_ack_information: vec![A3ConnectAckInformation {
                soft_handoff_leg: 0,
                pmc_cause: None,
                transmit_tch_status: false,
                traffic_circuit_id: TrafficCircuitId {
                    traffic_circuit_identifier: walsh_code as u16,
                    traffic_connection_identifier: 0,
                },
                channel_element_id: vec![walsh_code],
                a3_originating_id: 1,
                a3_destination_id: 1,
            }],
        };
        let bytes = ack.encode().unwrap();
        decode(&bytes).unwrap()
    }

    fn make_bts_release(ccr: CallConnectionReference) -> AbisMessage {
        let release = BtsReleaseMessage {
            call_connection_reference: ccr,
            cell_identifier_list: None,
            correlation_id: None,
        };
        let bytes = release.encode().unwrap();
        decode(&bytes).unwrap()
    }

    fn make_remove(ccr: CallConnectionReference) -> AbisMessage {
        let remove = RemoveMessage {
            call_connection_reference: ccr,
            correlation_id: None,
            sdu_id: None,
            remove_information: vec![cdma_abis::control::typed::A3RemoveInformation {
                traffic_circuit_id: TrafficCircuitId {
                    traffic_circuit_identifier: 10,
                    traffic_connection_identifier: 0,
                },
                cells_to_be_removed: vec![CellIdWithMscId {
                    mscid: 0x001234,
                    cell: 0x100,
                    sector: 0x01,
                }],
                a3_destination_id: 1,
                a7_destination_id: 0,
            }],
        };
        let bytes = remove.encode().unwrap();
        decode(&bytes).unwrap()
    }

    fn make_ecam_pch(walsh_code: u8, for_rc: u8, rev_rc: u8) -> AbisMessage {
        make_ecam_pch_with_ack(walsh_code, for_rc, rev_rc, false)
    }

    fn make_cam_pch(walsh_code: u8) -> AbisMessage {
        let cam = ChannelAssignmentMessage::new_traffic_assignment(walsh_code, 0);
        let sdu = cam.to_sdu();
        let sdu_bytes: Vec<u8> = sdu
            .bits()
            .chunks(8)
            .map(|chunk| {
                chunk.iter().fold(0u8, |acc, bit| (acc << 1) | (bit & 1)) << (8 - chunk.len())
            })
            .collect();
        let cam_wire = MessageId::ChannelAssignment
            .wire_type(WireChannel::ForwardCommon)
            .unwrap();
        let pch = PchMessageTransferMessage {
            correlation_id: Some(cdma_abis::control::CorrelationId(78)),
            mobile_identities: vec![MobileIdentity::Esn(0x1234_5678)],
            cell_identifier_list: None,
            air_interface_message: Some(
                AirInterfaceMessagePayload::new(cam_wire, sdu_bytes).unwrap(),
            ),
            layer2_ack_request_results: None,
            abis_ack_notify: None,
        };
        let bytes = pch.encode().unwrap();
        decode(&bytes).unwrap()
    }

    fn make_ecam_pch_with_ack(
        walsh_code: u8,
        for_rc: u8,
        rev_rc: u8,
        ack_req: bool,
    ) -> AbisMessage {
        let ecam = ExtendedChannelAssignmentMessage::new_f_fch_r_fch_assignment(
            0, walsh_code, 0, for_rc, rev_rc, false,
        );
        let sdu = ecam.to_sdu();
        let sdu_bytes: Vec<u8> = sdu
            .bits()
            .chunks(8)
            .map(|chunk| {
                chunk.iter().fold(0u8, |acc, bit| (acc << 1) | (bit & 1)) << (8 - chunk.len())
            })
            .collect();
        let ecam_wire = MessageId::ExtChannelAssignment
            .wire_type(WireChannel::ForwardCommon)
            .unwrap();
        let pch = PchMessageTransferMessage {
            correlation_id: Some(cdma_abis::control::CorrelationId(77)),
            mobile_identities: vec![MobileIdentity::Esn(0x1234_5678)],
            cell_identifier_list: None,
            air_interface_message: Some(
                AirInterfaceMessagePayload::new(ecam_wire, sdu_bytes).unwrap(),
            ),
            layer2_ack_request_results: ack_req.then_some(Layer2AckRequestResults::request()),
            abis_ack_notify: ack_req.then_some(cdma_abis::control::typed::AbisAckNotify),
        };
        let bytes = pch.encode().unwrap();
        decode(&bytes).unwrap()
    }

    fn test_ccr() -> CallConnectionReference {
        CallConnectionReference {
            market_id: 100,
            generating_entity_id: 200,
            call_connection_reference: 1,
        }
    }

    #[test]
    fn setup_allocates_and_responds_with_connect() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let mut agent = AbisAgent::new(test_config(), controller.clone());

        let ccr = test_ccr();
        let setup_msg = make_bts_setup(ccr, 0xDEAD);

        let (responses, events) = agent.handle_message(&setup_msg);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].message_type, MessageType::Connect);
        assert_eq!(agent.active_session_count(), 1);
        assert!(agent.walsh_code_for(&ccr).is_some());
        assert!(events.is_empty());
    }

    #[test]
    fn connect_ack_produces_setup_ack_and_status() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let mut agent = AbisAgent::new(test_config(), controller);

        let ccr = test_ccr();
        let setup_msg = make_bts_setup(ccr, 0xBEEF);
        let (responses, _) = agent.handle_message(&setup_msg);
        assert_eq!(responses[0].message_type, MessageType::Connect);

        let walsh_code = agent.walsh_code_for(&ccr).unwrap();
        let ack_msg = make_connect_ack(ccr, walsh_code);
        let (responses, events) = agent.handle_message(&ack_msg);

        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0].message_type, MessageType::BtsSetupAck);
        assert_eq!(responses[1].message_type, MessageType::TrafficChannelStatus);

        // TrafficConnected is now emitted when the ECAM arrives via
        // PchMessageTransfer, not at ConnectAck time.
        assert!(events.is_empty());
    }

    #[test]
    fn release_and_remove_deallocates() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let mut agent = AbisAgent::new(test_config(), controller.clone());

        let ccr = test_ccr();
        agent.handle_message(&make_bts_setup(ccr, 0x1234));
        let walsh_code = agent.walsh_code_for(&ccr).unwrap();
        let ack_msg = make_connect_ack(ccr, walsh_code);
        agent.handle_message(&ack_msg);

        let (responses, _) = agent.handle_message(&make_bts_release(ccr));
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].message_type, MessageType::BtsReleaseAck);

        let (responses, events) = agent.handle_message(&make_remove(ccr));
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].message_type, MessageType::RemoveAck);
        assert_eq!(agent.active_session_count(), 0);

        assert!(controller.traffic_channels_pool().is_empty());

        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            AbisAgentEvent::TrafficReleased { ccr: c, walsh_code: w }
            if *c == ccr && *w == walsh_code
        ));
    }

    #[test]
    fn pch_msg_transfer_acks() {
        let controller = Arc::new(TrafficResourceService::new());
        let mut agent = AbisAgent::new(test_config(), controller);

        let pch = PchMessageTransferMessage {
            correlation_id: Some(cdma_abis::control::CorrelationId(42)),
            mobile_identities: vec![MobileIdentity::Esn(0xAAAA)],
            cell_identifier_list: None,
            air_interface_message: None,
            layer2_ack_request_results: None,
            abis_ack_notify: None,
        };
        let bytes = pch.encode().unwrap();
        let msg = decode(&bytes).unwrap();

        let (responses, events) = agent.handle_message(&msg);
        assert_eq!(responses.len(), 1);
        assert_eq!(
            responses[0].message_type,
            MessageType::PchMessageTransferAck
        );
        assert!(events.is_empty());
    }

    #[test]
    fn gpm_pch_drops_records_without_page_address() {
        let controller = Arc::new(TrafficResourceService::new());
        let mut agent = AbisAgent::new(test_config(), controller);
        let paging_state = Arc::new(Mutex::new(PagingSupplierState::new(0, 0)));
        agent.set_paging_state(paging_state.clone());

        let gpm = GeneralPageMessage {
            config_msg_seq: 0,
            acc_msg_seq: 0,
            class_0_done: true,
            class_1_done: true,
            tmsi_done: true,
            ordered_tmsis: false,
            broadcast_done: false,
            reserved: 0,
            add_pfield: Vec::new(),
            page_records: vec![crate::lac::paging_messages::GeneralPageRecord::Broadcast {
                burst_type: cdma_common::consts::BURST_TYPE_SMS,
                bc_addr: vec![0xC5, 0x00, 0x10, 0x01, 0x01],
            }],
        };
        let wire_type = MessageId::GeneralPage
            .wire_type(WireChannel::ForwardCommon)
            .unwrap();
        let pch = PchMessageTransferMessage {
            correlation_id: Some(cdma_abis::control::CorrelationId(43)),
            mobile_identities: vec![MobileIdentity::Esn(0xAAAA)],
            cell_identifier_list: None,
            air_interface_message: Some(
                AirInterfaceMessagePayload::new(wire_type, gpm.to_sdu().to_packed_bytes()).unwrap(),
            ),
            layer2_ack_request_results: None,
            abis_ack_notify: None,
        };
        let bytes = pch.encode().unwrap();
        let msg = decode(&bytes).unwrap();

        let (responses, events) = agent.handle_message(&msg);
        assert_eq!(responses.len(), 1);
        assert_eq!(
            responses[0].message_type,
            MessageType::PchMessageTransferAck
        );
        assert!(events.is_empty());
        assert!(paging_state.lock().pending_page_records.is_empty());
    }

    #[test]
    fn gpm_pch_queues_correlated_page_record() {
        let controller = Arc::new(TrafficResourceService::new());
        let mut agent = AbisAgent::new(test_config(), controller);
        let paging_state = Arc::new(Mutex::new(PagingSupplierState::new(0, 0)));
        agent.set_paging_state(paging_state.clone());

        let record = GeneralPageRecord::Class1 {
            esn: 0x1234_5678,
            msg_seq: 3,
            special_service: false,
            service_option: None,
        };
        let gpm = GeneralPageMessage {
            config_msg_seq: 0,
            acc_msg_seq: 0,
            class_0_done: true,
            class_1_done: true,
            tmsi_done: true,
            ordered_tmsis: false,
            broadcast_done: false,
            reserved: 0,
            add_pfield: Vec::new(),
            page_records: vec![record.clone()],
        };
        let wire_type = MessageId::GeneralPage
            .wire_type(WireChannel::ForwardCommon)
            .unwrap();
        let pch = PchMessageTransferMessage {
            correlation_id: Some(cdma_abis::control::CorrelationId(43)),
            mobile_identities: vec![MobileIdentity::Esn(0x1234_5678)],
            cell_identifier_list: None,
            air_interface_message: Some(
                AirInterfaceMessagePayload::new(wire_type, gpm.to_sdu().to_packed_bytes()).unwrap(),
            ),
            layer2_ack_request_results: None,
            abis_ack_notify: None,
        };
        let bytes = pch.encode().unwrap();
        let msg = decode(&bytes).unwrap();

        let (responses, events) = agent.handle_message(&msg);
        assert_eq!(responses.len(), 1);
        assert_eq!(
            responses[0].message_type,
            MessageType::PchMessageTransferAck
        );
        assert!(events.is_empty());

        let guard = paging_state.lock();
        assert_eq!(guard.pending_page_records.len(), 1);
        assert_eq!(guard.pending_page_records[0].record, record);
        assert_eq!(guard.pending_page_records[0].correlation_id, Some(43));
    }

    #[test]
    fn page_response_cancel_sends_positive_pch_ack() {
        let controller = Arc::new(TrafficResourceService::new());
        let mut agent = AbisAgent::new(test_config(), controller);
        let paging_state = Arc::new(Mutex::new(PagingSupplierState::new(0, 0)));
        agent.set_paging_state(paging_state.clone());
        let (imsi_m_s1, imsi_m_s2) =
            cdma_common::paging::imsi_s_from_imsi("209990123456789").unwrap();

        paging_state
            .lock()
            .pending_page_records
            .push(PendingPageRecord::new_with_correlation(
                GeneralPageRecord::Class0 {
                    page_subclass: 3,
                    msg_seq: 0,
                    imsi_s: None,
                    imsi_11_12: Some(cdma_common::paging::imsi_11_12_from_digits("99").unwrap()),
                    mcc: None,
                    imsi_addr_num: None,
                    imsi_m_s1: Some(imsi_m_s1),
                    imsi_m_s2: Some(imsi_m_s2),
                    special_service: false,
                    service_option: None,
                },
                MsPageAddress::ImsiS {
                    imsi_m_s1,
                    imsi_m_s2,
                    mcc: None,
                    imsi_11_12: Some(cdma_common::paging::imsi_11_12_from_digits("99").unwrap()),
                },
                Some(55),
            ));

        let responses =
            agent.check_page_response_cancel(&minimal_page_response_event("209990123456789"));

        assert_eq!(responses.len(), 1);
        let ack_bytes = encode(&responses[0]).unwrap();
        let ack = PchMessageTransferAckMessage::decode(&ack_bytes).unwrap();
        assert_eq!(ack.correlation_id.map(|c| c.0), Some(55));
        assert_eq!(ack.cause, None);
        assert_eq!(ack.bts_l2_termination, Some(true));
        assert!(paging_state.lock().pending_page_records.is_empty());
    }

    #[test]
    fn assignment_pch_queues_directed_sdu_with_ack() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let mut agent = AbisAgent::new(test_config(), controller.clone());
        let paging_state = Arc::new(Mutex::new(PagingSupplierState::new(0, 0)));
        agent.set_paging_state(paging_state.clone());

        let ccr = test_ccr();
        let setup_msg = make_bts_setup_with_so(
            ccr,
            0xDEAD,
            Some(ServiceOption(SERVICE_OPTION_PACKET_DATA_RC3)),
        );
        let _ = agent.handle_message(&setup_msg);
        let walsh_code = agent.walsh_code_for(&ccr).unwrap();

        let ecam_msg = make_ecam_pch_with_ack(walsh_code, 3, 3, true);
        let (responses, events) = agent.handle_message(&ecam_msg);

        assert_eq!(
            responses[0].message_type,
            MessageType::PchMessageTransferAck
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AbisAgentEvent::TrafficConnected { .. }))
        );

        let guard = paging_state.lock();
        assert_eq!(guard.pending_directed_sdus.len(), 1);
        let dr = &guard.pending_directed_sdus[0];
        assert!(dr.mcsb.ack_req);
    }

    #[test]
    fn access_msg_seq_recording_uses_full_imsi_when_present() {
        let controller = Arc::new(TrafficResourceService::new());
        let mut agent = AbisAgent::new(test_config(), controller);
        let paging_state = Arc::new(Mutex::new(PagingSupplierState::new(
            cdma_common::paging::mcc_from_digits("310").unwrap(),
            cdma_common::paging::imsi_11_12_from_digits("26").unwrap(),
        )));
        agent.set_paging_state(paging_state.clone());

        let event = minimal_access_event("209990123456789", 7);
        agent.record_access_msg_seq(&event);

        let wire_type = MessageId::Order
            .wire_type(WireChannel::ForwardCommon)
            .unwrap();
        let payload = AirInterfaceMessagePayload::new(wire_type, [0x6C, 0x00]).unwrap();
        paging_state
            .lock()
            .queue_directed_pch(
                &MobileIdentity::Imsi("209990123456789".to_string()),
                &payload,
                true,
                Some(99),
                true,
            )
            .unwrap();

        let mut guard = paging_state.lock();
        let dr = guard.pending_directed_sdus.pop_front().unwrap();
        assert!(dr.mcsb.valid_ack);
        assert_eq!(dr.mcsb.ack_seq, 7);
    }

    #[test]
    fn esn_addressed_message_acknowledges_the_access_probe_and_reports_its_ack() {
        const ESN: u32 = 0x4CDC_1D09;
        const ACCESS_MSG_SEQ: u8 = 6;
        const CORRELATION_ID: u32 = 99;
        let controller = Arc::new(TrafficResourceService::new());
        let mut agent = AbisAgent::new(test_config(), controller);
        let paging_state = Arc::new(Mutex::new(PagingSupplierState::new(
            cdma_common::paging::mcc_from_digits("310").unwrap(),
            cdma_common::paging::imsi_11_12_from_digits("26").unwrap(),
        )));
        agent.set_paging_state(paging_state.clone());

        let mut event = minimal_access_event("209990123456789", ACCESS_MSG_SEQ);
        event.esn = Some(ESN);
        agent.record_access_msg_seq(&event);

        let wire_type = MessageId::Order
            .wire_type(WireChannel::ForwardCommon)
            .unwrap();
        let payload = AirInterfaceMessagePayload::new(wire_type, [0x6C, 0x00]).unwrap();
        paging_state
            .lock()
            .queue_directed_pch(
                &MobileIdentity::Esn(ESN),
                &payload,
                true,
                Some(CORRELATION_ID),
                true,
            )
            .unwrap();
        let sent = paging_state
            .lock()
            .pending_directed_sdus
            .pop_front()
            .unwrap();
        assert!(sent.mcsb.valid_ack);
        assert_eq!(sent.mcsb.ack_seq, ACCESS_MSG_SEQ);

        event.valid_ack = true;
        event.ack_seq = Some(sent.mcsb.msg_seq);
        assert_eq!(agent.check_access_ack_notify(&event).len(), 1);
    }

    #[test]
    fn setup_with_so33_reserves_walsh_then_ecam_commits_rc3() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let mut agent = AbisAgent::new(test_config(), controller.clone());

        let ccr = test_ccr();
        let setup_msg = make_bts_setup_with_so(
            ccr,
            0xDEAD,
            Some(ServiceOption(SERVICE_OPTION_PACKET_DATA_RC3)),
        );

        let (responses, _events) = agent.handle_message(&setup_msg);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].message_type, MessageType::Connect);
        let walsh_code = agent.walsh_code_for(&ccr).unwrap();

        // No RX installed yet — channel not committed.
        assert!(controller.traffic_rx_pool().lock().is_empty());

        // Send ECAM via PchMessageTransfer to commit the channel.
        let ecam_msg = make_ecam_pch(walsh_code, 3, 3);
        let (responses, events) = agent.handle_message(&ecam_msg);

        // PchMessageTransferAck response + TrafficConnected event.
        assert_eq!(responses.len(), 1);
        assert_eq!(
            responses[0].message_type,
            MessageType::PchMessageTransferAck
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AbisAgentEvent::TrafficConnected { .. }))
        );

        // RX request now installed with rev_rc=3.
        let rx_pool = controller.traffic_rx_pool().lock();
        let rx = rx_pool.iter().find(|r| r.walsh_code == walsh_code);
        assert!(rx.is_some());
        assert_eq!(rx.unwrap().assigned_rev_rc, 3);
    }

    #[test]
    fn setup_reserves_walsh_then_cam_commits_rc1() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let mut agent = AbisAgent::new(test_config(), controller.clone());

        let ccr = test_ccr();
        let setup_msg =
            make_bts_setup_with_so(ccr, 0xDEAD, Some(ServiceOption(SERVICE_OPTION_SMS)));

        let (responses, _events) = agent.handle_message(&setup_msg);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].message_type, MessageType::Connect);
        let walsh_code = agent.walsh_code_for(&ccr).unwrap();

        assert!(controller.traffic_rx_pool().lock().is_empty());

        let cam_msg = make_cam_pch(walsh_code);
        let (responses, events) = agent.handle_message(&cam_msg);

        assert_eq!(responses.len(), 1);
        assert_eq!(
            responses[0].message_type,
            MessageType::PchMessageTransferAck
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AbisAgentEvent::TrafficConnected { .. }))
        );

        let rx_pool = controller.traffic_rx_pool().lock();
        let rx = rx_pool.iter().find(|r| r.walsh_code == walsh_code);
        assert!(rx.is_some());
        assert_eq!(rx.unwrap().assigned_rev_rc, 1);
        assert_eq!(controller.traffic_channels_pool().len(), 1);
    }

    fn release_request_cause(message: &AbisMessage) -> Option<u8> {
        let bytes = encode(message).expect("encode");
        BtsReleaseRequestMessage::decode(&bytes)
            .expect("decode")
            .cause
    }

    #[test]
    fn link_loss_release_is_off_unless_configured() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let config = AbisAgentConfig {
            radio_link_loss_release: false,
            ..test_config()
        };
        let mut agent = AbisAgent::new(config, controller.clone());
        let ccr = test_ccr();
        agent.handle_message(&make_bts_setup(ccr, 0xBEEF));
        let start = Instant::now();

        let (responses, events) = agent.check_radio_links(start + RADIO_LINK_NEVER_UP * 4);
        assert!(responses.is_empty());
        assert!(events.is_empty());
        assert!(agent.walsh_code_for(&ccr).is_some());
    }

    #[test]
    fn channel_that_never_decodes_is_released_after_setup_limit() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let mut agent = AbisAgent::new(test_config(), controller.clone());
        let ccr = test_ccr();
        agent.handle_message(&make_bts_setup(ccr, 0xBEEF));
        let walsh_code = agent.walsh_code_for(&ccr).unwrap();
        let start = Instant::now();

        let (responses, _) =
            agent.check_radio_links(start + RADIO_LINK_NEVER_UP - Duration::from_millis(100));
        assert!(responses.is_empty());

        let (responses, events) =
            agent.check_radio_links(start + RADIO_LINK_NEVER_UP + Duration::from_millis(100));
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].message_type, MessageType::BtsReleaseRequest);
        assert_eq!(release_request_cause(&responses[0]), None);
        assert!(matches!(
            &events[0],
            AbisAgentEvent::BtsReleaseInitiated { ccr: c, walsh_code: w }
            if *c == ccr && *w == walsh_code
        ));
        assert_eq!(agent.active_session_count(), 1);

        let requested = start + RADIO_LINK_NEVER_UP + Duration::from_millis(100);
        let (responses, _) = agent.check_radio_links(requested + Duration::from_secs(1));
        assert!(responses.is_empty(), "no repeat before Trelreqb");
        let (responses, _) = agent.check_radio_links(requested + RELEASE_REQUEST_RESEND);
        assert_eq!(responses.len(), 1, "one resend at Trelreqb");
        let (responses, _) =
            agent.check_radio_links(requested + RELEASE_REQUEST_RESEND + Duration::from_secs(1));
        assert!(responses.is_empty());
    }

    #[test]
    fn channel_that_stops_decoding_is_released_and_freed_if_bsc_is_silent() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let mut agent = AbisAgent::new(test_config(), controller.clone());
        let ccr = test_ccr();
        agent.handle_message(&make_bts_setup(ccr, 0xBEEF));
        let walsh_code = agent.walsh_code_for(&ccr).unwrap();
        for _ in 0..RADIO_LINK_MIN_VALID_FRAMES - 1 {
            controller
                .power_control()
                .outer_loop_tick(None, walsh_code, true);
        }
        assert!(agent.check_radio_links(Instant::now()).0.is_empty());
        controller
            .power_control()
            .outer_loop_tick(None, walsh_code, true);
        let last_valid = controller
            .power_control()
            .valid_frame_at(walsh_code, RADIO_LINK_MIN_VALID_FRAMES - 1)
            .unwrap();

        let (responses, _) =
            agent.check_radio_links(last_valid + RADIO_LINK_LOSS - Duration::from_millis(100));
        assert!(responses.is_empty());

        let requested = last_valid + RADIO_LINK_LOSS + Duration::from_millis(100);
        let (responses, _) = agent.check_radio_links(requested);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].message_type, MessageType::BtsReleaseRequest);

        let (_, events) = agent.check_radio_links(requested + RELEASE_REQUEST_TIMEOUT);
        assert!(matches!(
            &events[0],
            AbisAgentEvent::TrafficReleased { ccr: c, walsh_code: w }
            if *c == ccr && *w == walsh_code
        ));
        assert_eq!(agent.active_session_count(), 0);
        assert!(
            controller
                .traffic_channels_pool()
                .lookup(walsh_code)
                .is_none()
        );
    }

    #[test]
    fn multiple_sessions_independent() {
        let controller = Arc::new(TrafficResourceService::new());
        controller
            .walsh_allocator()
            .lock()
            .reserve_system_channels(0, 1, 32);
        let mut agent = AbisAgent::new(test_config(), controller);

        let ccr1 = CallConnectionReference {
            market_id: 100,
            generating_entity_id: 200,
            call_connection_reference: 1,
        };
        let ccr2 = CallConnectionReference {
            market_id: 100,
            generating_entity_id: 200,
            call_connection_reference: 2,
        };

        agent.handle_message(&make_bts_setup(ccr1, 0x1111));
        agent.handle_message(&make_bts_setup(ccr2, 0x2222));
        assert_eq!(agent.active_session_count(), 2);

        let w1 = agent.walsh_code_for(&ccr1).unwrap();
        let w2 = agent.walsh_code_for(&ccr2).unwrap();
        assert_ne!(w1, w2);
    }
}

/// Convert an access channel event's identity fields to an MsAddress for
/// ack-notify matching.
fn access_event_to_ms_address(event: &AccessChannelEvent) -> Option<MsAddress> {
    if let Some(imsi) = event.imsi.as_deref() {
        if let Some(addr) = imsi_to_ms_address(imsi) {
            return Some(addr);
        }
    }

    if let Some(imsi_m_s1) = event.imsi_m_s1 {
        let imsi_m_s2 = event.imsi_m_s2.unwrap_or(0) as u16;
        if let (Some(mcc), Some(imsi_11_12)) = (event.imsi_mcc, event.imsi_11_12) {
            Some(MsAddress::ImsiClass0 {
                imsi_m_s1,
                imsi_m_s2,
                mcc,
                imsi_11_12,
            })
        } else {
            Some(MsAddress::ImsiS {
                imsi_m_s1,
                imsi_m_s2,
            })
        }
    } else if let Some(esn) = event.esn {
        Some(MsAddress::Esn(esn))
    } else {
        None
    }
}

fn imsi_to_ms_address(imsi: &str) -> Option<MsAddress> {
    let (imsi_m_s1, imsi_m_s2) = cdma_common::paging::imsi_s_from_imsi(imsi)?;
    let digits: String = imsi.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 15 {
        let mcc = cdma_common::paging::mcc_from_digits(&digits[0..3])?;
        let imsi_11_12 = cdma_common::paging::imsi_11_12_from_digits(&digits[3..5])?;
        Some(MsAddress::ImsiClass0 {
            imsi_m_s1,
            imsi_m_s2,
            mcc,
            imsi_11_12,
        })
    } else {
        Some(MsAddress::ImsiS {
            imsi_m_s1,
            imsi_m_s2,
        })
    }
}
