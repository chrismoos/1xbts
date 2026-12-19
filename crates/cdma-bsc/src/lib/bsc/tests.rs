#![allow(dead_code, unused_imports)]

use std::time::Duration;

use crate::addressing::is_packet_data_so;
use crate::config::{TrafficAssignmentConfig, TrafficRetryConfig};
use cdma_abis::bearer::{ChannelFamily, FrameContent, ReverseFchDcchFrame};
use cdma_common::consts::{
    SERVICE_OPTION_ASYNC_DATA, SERVICE_OPTION_BASIC_VOICE, SERVICE_OPTION_EVRC_A,
    SERVICE_OPTION_PACKET_DATA, SERVICE_OPTION_PACKET_DATA_RC3, SERVICE_OPTION_QCELP13,
    SERVICE_OPTION_REJECTED, SERVICE_OPTION_SMS,
};
use cdma_common::error::Error;
use cdma_common::lac::paging_messages::MsAddress;
use cdma_common::lac::paging_messages::MsPageAddress;
use cdma_common::lac::paging_messages::PagingChannelMessage;
use log::debug;
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use super::*;
use crate::abis_edge::BtsControlClient;
use crate::abis_edge::PchTransferAckEvent;
use crate::abis_edge::network::{NetworkBtsControlClient, NetworkClientConfig};
use crate::addressing::{select_imsi_class0_forward_address, select_initial_traffic_rcs};
use cdma_abis::control::typed::{CellId, pch_message_transfer_ack_cause::OAMP_INTERVENTION};
use cdma_bts::bts::abis_agent::AbisAgentConfig;
use cdma_bts::bts::{
    ChannelRegistry, TrafficChannelPool, TrafficResourceController, TrafficRxPool,
    TrafficRxRemovals, WalshAllocator,
};
use cdma_bts::lac as bts_lac;
use cdma_common::access::{
    AccessMessage, AccessMessageHeader, OriginationMessage,
    SERVICE_RESPONSE_PURPOSE_COUNTER_PROPOSE, SERVICE_RESPONSE_PURPOSE_REJECT, ServiceConfigRecord,
    ServiceConnectConnectionRecord, ServiceResponseMessage,
};
use cdma_common::bits::Bitstream;
use cdma_common::events::AccessChannelEvent;
use cdma_common::formatting::format_dtmf_digits;
use cdma_common::lac;
use cdma_common::lac::message_types::{MessageId, WireChannel};
use cdma_hlr::model::{
    RegistrationBinding, RegistrationState, Subscriber, SubscriberIdentity, SubscriberStatus,
};
use cdma_hlr::repository::HlrRepository;
use cdma_smsc::model::{
    DeliveryAttemptState, MoSmsFingerprint, SmsDeliveryAttempt, SmsState, SmsSubmission,
};
use cdma_smsc::repository::SmscRepository;
use itertools::Itertools;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

fn test_msc_client() -> Arc<dyn crate::a1_edge::MscClient> {
    Arc::new(crate::bsc::test_utils::AutoAssignmentMscClient::new())
}

#[derive(Default)]
struct CapturingBtsClient {
    pch_messages: Mutex<Vec<cdma_abis::control::typed::PchMessageTransferMessage>>,
}

struct CapturingNetworkBtsClient {
    inner: NetworkBtsControlClient,
    pch_messages: Mutex<Vec<cdma_abis::control::typed::PchMessageTransferMessage>>,
}

#[async_trait::async_trait]
impl BtsControlClient for CapturingBtsClient {
    async fn allocate_rc1_traffic(
        &self,
        _lc_generator: cdma_common::phy::long_code::LongCodeGenerator,
        _initial_lc_chip: u64,
        _esn: u32,
        _service_option: Option<u16>,
    ) -> Option<crate::abis_edge::BtsTrafficChannelHandle> {
        None
    }

    async fn allocate_rc2_traffic(
        &self,
        _lc_generator: cdma_common::phy::long_code::LongCodeGenerator,
        _initial_lc_chip: u64,
        _esn: u32,
        _service_option: Option<u16>,
    ) -> Option<crate::abis_edge::BtsTrafficChannelHandle> {
        None
    }

    async fn allocate_rc3_traffic(
        &self,
        _lc_generator: cdma_common::phy::long_code::LongCodeGenerator,
        _initial_lc_chip: u64,
        _fpc_subchan_gain: u8,
        _esn: u32,
        _include_sch: bool,
        _service_option: Option<u16>,
    ) -> Option<crate::abis_edge::BtsTrafficChannelHandle> {
        None
    }

    async fn deallocate_traffic(&self, _walsh_code: u8) {}

    async fn set_traffic_gain(&self, _walsh_code: u8, _gain_linear: f32) -> bool {
        false
    }

    async fn install_rx_request(&self, _request: cdma_common::traffic::TrafficRxRequest) {}

    async fn drop_pending_rx_request(&self, _walsh_code: u8) {}

    async fn request_rx_removal(&self, _walsh_code: u8) {}

    fn send_pch_message(
        &self,
        message: cdma_abis::control::typed::PchMessageTransferMessage,
    ) -> Result<(), String> {
        self.pch_messages.lock().push(message);
        Ok(())
    }

    fn traffic_queue_len(&self, _walsh_code: u8) -> Option<usize> {
        None
    }

    fn last_traffic_enqueue_at(&self, _walsh_code: u8) -> Option<Instant> {
        None
    }
}

#[async_trait::async_trait]
impl BtsControlClient for CapturingNetworkBtsClient {
    fn bearer_client(&self) -> Option<&dyn crate::abis_edge::BtsBearerClient> {
        self.inner.bearer_client()
    }

    async fn allocate_rc1_traffic(
        &self,
        lc_generator: cdma_common::phy::long_code::LongCodeGenerator,
        initial_lc_chip: u64,
        esn: u32,
        service_option: Option<u16>,
    ) -> Option<crate::abis_edge::BtsTrafficChannelHandle> {
        self.inner
            .allocate_rc1_traffic(lc_generator, initial_lc_chip, esn, service_option)
            .await
    }

    async fn allocate_rc2_traffic(
        &self,
        lc_generator: cdma_common::phy::long_code::LongCodeGenerator,
        initial_lc_chip: u64,
        esn: u32,
        service_option: Option<u16>,
    ) -> Option<crate::abis_edge::BtsTrafficChannelHandle> {
        self.inner
            .allocate_rc2_traffic(lc_generator, initial_lc_chip, esn, service_option)
            .await
    }

    async fn allocate_rc3_traffic(
        &self,
        lc_generator: cdma_common::phy::long_code::LongCodeGenerator,
        initial_lc_chip: u64,
        fpc_subchan_gain: u8,
        esn: u32,
        include_sch: bool,
        service_option: Option<u16>,
    ) -> Option<crate::abis_edge::BtsTrafficChannelHandle> {
        self.inner
            .allocate_rc3_traffic(
                lc_generator,
                initial_lc_chip,
                fpc_subchan_gain,
                esn,
                include_sch,
                service_option,
            )
            .await
    }

    async fn deallocate_traffic(&self, walsh_code: u8) {
        self.inner.deallocate_traffic(walsh_code).await;
    }

    async fn set_traffic_gain(&self, walsh_code: u8, gain_linear: f32) -> bool {
        self.inner.set_traffic_gain(walsh_code, gain_linear).await
    }

    async fn install_rx_request(&self, request: cdma_common::traffic::TrafficRxRequest) {
        self.inner.install_rx_request(request).await;
    }

    async fn drop_pending_rx_request(&self, walsh_code: u8) {
        self.inner.drop_pending_rx_request(walsh_code).await;
    }

    async fn request_rx_removal(&self, walsh_code: u8) {
        self.inner.request_rx_removal(walsh_code).await;
    }

    fn send_pch_message(
        &self,
        message: cdma_abis::control::typed::PchMessageTransferMessage,
    ) -> Result<(), String> {
        self.pch_messages.lock().push(message.clone());
        self.inner.send_pch_message(message)
    }

    fn drain_pch_transfer_acks(&self) -> Vec<crate::abis_edge::PchTransferAckEvent> {
        self.inner.drain_pch_transfer_acks()
    }

    fn traffic_queue_len(&self, walsh_code: u8) -> Option<usize> {
        self.inner.traffic_queue_len(walsh_code)
    }

    fn last_traffic_enqueue_at(&self, walsh_code: u8) -> Option<Instant> {
        self.inner.last_traffic_enqueue_at(walsh_code)
    }
}

fn test_agent_config() -> AbisAgentConfig {
    AbisAgentConfig {
        pilot_pn: 0,
        cell_id: CellId { cell: 1, sector: 1 },
        mscid: 1,
        radio_link_loss_release: false,
    }
}

fn test_network_client_config() -> NetworkClientConfig {
    NetworkClientConfig {
        cell_id: CellId { cell: 1, sector: 1 },
        mscid: 1,
        pilot_pn: 0,
        auth_mode: Default::default(),
        p_rev_in_use: 6,
        market_id: 1,
        generating_entity_id: 1,
    }
}

/// Registry holding one enrolled cell, optionally already in service.
fn test_registry(
    overhead: OverheadParameters,
    bts_client: Option<Arc<dyn BtsControlClient>>,
) -> Arc<BtsRegistry> {
    let registry = BtsRegistry::new();
    let entry = registry
        .enroll(BtsCellParams::from_overhead(overhead), None, None)
        .expect("first enrollment has no identity conflict");
    if let Some(client) = bts_client {
        entry.set_control(client);
    }
    registry
}

/// A BTS control client over empty resource pools, for tests that never
/// allocate a traffic channel.
fn idle_test_bts_client() -> Arc<dyn BtsControlClient> {
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    test_bts_client(
        Arc::new(Mutex::new(WalshAllocator::new())),
        traffic_channels,
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    )
}

/// Wrap the four shared pool `Arc`s into a `BtsControlClient` backed by
/// an in-memory Abis transport and AbisAgent. Uses the same two-phase
/// allocation path as the real network client.
pub(super) fn test_bts_client(
    walsh_allocator: Arc<Mutex<WalshAllocator>>,
    traffic_channels: TrafficChannelPool,
    traffic_rx_pool: TrafficRxPool,
    traffic_rx_removals: TrafficRxRemovals,
) -> Arc<dyn BtsControlClient> {
    let controller = Arc::new(TrafficResourceController::from_pools(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool,
        traffic_rx_removals,
        cdma_bts::bts::BtsPowerControlRegistry::default(),
    ));
    Arc::new(NetworkBtsControlClient::spawn_in_process(
        controller,
        test_agent_config(),
        test_network_client_config(),
    ))
}

fn test_capturing_bts_client(
    walsh_allocator: Arc<Mutex<WalshAllocator>>,
    traffic_channels: TrafficChannelPool,
    traffic_rx_pool: TrafficRxPool,
    traffic_rx_removals: TrafficRxRemovals,
) -> Arc<CapturingNetworkBtsClient> {
    let controller = Arc::new(TrafficResourceController::from_pools(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool,
        traffic_rx_removals,
        cdma_bts::bts::BtsPowerControlRegistry::default(),
    ));
    Arc::new(CapturingNetworkBtsClient {
        inner: NetworkBtsControlClient::spawn_in_process(
            controller,
            test_agent_config(),
            test_network_client_config(),
        ),
        pch_messages: Mutex::new(Vec::new()),
    })
}

fn pch_message_types(
    client: &CapturingNetworkBtsClient,
) -> Vec<cdma_common::lac::message_types::MessageId> {
    client
        .pch_messages
        .lock()
        .iter()
        .filter_map(|message| {
            let aim = message.air_interface_message.as_ref()?;
            MessageId::from_wire(
                cdma_common::lac::message_types::WireChannel::ForwardCommon,
                aim.message_type,
            )
        })
        .collect()
}

/// Cell the test registry enrolls. `test_registry` derives its cell from the
/// overhead parameters, whose default base id is 1, and the registry stamps
/// sector 1 on a cell it learns from overhead alone.
pub(super) const TEST_CELL: AccessCellId = AccessCellId { cell: 1, sector: 1 };

pub(super) fn test_access_event() -> AccessChannelEvent {
    AccessChannelEvent {
        pilot_report: None,
        access_signal: Default::default(),
        cell: Some(TEST_CELL),
        event_id: "test-access-event".to_string(),
        chip_start: 0,
        absolute_chip_start: None,
        receive_time: None,
        preamble_frames: 0,
        pd: 1,
        message_id: MessageId::Registration, // default; overridden per test
        msg_type_name: String::new(),
        address: None,
        resolved_address: None,
        subscriber_id: None,
        l3_summary: None,
        decoded_l3: None,
        pdu_summary: String::new(),
        msg_seq: None,
        ack_seq: None,
        ack_req: false,
        valid_ack: false,
        msid_type: None,
        esn: None,
        imsi: None,
        meid: None,
        imsi_m_s1: None,
        imsi_m_s2: None,
        imsi_class: None,
        imsi_addr_num: None,
        imsi_mcc: None,
        imsi_11_12: None,
        mob_p_rev: None,
        slot_cycle_index: None,
        scm: None,
        wall_clock_us: chrono::Utc::now().timestamp_micros() as u64,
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
        traffic_primary_bits: None,
        traffic_primary_rate_bps: None,
        traffic_primary_bearer_routed: false,
        traffic_voice_bits: None,
        traffic_voice_rate_bps: None,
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
        raw_pdu_bits: None,
        authentication: None,
    }
}

fn test_assignment_request_message(
    call_id: u64,
    circuit_id: u16,
    service_option: u16,
) -> crate::a1_edge::EncodedA1Message {
    crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::AssignmentRequest,
            cdma_ios::AssignmentRequestMessage {
                channel_type: cdma_ios::ChannelType {
                    speech_or_data_indicator: 0x01,
                    channel_rate_and_type: 0x08,
                    coding: 0x05,
                },
                circuit_identity_code: Some(cdma_ios::CircuitIdentityCode {
                    pcm_multiplexer: (circuit_id >> 5) & 0x07ff,
                    timeslot: (circuit_id & 0x1f) as u8,
                }),
                encryption_information: None,
                service_option: Some(cdma_ios::ServiceOption(service_option)),
                signals: Vec::new(),
                ms_information_records: None,
                priority: None,
                paca_timestamp: None,
                quality_of_service_parameters: None,
                a2p_bearer_session_params: None,
                a2p_bearer_format_params: None,
            }
            .encode()
            .unwrap(),
        ),
        Some(call_id),
    )
}

fn test_origination_l3(service_option: u16, sr_id: u8) -> AccessMessage {
    AccessMessage::Origination(OriginationMessage {
        header: AccessMessageHeader {
            pd: 1,
            message_id: MessageId::Origination,
        },
        mob_term: true,
        slot_cycle_index: 2,
        mob_p_rev: 6,
        scm: 0x2a,
        request_mode: 1,
        special_service: true,
        service_option: Some(service_option),
        pm: false,
        digit_mode: false,
        number_type: None,
        number_plan: None,
        more_fields: false,
        num_fields: 0,
        digits: Vec::new(),
        nar_an_cap: false,
        paca_reorig: false,
        return_cause: 0,
        more_records: false,
        encryption_supported: None,
        paca_supported: false,
        num_alt_so: 0,
        alt_service_options: Vec::new(),
        drs: None,
        uzid_incl: None,
        uzid: None,
        ch_ind: Some(1),
        sr_id: Some(sr_id),
        otd_supported: None,
        qpch_supported: None,
        enhanced_rc: None,
        for_rc_pref: None,
        rev_rc_pref: None,
        fch_supported: None,
        fch_capability: None,
        dcch_supported: None,
        dcch_capability: None,
        geo_loc_incl: None,
        geo_loc_type: None,
        rev_fch_gating_req: None,
        orig_reason: None,
        orig_count: None,
        sts_supported: None,
        cch_3x_supported: None,
        wll_incl: None,
        wll_device_type: None,
        global_emergency_call: None,
        ms_init_pos_loc_ind: None,
        qos_parms_incl: None,
        qos_parms_len: None,
        qos_parms: Vec::new(),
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
        prev_sid_incl: None,
        prev_sid: None,
        prev_nid_incl: None,
        prev_nid: None,
        prev_pzid_incl: None,
        prev_pzid: None,
        so_bitmap_ind: None,
        so_group_num: None,
        so_bitmap: None,
        sdb_desired_only: None,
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
        add_serv_instance_incl: None,
        add_service_instances: Vec::new(),
        bcmc_incl: None,
        bcmc: None,
        rev_pdch_supported: None,
        rev_pdch_capability: None,
        band_sub_rep_incl: None,
        num_band_subclass: None,
        band_subclass_sup: Vec::new(),
        add_geo_loc_incl: None,
        add_geo_loc_type_len_ind: None,
        add_geo_loc_type: None,
        remaining_bits: 0,
    })
}

fn test_registration_event_with_esn(esn: u32, msg_seq: u8) -> AccessChannelEvent {
    let mut registration = test_access_event();
    registration.message_id = MessageId::Registration;
    registration.msg_type_name = "Registration Message".to_string();
    registration.msg_seq = Some(msg_seq);
    registration.ack_req = true;
    registration.esn = Some(esn);
    registration.imsi_m_s1 = Some(0x0091_989e);
    registration.imsi_m_s2 = Some(0x0326);
    registration.imsi_class = Some(0);
    registration.imsi_mcc = Some(310);
    registration.imsi_11_12 = Some(99);
    registration.mob_p_rev = Some(6);
    registration.slot_cycle_index = Some(2);
    registration.scm = Some(0x2a);
    registration
}

fn test_bsc_with_max_slot_cycle_index(max_slot_cycle_index: u8) -> Bsc {
    let mut overhead = OverheadParameters::default();
    overhead.max_slot_cycle_index = max_slot_cycle_index;

    Bsc::new(Config {
        bts: test_registry(overhead, None),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    })
}

pub(super) async fn test_bsc_with_active_traffic_channel(
    service_option: u16,
) -> (Bsc, broadcast::Receiver<TrafficEvent>, u8) {
    test_bsc_with_active_traffic_channel_and_msc_client(service_option, test_msc_client()).await
}

pub(super) async fn test_bsc_with_active_traffic_channel_and_msc_client(
    service_option: u16,
    msc_client: Arc<dyn crate::a1_edge::MscClient>,
) -> (Bsc, broadcast::Receiver<TrafficEvent>, u8) {
    use std::sync::Arc;
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let (traffic_tx, traffic_rx) = broadcast::channel(32);

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: Some(traffic_tx),
        hlr_repo: None,
        msc_client,
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let esn = 0x1234_5678;
    let mut event = test_access_event();
    event.message_id = MessageId::Origination;
    event.msg_type_name = "Origination Message".to_string();
    event.msg_seq = Some(2);
    event.ack_req = true;
    event.esn = Some(esn);
    event.imsi_m_s1 = Some(0x0091_989e);
    event.imsi_m_s2 = Some(0x0326);
    event.imsi_class = Some(0);
    event.imsi_mcc = Some(310);
    event.imsi_11_12 = Some(99);
    event.mob_p_rev = Some(6);
    event.slot_cycle_index = Some(2);
    event.scm = Some(0x2a);
    event.service_option = Some(service_option);
    event.for_supported_rcs = vec![1, 2, 3, 4, 5];
    event.rev_supported_rcs = vec![1, 2, 3, 4];

    event.message_id = MessageId::Registration;
    event.msg_type_name = "Registration Message".to_string();
    event.service_option = None;
    bsc.inject_access_event(event).await;
    let addr = bsc.mobiles[0].fwd_address.clone();
    bsc.allocate_voice_channel_for_mobile(
        &addr,
        service_option,
        Some(service_option),
        1,
        2,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("traffic channel should be assigned");

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);
    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::Active;
    }

    (bsc, traffic_rx, walsh_code)
}

#[tokio::test]
async fn a1_mt_rejected_evrc_page_assigns_qcelp13k_rc2() {
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool.clone(),
        traffic_rx_removals,
    );
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(4);
    let msc: Arc<dyn crate::a1_edge::MscClient> = Arc::new(msc_client);

    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config
        .bts
        .resolve(None)
        .expect("one enrolled cell")
        .set_control(bts_client.clone() as Arc<dyn BtsControlClient>);
    bsc.config.msc_client = msc.clone();
    bsc.a1.msc_client = msc;

    let addr = MsAddress::ImsiS {
        imsi_m_s1: 7_137_214,
        imsi_m_s2: 512,
    };
    bsc.mobiles.push(MobileStation::new_for_test(
        addr.clone(),
        Some(0x1234_5678),
        Some("31099007137214".to_string()),
        3,
        MsState::Registered,
        2,
        Some(100),
    ));
    bsc.mobiles[0].for_supported_rcs = vec![1];
    bsc.mobiles[0].rev_supported_rcs = vec![1];

    let mut page_response = test_access_event();
    page_response.message_id = MessageId::PageResponse;
    page_response.msg_type_name = "Page Response Message".to_string();
    page_response.msg_seq = Some(3);
    page_response.ack_req = true;
    page_response.esn = Some(0x1234_5678);
    page_response.imsi_m_s1 = Some(7_137_214);
    page_response.imsi_m_s2 = Some(512);
    page_response.imsi_class = Some(1);
    page_response.imsi_mcc = Some(310);
    page_response.imsi_11_12 = Some(99);
    page_response.mob_p_rev = Some(3);
    page_response.slot_cycle_index = Some(2);
    page_response.scm = Some(0x6a);
    page_response.service_option = Some(SERVICE_OPTION_REJECTED);
    page_response.for_supported_rcs = vec![1];
    page_response.rev_supported_rcs = vec![1];

    let call_id = 0x1000_0001;
    let session_id = Uuid::new_v4();
    let pending = PendingVoicePage {
        session_id,
        page_address: MsPageAddress::ImsiS {
            imsi_m_s1: 7_137_214,
            imsi_m_s2: 512,
            mcc: Some(310),
            imsi_11_12: Some(99),
        },
        fwd_address: addr.clone(),
        pgslot: Some(100),
        slot_cycle_index: 2,
        started_at: Instant::now(),
        timeout: Duration::from_secs(10),
        retry_count: 0,
        next_retry_at: tokio::time::Instant::now(),
        last_target_chip: None,
        service_option: 3,
        leg_role: VoiceLegRole::Callee,
        a1_tag: Some(cdma_ios::Tag(9)),
        a1_call_id: Some(call_id),
        imsi: Some("31099007137214".to_string()),
        page_msg_seq: Some(5),
        page_correlation_id: Some(55),
    };

    assert!(bsc.handle_mt_page_response(&page_response, &pending, &addr));
    let outbound = tokio::time::timeout(Duration::from_secs(1), msc_endpoint.recv_from_bsc())
        .await
        .expect("A1 Paging Response should be sent")
        .expect("A1 endpoint should receive Paging Response");
    assert_eq!(
        outbound.message_type(),
        cdma_ios::MessageType::PagingResponse
    );
    assert!(
        bts_client.pch_messages.lock().is_empty(),
        "A1 Page Response should not send a standalone BS Ack before AssignmentRequest"
    );

    let pending_assignment = bsc
        .a1
        .pop_pending_assignment(call_id)
        .expect("Page Response should leave pending assignment state");
    assert_eq!(pending_assignment.ack_msg_seq, 3);
    assert!(matches!(
        &pending_assignment.kind,
        PendingA1AssignmentKind::Voice {
            renegotiate_from_so: Some(SERVICE_OPTION_REJECTED),
            ..
        }
    ));
    bsc.a1.push_pending_assignment(call_id, pending_assignment);

    bsc.handle_incoming_a1_message(test_assignment_request_message(
        call_id,
        0x0123,
        SERVICE_OPTION_QCELP13,
    ))
    .await;

    let pch_types = pch_message_types(&bts_client);
    assert_eq!(pch_types, vec![MessageId::ChannelAssignment]);
    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("QCELP-13K traffic channel should be assigned");
    assert_eq!((tc.for_rc, tc.rev_rc), (2, 2));
    assert_eq!(tc.service_option, SERVICE_OPTION_QCELP13);
    assert_eq!(tc.origination_service_option, Some(SERVICE_OPTION_REJECTED));
    assert_eq!(
        tc.service_negotiation_mode,
        ServiceNegotiationMode::ServiceNegotiation
    );
    assert_eq!(traffic_rx_pool.lock()[0].assigned_rev_rc, 2);
    let walsh_code = tc.walsh_code;
    let messages = bts_client.pch_messages.lock();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].layer2_ack_request_results.is_none());
    assert!(messages[0].abis_ack_notify.is_none());
    drop(messages);

    bsc.mobiles[0]
        .find_traffic_channel_by_walsh_mut(walsh_code)
        .expect("traffic channel should remain assigned")
        .mark_waiting_ms_ack();
    bsc.advance_waiting_ms_ack(
        TEST_CELL,
        walsh_code,
        0,
        "Mobile Station Acknowledgment Order",
    )
    .await;
    assert_eq!(
        bsc.mobiles[0]
            .find_traffic_channel_by_walsh(walsh_code)
            .expect("traffic channel should remain assigned")
            .state_label(),
        "WaitingServiceResponse"
    );
}

/// Verifies the BSC's A1 PagingRequest handling does not depend on prior
/// state for the same call_id. This is the order-tolerance the MSC-side
/// "defer the secondary-leg PagingRequest until primary AssignmentComplete"
/// change relies on: the PagingRequest may now arrive seconds after the
/// AssignmentRequest for the same call_id.
#[tokio::test]
async fn a1_paging_request_processes_independently_of_prior_assignment_request() {
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool,
        traffic_rx_removals,
    );
    let (msc_client, _msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(4);
    let msc: Arc<dyn crate::a1_edge::MscClient> = Arc::new(msc_client);

    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config
        .bts
        .resolve(None)
        .expect("one enrolled cell")
        .set_control(bts_client.clone() as Arc<dyn BtsControlClient>);
    bsc.config.msc_client = msc.clone();
    bsc.a1.msc_client = msc;

    let imsi = "31099007137215".to_string();
    let addr = MsAddress::ImsiS {
        imsi_m_s1: 7_137_215,
        imsi_m_s2: 512,
    };
    bsc.mobiles.push(MobileStation::new_for_test(
        addr.clone(),
        Some(0xCAFE_BABE),
        Some(imsi.clone()),
        6,
        MsState::Registered,
        2,
        Some(101),
    ));

    let call_id: u64 = 0x2000_0001;

    // 1) Send a stray AssignmentRequest first. Without a PendingA1Assignment
    //    queued (i.e., no Page Response has been seen for this call_id), the
    //    BSC's handler should warn and drop it without panicking or stamping
    //    any state that would block later PagingRequest handling.
    let assignment_request = crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::AssignmentRequest,
            cdma_ios::AssignmentRequestMessage {
                channel_type: cdma_ios::ChannelType {
                    speech_or_data_indicator: 0x01,
                    channel_rate_and_type: 0x08,
                    coding: 0x05,
                },
                circuit_identity_code: Some(cdma_ios::CircuitIdentityCode {
                    pcm_multiplexer: 0x0001,
                    timeslot: 0x01,
                }),
                encryption_information: None,
                service_option: Some(cdma_ios::ServiceOption::EVRC_A),
                signals: Vec::new(),
                ms_information_records: None,
                priority: None,
                paca_timestamp: None,
                quality_of_service_parameters: None,
                a2p_bearer_session_params: None,
                a2p_bearer_format_params: None,
            }
            .encode()
            .unwrap(),
        ),
        Some(call_id),
    );
    bsc.handle_incoming_a1_message(assignment_request).await;
    assert!(
        !bsc.paging.has_pending_voice_page(),
        "stray AssignmentRequest must not queue a voice page"
    );

    // 2) Now send PagingRequest for the registered mobile under the same
    //    call_id. The BSC should process it normally and queue a voice page.
    let paging_request = crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::PagingRequest,
            cdma_ios::PagingRequestMessage {
                mobile_identity_meid: None,
                mobile_identity_imsi: cdma_ios::MobileIdentity::Imsi(imsi.clone()),
                tag: Some(cdma_ios::Tag(call_id as u32)),
                cell_identifier_list: None,
                slot_cycle_index: Some(cdma_ios::SlotCycleIndex(2)),
                service_option: Some(cdma_ios::ServiceOption::EVRC_A),
                is2000_mobile_capabilities: None,
            }
            .encode()
            .unwrap(),
        ),
        Some(call_id),
    );
    bsc.handle_incoming_a1_message(paging_request).await;

    assert!(
        bsc.paging.has_pending_voice_page(),
        "PagingRequest after AssignmentRequest must queue a voice page"
    );
}

#[tokio::test]
async fn concurrent_mt_voice_pages_are_tracked_per_mobile() {
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool,
        traffic_rx_removals,
    );

    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config
        .bts
        .resolve(None)
        .expect("one enrolled cell")
        .set_control(bts_client.clone() as Arc<dyn BtsControlClient>);

    let first_addr = MsAddress::ImsiS {
        imsi_m_s1: 7_137_215,
        imsi_m_s2: 512,
    };
    let second_addr = MsAddress::ImsiS {
        imsi_m_s1: 7_137_216,
        imsi_m_s2: 512,
    };
    for (addr, esn, pgslot) in [
        (first_addr.clone(), 0xCAFE_BABE, 101),
        (second_addr.clone(), 0xCAFE_BABF, 102),
    ] {
        bsc.mobiles.push(MobileStation::new_for_test(
            addr,
            Some(esn),
            None,
            6,
            MsState::Registered,
            2,
            Some(pgslot),
        ));
    }

    bsc.start_bs_voice_call_for_mobile(&first_addr, SERVICE_OPTION_EVRC_A, None, Some(101), None);
    bsc.start_bs_voice_call_for_mobile(&second_addr, SERVICE_OPTION_EVRC_A, None, Some(102), None);

    assert_eq!(bsc.paging.pending_voice_page_count(), 2);
    let first = bsc
        .paging
        .take_voice_page_for_address(&first_addr)
        .expect("first mobile should retain its pending voice page");
    assert_eq!(first.a1_call_id, Some(101));
    assert_eq!(bsc.paging.pending_voice_page_count(), 1);
    let second = bsc
        .paging
        .take_voice_page_for_address(&second_addr)
        .expect("second mobile should retain its pending voice page");
    assert_eq!(second.a1_call_id, Some(102));
    assert!(!bsc.paging.has_pending_voice_page());
}

#[tokio::test]
async fn mt_voice_on_existing_so33_uses_traffic_service_negotiation() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;
    bsc.mobiles[0].subscriber_id = Some(Uuid::new_v4());
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());

    let addr = bsc.mobiles[0].fwd_address.clone();
    bsc.start_bs_voice_call_for_mobile(&addr, 3, None, None, None);

    assert!(
        !bsc.paging.has_pending_voice_page(),
        "active traffic MT call setup must not page on the common channel"
    );
    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("SO33 traffic channel should remain assigned");
    assert_eq!(tc.walsh_code, walsh_code);
    assert_eq!(
        tc.service_option, SERVICE_OPTION_PACKET_DATA_RC3,
        "SO33 packet connection stays primary"
    );
    assert_eq!(tc.voice_service_option, Some(SERVICE_OPTION_EVRC_A));
    assert_eq!(tc.voice_connection_ref, Some(1));
    assert_eq!(tc.voice_service_ref_id, Some(2));
    assert!(matches!(
        tc.channel_state,
        ChannelState::WaitingServiceResponse { .. }
    ));

    let event = traffic_rx
        .try_recv()
        .expect("Service Request should be sent on F-TCH");
    let service_request = event
        .service_request
        .expect("traffic event should carry Service Request params");
    let cfg = service_request
        .service_config
        .expect("Service Request propose should include service config");
    let service_options: Vec<u16> = cfg
        .connections
        .iter()
        .map(|connection| connection.service_option)
        .collect();
    assert_eq!(service_options, vec![SERVICE_OPTION_EVRC_A]);
    assert_eq!(cfg.connections[0].con_ref, 1);
    assert_eq!(cfg.connections[0].sr_id, 2);
}

#[tokio::test]
async fn mt_voice_on_incomplete_so33_releases_before_paging() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;
    bsc.mobiles[0].subscriber_id = Some(Uuid::new_v4());
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());
    bsc.mobiles[0]
        .find_traffic_channel_by_walsh_mut(walsh_code)
        .expect("traffic channel should exist")
        .mark_waiting_service_response();
    while traffic_rx.try_recv().is_ok() {}

    let addr = bsc.mobiles[0].fwd_address.clone();
    bsc.start_bs_voice_call_for_mobile(&addr, SERVICE_OPTION_EVRC_A, None, Some(103), None);

    assert!(!bsc.paging.has_pending_voice_page());
    assert_eq!(bsc.voice.deferred_pages_after_release.len(), 1);
    assert!(
        bsc.mobiles[0]
            .traffic_channel()
            .is_some_and(TrafficChannelInfo::is_releasing)
    );
    let events = std::iter::from_fn(|| traffic_rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(events.iter().any(|event| {
        event
            .order
            .as_ref()
            .is_some_and(|order| order.order == RELEASE_ORDER_CODE)
    }));
    assert!(events.iter().all(|event| event.service_request.is_none()));

    complete_traffic_release_guard(&mut bsc, walsh_code).await;

    assert!(bsc.mobiles[0].traffic_channel().is_none());
    assert!(bsc.voice.deferred_pages_after_release.is_empty());
    assert!(bsc.paging.pending_voice_page_for_address(&addr));
}

#[tokio::test]
async fn pending_mt_voice_page_rejects_packet_reorigination() {
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool,
        traffic_rx_removals,
    );
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config
        .bts
        .resolve(None)
        .expect("one enrolled cell")
        .set_control(bts_client.clone() as Arc<dyn BtsControlClient>);

    bsc.inject_access_event(test_registration_event_with_esn(0x1234_5678, 1))
        .await;
    let addr = bsc.mobiles[0].fwd_address.clone();
    bsc.start_bs_voice_call_for_mobile(&addr, SERVICE_OPTION_EVRC_A, None, Some(104), None);
    assert!(bsc.paging.pending_voice_page_for_address(&addr));

    let mut origination = test_registration_event_with_esn(0x1234_5678, 2);
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA_RC3);
    bsc.inject_access_event(origination).await;

    assert!(bsc.mobiles[0].traffic_channel().is_none());
    assert!(bsc.paging.pending_voice_page_for_address(&addr));
    let forward_order_type = MessageId::Order
        .wire_type(WireChannel::ForwardCommon)
        .expect("Order Message has a forward common-channel type");
    let rejected = bts_client
        .pch_messages
        .lock()
        .iter()
        .filter_map(|message| message.air_interface_message.as_ref())
        .filter(|message| message.message_type == forward_order_type)
        .filter_map(|message| {
            let mut bits = Bitstream::new_bytes(&message.message);
            lac::paging_messages::OrderMessage::from_sdu(&mut bits).ok()
        })
        .any(|order| {
            order.order == RELEASE_ORDER_CODE
                && order.ordq == RELEASE_ORDER_SERVICE_OPTION_REJECTED_QUALIFIER
        });
    assert!(rejected, "packet reorigination should receive a rejection");
}

#[tokio::test]
async fn active_mt_voice_call_rejects_packet_reorigination() {
    let (mut bsc, _traffic_rx, walsh_code) = test_bsc_with_active_traffic_channel(3).await;
    let session_id = Uuid::new_v4();
    bsc.mobiles[0]
        .find_traffic_channel_by_walsh_mut(walsh_code)
        .expect("traffic channel should exist")
        .voice_session_id = Some(session_id);

    let mut origination = test_registration_event_with_esn(0x1234_5678, 2);
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA_RC3);
    bsc.inject_access_event(origination).await;

    let traffic = bsc.mobiles[0]
        .traffic_channel()
        .expect("voice traffic channel should remain allocated");
    assert_eq!(traffic.walsh_code, walsh_code);
    assert_eq!(traffic.voice_session_id, Some(session_id));
    assert!(!bsc.paging.has_pending_voice_page());
}

/// Build a reverse Service Response carrying a counter-propose with the
/// given SO. Suitable for `bsc.inject_access_event(...)` against a TCH
/// currently in `WaitingServiceResponse`.
fn test_service_response_counter_propose(
    walsh_code: u8,
    serv_req_seq: u8,
    proposed_so: u16,
) -> AccessChannelEvent {
    let mut event = test_access_event();
    event.message_id = MessageId::ServiceResponse;
    event.msg_type_name = "Service Response Message".to_string();
    event.msg_seq = Some(0);
    event.ack_req = true;
    event.ack_seq = Some(0);
    event.traffic_walsh_code = Some(walsh_code);
    event.decoded_l3 = Some(AccessMessage::ServiceResponse(ServiceResponseMessage {
        serv_req_seq,
        resp_purpose: SERVICE_RESPONSE_PURPOSE_COUNTER_PROPOSE,
        service_config: Some(ServiceConfigRecord {
            for_mux_option: 1,
            rev_mux_option: 1,
            for_rates: 0xF0,
            rev_rates: 0xF0,
            connection_records: vec![ServiceConnectConnectionRecord {
                con_ref: 0,
                service_option: proposed_so,
                for_traffic: 1,
                rev_traffic: 1,
                ui_encrypt_mode: 0,
                sr_id: 1,
                rlp_info_incl: false,
                rlp_blob: None,
                qos_parms: None,
            }],
            fch_cc_incl: true,
            fch_frame_size: Some(0),
            for_fch_rc: Some(3),
            rev_fch_rc: Some(3),
            dcch_cc_incl: false,
            for_sch_cc_incl: false,
            rev_sch_cc_incl: false,
        }),
    }));
    event
}

fn test_service_response_reject(walsh_code: u8, serv_req_seq: u8) -> AccessChannelEvent {
    let mut event = test_access_event();
    event.message_id = MessageId::ServiceResponse;
    event.msg_type_name = "Service Response Message".to_string();
    event.msg_seq = Some(0);
    event.ack_req = true;
    event.ack_seq = Some(0);
    event.traffic_walsh_code = Some(walsh_code);
    event.decoded_l3 = Some(AccessMessage::ServiceResponse(ServiceResponseMessage {
        serv_req_seq,
        resp_purpose: SERVICE_RESPONSE_PURPOSE_REJECT,
        service_config: None,
    }));
    event
}

fn test_ms_release_order(walsh_code: u8) -> AccessChannelEvent {
    let mut event = test_access_event();
    event.message_id = MessageId::Order;
    event.msg_type_name = "Order Message".to_string();
    event.msg_seq = Some(6);
    event.ack_req = false;
    event.traffic_walsh_code = Some(walsh_code);
    event.order_code = Some(RELEASE_ORDER_CODE);
    event
}

async fn complete_traffic_release_guard(bsc: &mut Bsc, walsh_code: u8) {
    let tc = bsc
        .mobiles
        .get_traffic_channel_mut(TEST_CELL, walsh_code)
        .expect("traffic channel should remain during the release guard");
    tc.channel_state = ChannelState::Releasing {
        release_guard_started_at: Instant::now()
            - traffic_channel::TRAFFIC_RELEASE_GUARD
            - Duration::from_millis(1),
    };
    bsc.poll_traffic_channel_lifecycle(Duration::from_secs(5))
        .await;
}

/// Wait briefly for a captured A1 message from the BSC and decode its type.
async fn recv_a1_with_timeout(
    endpoint: &crate::a1_edge::InProcessMscEndpoint,
) -> Option<(cdma_ios::MessageType, Option<u64>)> {
    let msg = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        endpoint.recv_from_bsc(),
    )
    .await
    .ok()
    .flatten()?;
    let call_id = msg.call_id();
    let decoded = msg.decode().ok()?;
    Some((decoded.message_type, call_id))
}

async fn drain_a1_until_assignment_failure(
    endpoint: &crate::a1_edge::InProcessMscEndpoint,
) -> Option<u64> {
    for _ in 0..16 {
        match recv_a1_with_timeout(endpoint).await {
            Some((cdma_ios::MessageType::AssignmentFailure, Some(call_id))) => {
                return Some(call_id);
            }
            Some(_) => continue,
            None => return None,
        }
    }
    None
}

#[tokio::test]
async fn mt_voice_on_pre_is2000_traffic_releases_before_paging() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    bsc.mobiles[0].mob_p_rev = 3;
    bsc.mobiles[0].subscriber_id = Some(Uuid::new_v4());
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());
    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .expect("traffic channel should exist");
    tc.for_rc = 2;
    tc.rev_rc = 2;

    let addr = bsc.mobiles[0].fwd_address.clone();
    bsc.start_bs_voice_call_for_mobile(&addr, SERVICE_OPTION_QCELP13, None, Some(77), None);

    assert!(
        !bsc.paging.has_pending_voice_page(),
        "page must wait until the legacy traffic channel is released"
    );
    assert_eq!(bsc.voice.deferred_pages_after_release.len(), 1);
    assert!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .is_some_and(TrafficChannelInfo::is_releasing)
    );

    let events = std::iter::from_fn(|| traffic_rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        events.iter().any(|event| event
            .order
            .as_ref()
            .is_some_and(|order| order.order == RELEASE_ORDER_CODE)),
        "release order must precede the page"
    );
    assert!(
        events.iter().all(|event| event.service_request.is_none()),
        "pre-IS-2000 mobile must not receive an in-traffic Service Request"
    );

    bsc.inject_access_event(test_ms_release_order(walsh_code))
        .await;

    assert!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .is_some_and(TrafficChannelInfo::is_releasing),
        "MS Release Order must keep the traffic channel through the radio guard"
    );
    assert_eq!(bsc.voice.deferred_pages_after_release.len(), 1);
    assert!(!bsc.paging.has_pending_voice_page());

    complete_traffic_release_guard(&mut bsc, walsh_code).await;

    assert!(bsc.mobiles[0].traffic_channel.is_none());
    assert!(bsc.voice.deferred_pages_after_release.is_empty());
    assert!(
        bsc.paging.has_pending_voice_page(),
        "normal paging must start after traffic teardown"
    );
}

#[tokio::test]
async fn reverse_qcelp_media_requires_active_session_and_stops_on_release() {
    let (mut bsc, _traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    let bsc_bearer = Arc::new(cdma_ios::VoiceBearerManager::new(
        std::net::Ipv4Addr::LOCALHOST,
    ));
    let msc_bearer = cdma_ios::VoiceBearerManager::new(std::net::Ipv4Addr::LOCALHOST);
    let circuit_id = 0x1234;
    let bsc_local = bsc_bearer.open_circuit(circuit_id, None).await.unwrap();
    let msc_local = msc_bearer
        .open_circuit(circuit_id, Some(bsc_local))
        .await
        .unwrap();
    bsc_bearer.set_circuit_remote(circuit_id, msc_local);
    let payload_types = cdma_ios::BearerPayloadTypes {
        voice: cdma_ios::VoiceBearerPayloadType {
            format: cdma_ios::VoiceBearerFormat::Vocoder13k,
            payload_type: cdma_ios::voice_bearer::VOICE_RTP_PAYLOAD_TYPE,
        },
        telephone_event: None,
    };
    bsc_bearer.set_circuit_payload_types(circuit_id, payload_types);
    msc_bearer.set_circuit_payload_types(circuit_id, payload_types);
    bsc_bearer
        .send_frame(&cdma_ios::VoiceBearerFrame {
            circuit_id,
            rate_bps: 1_800,
            payload: vec![0; 3],
        })
        .await
        .expect("prime bearer socket");
    msc_bearer.recv().await.expect("receive priming frame");
    bsc.config.msc_voice_bearer = Some(bsc_bearer);
    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .expect("traffic channel should exist");
    tc.service_option = SERVICE_OPTION_QCELP13;
    tc.voice_service_option = None;
    tc.msc_circuit_id = Some(circuit_id);
    assert!(
        bsc.relay_reverse_silence_to_msc(TEST_CELL, walsh_code)
            .is_err()
    );
    bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .unwrap()
        .voice_session_id = Some(Uuid::new_v4());

    bsc.relay_reverse_silence_to_msc(TEST_CELL, walsh_code)
        .expect("bad frame should produce bearer silence");
    let received = tokio::time::timeout(Duration::from_secs(1), msc_bearer.recv())
        .await
        .expect("silence frame should arrive")
        .expect("bearer should remain open");
    let cdma_ios::voice_bearer::BearerEvent::Voice(frame) = received else {
        panic!("expected voice bearer frame");
    };
    assert_eq!(frame.circuit_id, circuit_id);
    let codec = cdma_voice::VoiceCodec::Qcelp13k;
    let rate = codec
        .rate_from_bps(frame.rate_bps)
        .expect("QCELP silence rate");
    let mut decoder = cdma_voice::VoiceDecoder::new(codec).expect("QCELP decoder");
    let pcm = decoder
        .decode(rate, &frame.payload)
        .expect("decode substituted silence");
    let energy: i64 = pcm.iter().map(|&sample| i64::from(sample).pow(2)).sum();
    assert!(
        energy < 200_000_000,
        "substituted frame must decode quietly"
    );

    bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .unwrap()
        .mark_releasing();
    assert!(
        bsc.relay_reverse_silence_to_msc(TEST_CELL, walsh_code)
            .is_err()
    );

    let mut event = test_access_event();
    event.traffic_walsh_code = Some(walsh_code);
    event.traffic_phy_valid = Some(true);
    event.traffic_fqi_valid = Some(true);
    event.traffic_voice_bits = Some(vec![0; 20]);
    event.traffic_voice_rate_bps = Some(1_800);
    bsc.handle_traffic_event(TEST_CELL, walsh_code, &event)
        .await;

    assert!(
        tokio::time::timeout(Duration::from_millis(30), msc_bearer.recv())
            .await
            .is_err(),
        "reverse media must stop after release begins"
    );
}

#[tokio::test]
async fn bad_reverse_local_event_cannot_bypass_fqi_gate() {
    let (mut bsc, _traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_EVRC_A).await;
    let bsc_bearer = Arc::new(cdma_ios::VoiceBearerManager::new(
        std::net::Ipv4Addr::LOCALHOST,
    ));
    let msc_bearer = cdma_ios::VoiceBearerManager::new(std::net::Ipv4Addr::LOCALHOST);
    let circuit_id = 0x1235;
    let bsc_local = bsc_bearer.open_circuit(circuit_id, None).await.unwrap();
    let msc_local = msc_bearer
        .open_circuit(circuit_id, Some(bsc_local))
        .await
        .unwrap();
    bsc_bearer.set_circuit_remote(circuit_id, msc_local);
    bsc_bearer
        .send_frame(&cdma_ios::VoiceBearerFrame {
            circuit_id,
            rate_bps: 1_200,
            payload: vec![0; 2],
        })
        .await
        .expect("prime bearer socket");
    msc_bearer.recv().await.expect("receive priming frame");
    bsc.config.msc_voice_bearer = Some(bsc_bearer);

    let session_id = Uuid::new_v4();
    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .expect("traffic channel should exist");
    tc.service_option = SERVICE_OPTION_EVRC_A;
    tc.voice_service_option = None;
    tc.voice_session_id = Some(session_id);
    tc.msc_circuit_id = Some(circuit_id);

    let mut event = test_access_event();
    event.traffic_walsh_code = Some(walsh_code);
    event.traffic_phy_valid = Some(false);
    event.traffic_fqi_valid = Some(false);
    event.traffic_voice_bits = Some(vec![1; 171]);
    event.traffic_voice_rate_bps = Some(9_600);
    bsc.handle_traffic_event(TEST_CELL, walsh_code, &event)
        .await;

    assert!(
        tokio::time::timeout(Duration::from_millis(30), msc_bearer.recv())
            .await
            .is_err(),
        "bad local event payload must not be sent to the MSC"
    );
}

#[tokio::test]
async fn valid_rc2_eighth_rate_frame_refreshes_reverse_activity() {
    let (mut bsc, _traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    let stale_at = Instant::now() - Duration::from_secs(31);
    bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .unwrap()
        .last_activity_at = stale_at;

    let mut event = test_access_event();
    event.message_id = MessageId::GeneralExtension;
    event.traffic_walsh_code = Some(walsh_code);
    event.is_traffic_phy_status = true;
    event.traffic_primary_rate_bps = Some(1_800);
    event.traffic_fqi_bits = Some(6);
    event.traffic_phy_valid = Some(true);
    event.traffic_fqi_valid = Some(true);
    event.traffic_tail_valid = Some(true);
    bsc.handle_traffic_event(TEST_CELL, walsh_code, &event)
        .await;

    assert!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .unwrap()
            .last_activity_at
            > stale_at,
        "CRC-valid RC2 eighth-rate traffic proves reverse-link liveness"
    );
}

#[tokio::test]
async fn valid_traffic_signaling_frame_refreshes_reverse_activity() {
    let (mut bsc, _traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    let stale_at = Instant::now() - Duration::from_secs(6);
    bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .unwrap()
        .last_activity_at = stale_at;

    let mut event = test_access_event();
    event.message_id = MessageId::PowerMeasurementReport;
    event.msg_type_name = "Power Measurement Report Message".to_string();
    event.traffic_walsh_code = Some(walsh_code);
    event.traffic_fqi_bits = Some(6);
    event.traffic_phy_valid = Some(true);
    event.traffic_fqi_valid = Some(true);
    event.traffic_tail_valid = Some(true);
    bsc.handle_traffic_event(TEST_CELL, walsh_code, &event)
        .await;

    assert!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .unwrap()
            .last_activity_at
            > stale_at,
        "one CRC-valid signaling message proves reverse-link liveness"
    );
}

#[tokio::test]
async fn invalid_rc2_and_tail_only_rc1_frames_do_not_refresh_reverse_activity() {
    let (mut bsc, _traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    let stale_at = Instant::now() - Duration::from_secs(31);
    bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .unwrap()
        .last_activity_at = stale_at;

    let mut event = test_access_event();
    event.message_id = MessageId::GeneralExtension;
    event.traffic_walsh_code = Some(walsh_code);
    event.is_traffic_phy_status = true;
    event.traffic_primary_rate_bps = Some(1_800);
    event.traffic_fqi_bits = Some(6);
    event.traffic_phy_valid = Some(false);
    event.traffic_fqi_valid = Some(false);
    event.traffic_tail_valid = Some(true);
    bsc.handle_traffic_event(TEST_CELL, walsh_code, &event)
        .await;

    event.traffic_primary_rate_bps = Some(1_200);
    event.traffic_fqi_bits = Some(0);
    event.traffic_phy_valid = Some(true);
    event.traffic_fqi_valid = Some(true);
    event.traffic_tail_valid = Some(true);
    bsc.handle_traffic_event(TEST_CELL, walsh_code, &event)
        .await;

    assert_eq!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .unwrap()
            .last_activity_at,
        stale_at,
        "bad RC2 frames and tail-only RC1 low-rate guesses cannot keep a dead link alive"
    );
}

#[tokio::test]
async fn forward_traffic_does_not_mask_stale_reverse_link() {
    let (mut bsc, _traffic_rx, _walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    let tc = bsc.mobiles[0].traffic_channel.as_mut().unwrap();
    tc.last_activity_at = Instant::now() - Duration::from_secs(31);
    tc.last_forward_enqueue_at = Some(Instant::now());

    let stale = bsc.mobiles.stale_traffic_channels(Duration::from_secs(30));

    assert_eq!(
        stale.len(),
        1,
        "continuous forward frames must not keep a channel whose reverse link is gone"
    );
}

#[tokio::test]
async fn stale_traffic_channel_sends_release_order_before_teardown() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    while traffic_rx.try_recv().is_ok() {}

    bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .unwrap()
        .last_activity_at = Instant::now() - Duration::from_secs(6);

    bsc.teardown_stale_traffic_channels(Duration::from_secs(5))
        .await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("F-TCH must remain allocated while awaiting the MS release response");
    assert!(matches!(tc.channel_state, ChannelState::Releasing { .. }));

    let mut saw_release = false;
    while let Ok(event) = traffic_rx.try_recv() {
        if event
            .order
            .is_some_and(|order| order.order == RELEASE_ORDER_CODE)
        {
            saw_release = true;
            break;
        }
    }
    assert!(saw_release, "stale F-TCH must receive a Release Order");

    bsc.inject_access_event(test_ms_release_order(walsh_code))
        .await;
    assert!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .is_some_and(TrafficChannelInfo::is_releasing),
        "MS Release Order must retain stale F-TCH resources through the guard"
    );

    complete_traffic_release_guard(&mut bsc, walsh_code).await;
    assert!(bsc.mobiles[0].traffic_channel.is_none());
}

#[tokio::test]
async fn ms_initiated_release_sends_responses_and_holds_radio_resources() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    while traffic_rx.try_recv().is_ok() {}

    let mut release = test_ms_release_order(walsh_code);
    release.ack_req = true;
    bsc.inject_access_event(release).await;

    let orders = std::iter::from_fn(|| traffic_rx.try_recv().ok())
        .filter_map(|event| event.order.map(|order| order.order))
        .collect::<Vec<_>>();
    assert!(
        orders.contains(&ACKNOWLEDGMENT_ORDER_CODE),
        "MS Release Order must be ACKed"
    );
    assert!(
        orders.contains(&RELEASE_ORDER_CODE),
        "MS-initiated release must receive a forward Release Order"
    );
    assert!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .is_some_and(TrafficChannelInfo::is_releasing),
        "traffic resources must remain allocated during the release guard"
    );

    bsc.poll_traffic_channel_lifecycle(Duration::from_secs(5))
        .await;
    assert!(
        bsc.mobiles[0].traffic_channel.is_some(),
        "traffic resources must not be removed before the release guard expires"
    );

    complete_traffic_release_guard(&mut bsc, walsh_code).await;
    assert!(bsc.mobiles[0].traffic_channel.is_none());
}

#[tokio::test]
async fn mt_voice_so15_counter_propose_releases_and_signals_failure() {
    let (client, endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(33, Arc::new(client)).await;
    bsc.mobiles[0].subscriber_id = Some(Uuid::new_v4());
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());

    let addr = bsc.mobiles[0].fwd_address.clone();
    let fake_call_id: u64 = 0xABCD_1234;
    let session_id = Uuid::new_v4();
    bsc.start_mt_voice_on_existing_traffic(
        &addr,
        3,
        session_id,
        VoiceLegRole::Callee,
        Some(fake_call_id),
    )
    .expect("MT voice add-on should be initiated");

    let sr_event = traffic_rx
        .try_recv()
        .expect("Service Request should be sent on F-TCH");
    let serv_req_seq = sr_event
        .service_request
        .expect("traffic event should carry Service Request params")
        .serv_req_seq;

    bsc.inject_access_event(test_service_response_counter_propose(
        walsh_code,
        serv_req_seq,
        15,
    ))
    .await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("TCH should still be present pending release");
    assert!(matches!(tc.channel_state, ChannelState::Releasing { .. }));
    assert!(tc.voice_service_option.is_none());
    assert!(tc.voice_session_id.is_none());
    assert_eq!(bsc.pending_a1_failure_after_release.len(), 1);

    // Pre-teardown: no AssignmentFailure must be on the wire yet
    // (CompleteLayer3Information from the fixture's Origination may have
    // already been emitted — that's fine, only AssignmentFailure is gated).
    for _ in 0..4 {
        match recv_a1_with_timeout(&endpoint).await {
            Some((cdma_ios::MessageType::AssignmentFailure, _)) => {
                panic!("AssignmentFailure must not be sent before TCH teardown")
            }
            Some(_) => continue,
            None => break,
        }
    }

    let mut saw_release = false;
    while let Ok(event) = traffic_rx.try_recv() {
        if let Some(order) = event.order {
            if order.order == RELEASE_ORDER_CODE {
                saw_release = true;
                break;
            }
        }
    }
    assert!(saw_release, "Release Order must be sent on F-TCH");

    bsc.inject_access_event(test_ms_release_order(walsh_code))
        .await;

    assert!(bsc.mobiles[0].traffic_channel.is_some());
    assert_eq!(bsc.pending_a1_failure_after_release.len(), 1);

    complete_traffic_release_guard(&mut bsc, walsh_code).await;

    assert!(bsc.mobiles[0].traffic_channel.is_none());
    assert!(bsc.pending_a1_failure_after_release.is_empty());

    let failure_call_id = drain_a1_until_assignment_failure(&endpoint)
        .await
        .expect("BSC must emit AssignmentFailure after teardown");
    assert_eq!(failure_call_id, fake_call_id);
}

#[tokio::test]
async fn mt_voice_reject_releases_and_signals_failure() {
    let (client, endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(33, Arc::new(client)).await;
    bsc.mobiles[0].subscriber_id = Some(Uuid::new_v4());
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());

    let addr = bsc.mobiles[0].fwd_address.clone();
    let fake_call_id: u64 = 0xDEAD_BEEF;
    let session_id = Uuid::new_v4();
    bsc.start_mt_voice_on_existing_traffic(
        &addr,
        3,
        session_id,
        VoiceLegRole::Callee,
        Some(fake_call_id),
    )
    .expect("MT voice add-on should be initiated");

    let sr_event = traffic_rx
        .try_recv()
        .expect("Service Request should be sent on F-TCH");
    let serv_req_seq = sr_event
        .service_request
        .expect("traffic event should carry Service Request params")
        .serv_req_seq;

    bsc.inject_access_event(test_service_response_reject(walsh_code, serv_req_seq))
        .await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("TCH should still be present pending release");
    assert!(matches!(tc.channel_state, ChannelState::Releasing { .. }));
    assert_eq!(bsc.pending_a1_failure_after_release.len(), 1);
    for _ in 0..4 {
        match recv_a1_with_timeout(&endpoint).await {
            Some((cdma_ios::MessageType::AssignmentFailure, _)) => {
                panic!("AssignmentFailure must not be sent before TCH teardown")
            }
            Some(_) => continue,
            None => break,
        }
    }

    let mut saw_release = false;
    while let Ok(event) = traffic_rx.try_recv() {
        if let Some(order) = event.order {
            if order.order == RELEASE_ORDER_CODE {
                saw_release = true;
                break;
            }
        }
    }
    assert!(saw_release, "Release Order must be sent on F-TCH");

    bsc.inject_access_event(test_ms_release_order(walsh_code))
        .await;

    assert!(bsc.mobiles[0].traffic_channel.is_some());
    assert_eq!(bsc.pending_a1_failure_after_release.len(), 1);

    complete_traffic_release_guard(&mut bsc, walsh_code).await;

    assert!(bsc.mobiles[0].traffic_channel.is_none());
    assert!(bsc.pending_a1_failure_after_release.is_empty());
    let failure_call_id = drain_a1_until_assignment_failure(&endpoint)
        .await
        .expect("BSC must emit AssignmentFailure after teardown");
    assert_eq!(failure_call_id, fake_call_id);
}

#[tokio::test]
async fn mt_callee_pre_answer_bearer_does_not_stop_handset_alerting() {
    let (mut bsc, _traffic_rx, walsh_code) = test_bsc_with_active_traffic_channel(3).await;
    let session_id = Uuid::new_v4();
    let circuit_id = 0x0123;

    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.voice_session_id = Some(session_id);
        tc.voice_leg_role = Some(VoiceLegRole::Callee);
        tc.msc_circuit_id = Some(circuit_id);
        tc.mark_voice_alerting(VoiceAlertMode::WaitForConnectOrder);
        assert!(tc.last_forward_enqueue_at.is_none());
    }

    bsc.handle_forward_bearer_frame(cdma_ios::VoiceBearerFrame {
        circuit_id,
        rate_bps: 9600,
        payload: vec![0xff; 22],
    });

    let tc = bsc.mobiles[0]
        .find_traffic_channel_by_walsh(walsh_code)
        .expect("traffic channel should still exist");
    assert!(matches!(
        tc.channel_state,
        ChannelState::VoiceAlerting {
            mode: VoiceAlertMode::WaitForConnectOrder,
            ..
        }
    ));
    assert!(
        tc.last_forward_enqueue_at.is_none(),
        "pre-answer bearer media must not enqueue tones-off or traffic"
    );
}

#[tokio::test]
async fn a_ringing_mobile_is_alerted_again_on_the_configured_interval() {
    let (mut bsc, mut traffic_rx, walsh_code) = test_bsc_with_active_traffic_channel(3).await;
    bsc.config.traffic_assignment.mt_alert_refresh_s = 1;
    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.voice_leg_role = Some(VoiceLegRole::Callee);
        tc.channel_state = ChannelState::VoiceAlerting {
            awim_sent_at: std::time::Instant::now() - Duration::from_secs(2),
            mode: VoiceAlertMode::WaitForConnectOrder,
        };
    }
    while traffic_rx.try_recv().is_ok() {}

    bsc.refresh_alerting_calls();

    let events = std::iter::from_fn(|| traffic_rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        events.iter().any(|event| event.alert_with_info.is_some()),
        "the alert should be sent again"
    );
    let tc = bsc.mobiles[0]
        .find_traffic_channel_by_walsh(walsh_code)
        .expect("traffic channel should still exist");
    assert!(matches!(
        tc.channel_state,
        ChannelState::VoiceAlerting { awim_sent_at, .. } if awim_sent_at.elapsed() < Duration::from_secs(1)
    ));

    bsc.refresh_alerting_calls();
    assert!(
        traffic_rx.try_recv().is_err(),
        "a mobile alerted within the interval is left alone"
    );
}

#[tokio::test]
async fn stale_traffic_teardown_does_not_close_reused_bearer_circuit() {
    let (mut bsc, _traffic_rx, walsh_code) = test_bsc_with_active_traffic_channel(3).await;
    let bearer = Arc::new(cdma_ios::VoiceBearerManager::new(
        std::net::Ipv4Addr::LOCALHOST,
    ));
    let circuit_id = 5;
    let stale_local_addr = bearer.open_circuit(circuit_id, None).await.unwrap();
    let current_local_addr = bearer.open_circuit(circuit_id, None).await.unwrap();

    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.msc_circuit_id = Some(circuit_id);
        tc.msc_bearer_local_addr = Some(stale_local_addr);
    }

    bsc.mobiles[0].remove_traffic_channel_by_walsh(walsh_code, Some(&bearer));

    assert!(!bearer.close_circuit_owned_by(circuit_id, stale_local_addr));
    assert!(bearer.close_circuit_owned_by(circuit_id, current_local_addr));
}

#[tokio::test]
async fn mt_callee_connected_bearer_frames_are_forwarded() {
    let (mut bsc, _traffic_rx, walsh_code) = test_bsc_with_active_traffic_channel(3).await;
    let session_id = Uuid::new_v4();
    let circuit_id = 0x0124;

    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.voice_session_id = Some(session_id);
        tc.voice_leg_role = Some(VoiceLegRole::Callee);
        tc.msc_circuit_id = Some(circuit_id);
        tc.mark_voice_connected(true);
        assert!(tc.last_forward_enqueue_at.is_none());
    }

    bsc.handle_forward_bearer_frame(cdma_ios::VoiceBearerFrame {
        circuit_id,
        rate_bps: 9600,
        payload: vec![0xff; 22],
    });

    let tc = bsc.mobiles[0]
        .find_traffic_channel_by_walsh(walsh_code)
        .expect("traffic channel should still exist");
    assert!(matches!(
        tc.channel_state,
        ChannelState::VoiceConnected { bridged: true }
    ));
    assert!(
        tc.last_forward_enqueue_at.is_some(),
        "connected bearer media should be forwarded after answer"
    );
}

#[tokio::test]
async fn forward_bearer_does_not_revive_releasing_channel() {
    let (mut bsc, mut traffic_rx, walsh_code) = test_bsc_with_active_traffic_channel(3).await;
    let circuit_id = 0x0125;

    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.msc_circuit_id = Some(circuit_id);
        tc.mark_voice_connected(true);
        tc.mark_releasing();
    }
    while traffic_rx.try_recv().is_ok() {}

    bsc.handle_forward_bearer_frame(cdma_ios::VoiceBearerFrame {
        circuit_id,
        rate_bps: 9600,
        payload: vec![0xff; 22],
    });

    let tc = bsc.mobiles[0]
        .find_traffic_channel_by_walsh(walsh_code)
        .expect("traffic channel should remain pending release completion");
    assert!(matches!(tc.channel_state, ChannelState::Releasing { .. }));
    assert!(
        traffic_rx.try_recv().is_err(),
        "bearer media must not be queued after release begins"
    );
}

#[tokio::test]
async fn legacy_service_option_negotiation_sends_one_accept_order_after_bs_ack() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_EVRC_A).await;
    while traffic_rx.try_recv().is_ok() {}

    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.service_negotiation_mode = ServiceNegotiationMode::ServiceOptionNegotiation;
        tc.origination_service_option = Some(SERVICE_OPTION_EVRC_A);
        tc.service_option = SERVICE_OPTION_EVRC_A;
        tc.mark_waiting_ms_ack();
    }

    bsc.advance_waiting_ms_ack(TEST_CELL, walsh_code, 0, "Power Measurement Report Message")
        .await;

    let event = traffic_rx
        .recv()
        .await
        .expect("Service Option Response Order should emit a traffic event");
    let order = event
        .order
        .as_ref()
        .expect("traffic event should carry an Order Message");
    assert_eq!(order.order, 0b010100);
    assert_eq!(order.ordq, 0);
    assert_eq!(
        order
            .forward_detail()
            .expect("Service Option Response Order should parse"),
        lac::paging_messages::ForwardOrderDetail::ServiceOptionResponse {
            service_option: SERVICE_OPTION_EVRC_A
        }
    );
    assert_eq!(event.mcsb.ack_seq, 0);
    assert!(event.mcsb.ack_req);
    assert_eq!(
        bsc.mobiles[0]
            .find_traffic_channel_by_walsh(walsh_code)
            .expect("traffic channel should exist")
            .state_label(),
        "Active"
    );
    assert!(
        traffic_rx.try_recv().is_err(),
        "legacy SO acceptance should emit exactly one Service Option Response Order"
    );
}

async fn bsc_with_assigned_voice_channel() -> (Bsc, broadcast::Receiver<TrafficEvent>, u8) {
    use std::sync::Arc;
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let (traffic_tx, traffic_rx) = broadcast::channel(32);

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: Some(traffic_tx),
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut registration = test_access_event();
    registration.message_id = MessageId::Registration;
    registration.msg_type_name = "Registration Message".to_string();
    registration.msg_seq = Some(2);
    registration.ack_req = true;
    registration.esn = Some(0x1234_5678);
    registration.imsi_m_s1 = Some(0x0091_989e);
    registration.imsi_m_s2 = Some(0x0326);
    registration.imsi_class = Some(0);
    registration.imsi_mcc = Some(310);
    registration.imsi_11_12 = Some(99);
    registration.mob_p_rev = Some(6);
    registration.slot_cycle_index = Some(2);
    registration.scm = Some(0x2a);
    registration.for_supported_rcs = vec![1, 2, 3, 4, 5];
    registration.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(registration).await;
    let addr = bsc.mobiles[0].fwd_address.clone();
    bsc.allocate_voice_channel_for_mobile(&addr, 3, None, 1, 2, None, None, None, None, None)
        .await
        .expect("voice traffic channel should be assigned");

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned")
        .walsh_code;
    assert!(matches!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .unwrap()
            .channel_state,
        ChannelState::Assigned { .. }
    ));
    (bsc, traffic_rx, walsh_code)
}

#[tokio::test]
async fn assigned_channel_preamble_sends_bs_ack_even_if_mobile_state_drifted() {
    let (mut bsc, mut traffic_rx, walsh_code) = bsc_with_assigned_voice_channel().await;
    bsc.mobiles[0].set_state(MsState::Registered);

    let mut preamble = test_access_event();
    preamble.message_id = MessageId::GeneralExtension;
    preamble.msg_type_name = "Preamble".to_string();
    preamble.traffic_walsh_code = Some(walsh_code);
    preamble.is_preamble_only = true;

    bsc.inject_access_event(preamble).await;

    assert!(matches!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .unwrap()
            .channel_state,
        ChannelState::WaitingMsAck { .. }
    ));

    let ack_event = traffic_rx
        .try_recv()
        .expect("reverse preamble should send BS Ack on F-TCH");
    assert_eq!(ack_event.mcsb.message_id, MessageId::Order);
    assert_eq!(ack_event.mcsb.ack_seq, DEFAULT_TRAFFIC_ACK_SEQ);
    assert!(ack_event.mcsb.ack_req);
}

#[tokio::test]
async fn clear_command_before_acquisition_releases_once_the_mobile_arrives() {
    const CALL_ID: u64 = 4242;
    const RELEASE_ORDER: u8 = 0b010101;
    let (mut bsc, mut traffic_rx, walsh_code) = bsc_with_assigned_voice_channel().await;
    bsc.mobiles
        .update_tc(TEST_CELL, walsh_code, |_, tc| tc.a1_call_id = Some(CALL_ID));
    bsc.handle_a1_clear_command(
        Some(CALL_ID),
        cdma_ios::ClearCommandMessage {
            cause: cdma_ios::Cause(0x16),
            cause_layer3: None,
        },
    );
    assert!(
        traffic_rx.try_recv().is_err(),
        "no Release Order before the mobile reaches the channel"
    );
    assert!(bsc.mobiles[0].traffic_channel().unwrap().is_assigned());

    let mut preamble = test_access_event();
    preamble.message_id = MessageId::GeneralExtension;
    preamble.msg_type_name = "Preamble".to_string();
    preamble.traffic_walsh_code = Some(walsh_code);
    preamble.is_preamble_only = true;
    bsc.inject_access_event(preamble).await;

    let release = traffic_rx
        .try_recv()
        .expect("preamble should release the cleared call");
    assert_eq!(release.mcsb.message_id, MessageId::Order);
    assert_eq!(release.order.as_ref().map(|o| o.order), Some(RELEASE_ORDER));
    assert!(bsc.mobiles[0].traffic_channel().unwrap().is_releasing());
}

#[tokio::test]
async fn sms_goes_on_the_traffic_channel_even_if_mobile_state_drifted() {
    let (mut bsc, mut traffic_rx, walsh_code) = bsc_with_assigned_voice_channel().await;
    let mut preamble = test_access_event();
    preamble.message_id = MessageId::GeneralExtension;
    preamble.msg_type_name = "Preamble".to_string();
    preamble.traffic_walsh_code = Some(walsh_code);
    preamble.is_preamble_only = true;
    bsc.inject_access_event(preamble).await;
    while traffic_rx.try_recv().is_ok() {}
    bsc.mobiles[0].set_state(MsState::Paged);

    bsc.inject_sms_request(SmsRequest {
        originating_number: "5551234".to_string(),
        text: "during a call".to_string(),
        target_address: Some("ESN:0x12345678".to_string()),
        target_subscriber_id: None,
        timeout_ms: Some(60_000),
        destination_number: None,
        sms_id: None,
        delivery_attempt_id: None,
        a1_tag: None,
        raw_payload: None,
    });

    assert!(
        !bsc.paging.has_pending_page(),
        "the mobile must not be paged"
    );
    let burst = traffic_rx
        .try_recv()
        .expect("SMS should be sent on the traffic channel");
    assert_eq!(burst.mcsb.message_id, MessageId::DataBurst);
}

#[tokio::test]
async fn registration_marks_mobile_active_for_idle_eviction() {
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config.mobile_idle_timeout_s = 1;

    bsc.inject_access_event(test_registration_event_with_esn(0x1234_5678, 3))
        .await;

    assert_eq!(bsc.mobiles.tracked_count(), 1);
    assert!(
        bsc.mobiles[0].last_access_activity.is_some(),
        "registration should stamp mobile activity"
    );
    assert_eq!(
        bsc.evict_idle_mobiles(),
        0,
        "fresh registration must survive the next eviction tick"
    );
    assert_eq!(bsc.mobiles.tracked_count(), 1);
}

#[tokio::test]
async fn explicit_registration_removes_prior_traffic_channel() {
    let (mut bsc, _traffic_rx, _walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;

    bsc.inject_access_event(test_registration_event_with_esn(0x1234_5678, 3))
        .await;

    assert!(bsc.mobiles[0].traffic_channel().is_none());
    assert_eq!(bsc.mobiles[0].state, MsState::Registered);
}

#[tokio::test]
async fn access_reject_of_ecam_removes_pending_traffic_channel() {
    const MESSAGE_FIELD_OUT_OF_RANGE_ORDQ: u8 = 0x04;
    const LAYER_3_PDU_TYPE: u8 = 0b00;

    let (mut bsc, _traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    bsc.mobiles[0].set_state(MsState::TrafficAssigning);
    bsc.mobiles[0]
        .find_traffic_channel_by_walsh_mut(walsh_code)
        .expect("traffic channel should exist")
        .channel_state = ChannelState::Assigned {
        assigned_at: Instant::now(),
    };

    let mut reject = test_registration_event_with_esn(0x1234_5678, 6);
    reject.message_id = MessageId::Order;
    reject.msg_type_name = "Order Message".to_string();
    reject.order_code = Some(traffic_signaling::reverse_order_code::MOBILE_STATION_REJECT);
    let rejected_type = MessageId::ExtChannelAssignment
        .wire_type(WireChannel::ForwardCommon)
        .expect("Extended Channel Assignment has a forward common-channel type");
    reject.decoded_l3 = Some(AccessMessage::Order(cdma_common::access::OrderMessage {
        header: AccessMessageHeader {
            pd: 1,
            message_id: MessageId::Order,
        },
        order: traffic_signaling::reverse_order_code::MOBILE_STATION_REJECT,
        add_record_len: 3,
        order_specific: vec![
            MESSAGE_FIELD_OUT_OF_RANGE_ORDQ,
            rejected_type,
            LAYER_3_PDU_TYPE,
        ],
        remaining_bits: 0,
    }));

    bsc.inject_access_event(reject).await;

    assert!(bsc.mobiles[0].traffic_channel().is_none());
    assert_eq!(bsc.mobiles[0].state, MsState::Registered);
}

#[tokio::test]
async fn outgoing_call_preserves_handset_voice_privacy_request() {
    for requested in [false, true] {
        let (client, endpoint) = crate::a1_edge::InProcessMscClient::pair(32);
        let (mut bsc, _traffic_rx, _walsh) = test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_EVRC_A,
            Arc::new(client),
        )
        .await;
        let address = bsc.mobiles[0].fwd_address.clone();
        let mut event = test_registration_event_with_esn(0x1234_5678, 4);
        event.message_id = MessageId::Origination;
        event.decoded_l3 = Some(test_origination_l3(SERVICE_OPTION_EVRC_A, 0));
        let Some(AccessMessage::Origination(origination)) = event.decoded_l3.as_mut() else {
            panic!("expected origination");
        };
        origination.pm = requested;
        let call_id = bsc
            .send_complete_layer3_for_origination(
                &address,
                &event,
                SERVICE_OPTION_EVRC_A,
                Some("2222"),
                PendingA1AssignmentKind::Voice {
                    session_id: uuid::Uuid::new_v4(),
                    leg_role: VoiceLegRole::Caller,
                    renegotiate_from_so: None,
                },
            )
            .await
            .expect("origination should be forwarded");
        let outbound = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let message = endpoint.recv_from_bsc().await.expect("A1 endpoint open");
                if message.call_id() == Some(call_id) {
                    break message;
                }
            }
        })
        .await
        .expect("outgoing call should reach MSC");
        let envelope = outbound.decode().expect("decode A1 envelope");
        let message = cdma_ios::CompleteLayer3InformationMessage::decode(&envelope.payload)
            .expect("decode Complete Layer 3 Information");
        let request = message
            .layer3_information
            .decode_cm_service_request()
            .expect("decode CM Service Request");
        assert_eq!(request.voice_privacy_request, requested);
    }
}

#[tokio::test]
async fn first_origination_does_not_send_a_separate_registration() {
    let (client, endpoint) = crate::a1_edge::InProcessMscClient::pair(32);
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config.msc_client = Arc::new(client);
    bsc.a1.msc_client = bsc.config.msc_client.clone();
    let mut origination = test_registration_event_with_esn(0x1234_5678, 4);
    origination.message_id = MessageId::Origination;
    origination.decoded_l3 = Some(test_origination_l3(SERVICE_OPTION_QCELP13, 1));
    bsc.inject_access_event(origination).await;
    let message =
        next_a1_from_bsc(&endpoint, cdma_ios::MessageType::CompleteLayer3Information).await;
    assert!(message.call_id().is_some());
    let cli3 =
        cdma_ios::CompleteLayer3InformationMessage::decode(&message.decode().unwrap().payload)
            .unwrap();
    assert!(cli3.layer3_information.decode_cm_service_request().is_ok());
    assert!(
        tokio::time::timeout(Duration::from_millis(10), endpoint.recv_from_bsc())
            .await
            .is_err()
    );
    assert_eq!(
        bsc.mobiles[0].registration_status,
        super::mobiles::RegistrationStatus::Unregistered
    );
}

#[tokio::test]
async fn implicit_origination_marks_mobile_active_for_idle_eviction() {
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config.mobile_idle_timeout_s = 1;

    let mut origination = test_registration_event_with_esn(0x1234_5678, 4);
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();

    bsc.inject_access_event(origination).await;

    assert_eq!(bsc.mobiles.tracked_count(), 1);
    assert!(
        bsc.mobiles[0].last_activity.is_some(),
        "implicit registration should stamp mobile activity"
    );
    assert_eq!(
        bsc.evict_idle_mobiles(),
        0,
        "fresh implicit registration must survive the next eviction tick"
    );
    assert_eq!(bsc.mobiles.tracked_count(), 1);
}

#[tokio::test]
async fn access_order_refreshes_registered_mobile_activity() {
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config.mobile_idle_timeout_s = 10;

    bsc.inject_access_event(test_registration_event_with_esn(0x1234_5678, 3))
        .await;
    let stale_activity = Instant::now() - Duration::from_secs(20);
    bsc.mobiles[0].last_activity = Some(stale_activity);

    let mut order = test_registration_event_with_esn(0x1234_5678, 4);
    order.message_id = MessageId::Order;
    order.msg_type_name = "Order Message".to_string();
    bsc.inject_access_event(order).await;

    let refreshed = bsc.mobiles[0]
        .last_activity
        .expect("order should refresh mobile activity");
    assert!(
        refreshed > stale_activity,
        "access-channel activity should refresh stale mobile activity"
    );
    assert_eq!(
        bsc.evict_idle_mobiles(),
        0,
        "recent access activity must keep the mobile registered"
    );
    assert_eq!(bsc.mobiles.tracked_count(), 1);
}

#[tokio::test]
async fn ms_ack_order_gets_bsc_bs_ack_response() {
    let bts_client = Arc::new(CapturingBtsClient::default());
    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut order = test_registration_event_with_esn(0x1234_5678, 5);
    order.message_id = MessageId::Order;
    order.msg_type_name = "Order Message".to_string();
    order.order_code = Some(0b010000);
    order.ack_req = true;
    order.valid_ack = true;
    order.ack_seq = Some(2);

    bsc.inject_access_event(order).await;

    let messages = bts_client.pch_messages.lock();
    assert_eq!(
        messages.len(),
        1,
        "MS Ack Order should produce one BSC-originated BS Ack Order"
    );
    let aim = messages[0]
        .air_interface_message
        .as_ref()
        .expect("BS Ack should carry an air-interface message");
    assert_eq!(aim.message_type, 0x07);
    assert_eq!(aim.message, vec![0x40, 0x00]);
    assert!(messages[0].layer2_ack_request_results.is_none());
    assert!(messages[0].abis_ack_notify.is_none());
}

#[test]
fn paging_slot_cycle_index_is_capped_to_bs_maximum() {
    let bsc = test_bsc_with_max_slot_cycle_index(0);
    assert_eq!(bsc.effective_slot_cycle_index(None, 2), 0);

    let bsc = test_bsc_with_max_slot_cycle_index(3);
    assert_eq!(bsc.effective_slot_cycle_index(None, 2), 2);
    assert_eq!(bsc.effective_slot_cycle_index(None, 5), 3);
}

#[test]
fn assigned_paging_slot_chip_uses_capped_slot_cycle_index() {
    let bsc = test_bsc_with_max_slot_cycle_index(0);
    let chip_rate_hz = 1_228_800u64;
    let search_from = 1_792_422_000_000_000u64;
    let pgslot = 1769u16;

    let expected =
        cdma_common::paging::next_assigned_slot_chip(search_from, pgslot, 0, chip_rate_hz);
    let actual = bsc.assigned_paging_slot_chip(None, search_from, pgslot, 2, chip_rate_hz);

    assert_eq!(actual, expected);
}

#[derive(Clone)]
struct FakeSmscRepository {
    submissions: Arc<Mutex<HashMap<Uuid, SmsSubmission>>>,
    attempts: Arc<Mutex<HashMap<Uuid, SmsDeliveryAttempt>>>,
}

impl FakeSmscRepository {
    fn new(submissions: Vec<SmsSubmission>, attempts: Vec<SmsDeliveryAttempt>) -> Self {
        Self {
            submissions: Arc::new(Mutex::new(
                submissions.into_iter().map(|s| (s.sms_id, s)).collect(),
            )),
            attempts: Arc::new(Mutex::new(
                attempts
                    .into_iter()
                    .map(|a| (a.sms_delivery_attempt_id, a))
                    .collect(),
            )),
        }
    }

    fn submission(&self, sms_id: Uuid) -> SmsSubmission {
        self.submissions.lock().get(&sms_id).unwrap().clone()
    }

    fn attempt(&self, attempt_id: Uuid) -> SmsDeliveryAttempt {
        self.attempts.lock().get(&attempt_id).unwrap().clone()
    }

    fn set_state(&self, sms_id: Uuid, state: SmsState) {
        self.submissions.lock().get_mut(&sms_id).unwrap().state = state;
    }
}

#[tonic::async_trait]
impl SmscRepository for FakeSmscRepository {
    async fn create_submission(
        &self,
        originating_number: &str,
        destination: cdma_smsc::model::SmsDestination,
        text: &str,
        originating_subscriber_id: Option<Uuid>,
        destination_subscriber_id: Option<Uuid>,
        options: cdma_smsc::repository::CreateSubmissionOptions<'_>,
    ) -> Result<SmsSubmission, String> {
        let (dest_number, dest_esn, dest_imsi) = match destination {
            cdma_smsc::model::SmsDestination::PhoneNumber(n) => (Some(n), None, None),
            cdma_smsc::model::SmsDestination::Esn(esn) => (None, Some(esn), None),
            cdma_smsc::model::SmsDestination::Imsi(imsi) => (None, None, Some(imsi)),
        };
        let now = chrono::Utc::now();
        let submission = SmsSubmission {
            sms_id: Uuid::new_v4(),
            originating_number: originating_number.to_string(),
            destination_number: dest_number,
            destination_esn: dest_esn,
            destination_imsi: dest_imsi,
            originating_subscriber_id,
            destination_subscriber_id,
            text: text.to_string(),

            state: SmsState::Accepted,
            failure_reason: None,
            created_at: now,
            updated_at: now,
            teleservice_id: options.teleservice_id,
            raw_user_data: options.raw_user_data.map(<[u8]>::to_vec),
            from_interconnect: false,
            message_idempotency_key: None,
            metadata: Default::default(),
        };
        self.submissions
            .lock()
            .insert(submission.sms_id, submission.clone());
        Ok(submission)
    }

    async fn create_or_get_recent_mo_submission(
        &self,
        originating_number: &str,
        destination_number: &str,
        text: &str,
        originating_subscriber_id: Option<Uuid>,
        destination_subscriber_id: Option<Uuid>,
        _fingerprint: &MoSmsFingerprint,
        _options: cdma_smsc::repository::CreateSubmissionOptions<'_>,
    ) -> Result<(SmsSubmission, bool), String> {
        let cutoff = chrono::Utc::now() - chrono::Duration::minutes(10);
        if let Some(existing) = self
            .submissions
            .lock()
            .values()
            .filter(|sub| {
                sub.originating_number == originating_number
                    && sub.destination_number.as_deref() == Some(destination_number)
                    && sub.originating_subscriber_id == originating_subscriber_id
                    && sub.text == text
                    && sub.created_at >= cutoff
            })
            .max_by_key(|sub| sub.created_at)
            .cloned()
        {
            return Ok((existing, false));
        }

        let now = chrono::Utc::now();
        let submission = SmsSubmission {
            sms_id: Uuid::new_v4(),
            originating_number: originating_number.to_string(),
            destination_number: Some(destination_number.to_string()),
            destination_esn: None,
            destination_imsi: None,
            originating_subscriber_id,
            destination_subscriber_id,
            text: text.to_string(),
            state: SmsState::Accepted,
            failure_reason: None,
            created_at: now,
            updated_at: now,
            teleservice_id: None,
            raw_user_data: None,
            from_interconnect: false,
            message_idempotency_key: None,
            metadata: Default::default(),
        };
        self.submissions
            .lock()
            .insert(submission.sms_id, submission.clone());
        Ok((submission, true))
    }

    async fn update_submission_state(
        &self,
        sms_id: Uuid,
        state: SmsState,
        failure_reason: Option<String>,
    ) -> Result<SmsSubmission, String> {
        let mut submissions = self.submissions.lock();
        let submission = submissions
            .get_mut(&sms_id)
            .ok_or_else(|| format!("submission {} not found", sms_id))?;
        submission.state = state;
        submission.failure_reason = failure_reason;
        submission.updated_at = chrono::Utc::now();
        Ok(submission.clone())
    }

    async fn get_submission(&self, sms_id: Uuid) -> Result<Option<SmsSubmission>, String> {
        Ok(self.submissions.lock().get(&sms_id).cloned())
    }

    async fn list_submissions(
        &self,
        limit: u32,
        offset: u32,
        destination_number: Option<&str>,
        destination_esn: Option<u32>,
        destination_imsi: Option<&str>,
        state: Option<&str>,
        originating_number: Option<&str>,
    ) -> Result<(Vec<SmsSubmission>, u32), String> {
        let mut submissions: Vec<_> = self
            .submissions
            .lock()
            .values()
            .filter(|sub| {
                destination_number.is_none_or(|dn| sub.destination_number.as_deref() == Some(dn))
                    && destination_esn.is_none_or(|esn| sub.destination_esn == Some(esn))
                    && destination_imsi
                        .is_none_or(|imsi| sub.destination_imsi.as_deref() == Some(imsi))
                    && state.is_none_or(|st| sub.state.as_str() == st)
                    && originating_number.is_none_or(|on| sub.originating_number == on)
            })
            .cloned()
            .collect();
        submissions.sort_by_key(|sub| std::cmp::Reverse(sub.created_at));
        let total = submissions.len() as u32;
        let start = offset as usize;
        let end = (start + limit as usize).min(submissions.len());
        let page = if start < submissions.len() {
            submissions[start..end].to_vec()
        } else {
            Vec::new()
        };
        Ok((page, total))
    }

    async fn create_delivery_attempt(
        &self,
        sms_id: Uuid,
        target_subscriber_id: Option<Uuid>,
    ) -> Result<SmsDeliveryAttempt, String> {
        let attempt_number = self
            .attempts
            .lock()
            .values()
            .filter(|a| a.sms_id == sms_id)
            .count() as u32
            + 1;
        let now = chrono::Utc::now();
        let attempt = SmsDeliveryAttempt {
            sms_delivery_attempt_id: Uuid::new_v4(),
            sms_id,
            attempt_number,
            state: DeliveryAttemptState::Queued,
            target_subscriber_id,
            failure_reason: None,
            requested_at: now,
            completed_at: None,
            created_at: now,
            updated_at: now,
        };
        self.attempts
            .lock()
            .insert(attempt.sms_delivery_attempt_id, attempt.clone());
        Ok(attempt)
    }

    async fn update_delivery_attempt_state(
        &self,
        attempt_id: Uuid,
        state: DeliveryAttemptState,
        failure_reason: Option<String>,
    ) -> Result<SmsDeliveryAttempt, String> {
        let mut attempts = self.attempts.lock();
        let attempt = attempts
            .get_mut(&attempt_id)
            .ok_or_else(|| format!("attempt {} not found", attempt_id))?;
        attempt.state = state;
        attempt.failure_reason = failure_reason;
        attempt.updated_at = chrono::Utc::now();
        Ok(attempt.clone())
    }

    async fn get_delivery_attempts(&self, sms_id: Uuid) -> Result<Vec<SmsDeliveryAttempt>, String> {
        Ok(self
            .attempts
            .lock()
            .values()
            .filter(|attempt| attempt.sms_id == sms_id)
            .cloned()
            .collect())
    }

    async fn update_destination_subscriber(
        &self,
        sms_id: Uuid,
        destination_subscriber_id: Uuid,
    ) -> Result<(), String> {
        let mut submissions = self.submissions.lock();
        let submission = submissions
            .get_mut(&sms_id)
            .ok_or_else(|| format!("submission {} not found", sms_id))?;
        submission.destination_subscriber_id = Some(destination_subscriber_id);
        submission.updated_at = chrono::Utc::now();
        Ok(())
    }
}

#[derive(Clone)]
struct FakeHlrRepository {
    subscriber: Subscriber,
    binding: RegistrationBinding,
    mobile_seen_result: cdma_hlr::MobileSeenUpsert,
    required_meid: Option<String>,
    fail_identity_lookup: bool,
    binding_writes: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeHlrRepository {
    fn resolved(&self) -> cdma_hlr::model::ResolvedSubscriber {
        cdma_hlr::model::ResolvedSubscriber {
            subscriber: self.subscriber.clone(),
            identities: Vec::new(),
            primary_identity: None,
            binding: Some(self.binding.clone()),
        }
    }
}

#[tonic::async_trait]
impl HlrRepository for FakeHlrRepository {
    async fn upsert_subscriber(
        &self,
        _phone_number: &str,
        _display_name: &str,
        _status: &str,
        _number_type: cdma_hlr::model::NumberType,
        _number_plan: cdma_hlr::model::NumberPlan,
    ) -> Result<Subscriber, String> {
        Ok(self.subscriber.clone())
    }

    async fn get_subscriber_by_phone_number(
        &self,
        phone_number: &str,
    ) -> Result<Option<cdma_hlr::model::ResolvedSubscriber>, String> {
        Ok((self.subscriber.phone_number == phone_number).then(|| self.resolved()))
    }

    async fn get_subscriber_by_id(
        &self,
        subscriber_id: Uuid,
    ) -> Result<Option<cdma_hlr::model::ResolvedSubscriber>, String> {
        Ok((self.subscriber.subscriber_id == subscriber_id).then(|| self.resolved()))
    }

    async fn update_subscriber(
        &self,
        _subscriber_id: Uuid,
        _phone_number: &str,
        _display_name: &str,
        _status: &str,
        _number_type: cdma_hlr::model::NumberType,
        _number_plan: cdma_hlr::model::NumberPlan,
    ) -> Result<Option<Subscriber>, String> {
        Ok(Some(self.subscriber.clone()))
    }

    async fn list_subscribers(
        &self,
        _limit: u32,
        _offset: u32,
    ) -> Result<(Vec<Subscriber>, u32), String> {
        Ok((vec![self.subscriber.clone()], 1))
    }

    async fn delete_subscriber(&self, _subscriber_id: Uuid) -> Result<bool, String> {
        Ok(false)
    }

    async fn upsert_identity(
        &self,
        _subscriber_id: Uuid,
        _imsi: Option<&str>,
        _esn: Option<u32>,
        _meid: Option<&str>,
    ) -> Result<SubscriberIdentity, String> {
        Err("not implemented in test".to_string())
    }

    async fn replace_primary_identity(
        &self,
        _subscriber_id: Uuid,
        _imsi: Option<&str>,
        _esn: Option<u32>,
        _meid: Option<&str>,
    ) -> Result<SubscriberIdentity, String> {
        Err("not implemented in test".to_string())
    }

    async fn get_identities_for_subscriber(
        &self,
        _subscriber_id: Uuid,
    ) -> Result<Vec<SubscriberIdentity>, String> {
        Ok(Vec::new())
    }

    async fn resolve_by_identity(
        &self,
        identity: &cdma_hlr::model::MobileIdentityKey,
    ) -> Result<Option<cdma_hlr::model::ResolvedSubscriber>, String> {
        if self.fail_identity_lookup {
            return Err("HLR unavailable".to_string());
        }
        if let Some(required) = &self.required_meid {
            match identity {
                cdma_hlr::model::MobileIdentityKey::ImsiEsnMeid { meid, .. }
                | cdma_hlr::model::MobileIdentityKey::ImsiMeid { meid, .. }
                    if meid.eq_ignore_ascii_case(required) => {}
                _ => return Ok(None),
            }
        }
        Ok(Some(self.resolved()))
    }

    async fn resolve_by_hardware_identity(
        &self,
        _esn: Option<u32>,
        _meid: Option<&str>,
    ) -> Result<
        Option<cdma_hlr::model::ResolvedSubscriber>,
        cdma_hlr::repository::HardwareLookupError,
    > {
        Ok(Some(self.resolved()))
    }

    async fn upsert_registration_binding(
        &self,
        binding: RegistrationBinding,
    ) -> Result<RegistrationBinding, String> {
        self.binding_writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(binding)
    }

    async fn get_registration_binding(
        &self,
        subscriber_id: Uuid,
    ) -> Result<Option<RegistrationBinding>, String> {
        Ok((self.binding.subscriber_id == subscriber_id).then_some(self.binding.clone()))
    }

    async fn upsert_mobile_seen(
        &self,
        _identity: &cdma_hlr::model::MobileIdentityKey,
        _mob_p_rev: Option<u8>,
    ) -> Result<cdma_hlr::MobileSeenUpsert, String> {
        Ok(self.mobile_seen_result.clone())
    }

    async fn set_ringtone(
        &self,
        _: Uuid,
        _: Vec<u8>,
        _: &str,
    ) -> Result<cdma_hlr::model::SetRingtoneOutcome, String> {
        Ok(cdma_hlr::model::SetRingtoneOutcome {
            codecs: vec![],
            duration_ms: 0,
        })
    }
    async fn clear_ringtone(&self, _: Uuid) -> Result<(), String> {
        Ok(())
    }
    async fn get_ringtone_codec(
        &self,
        _: Uuid,
        _: &str,
    ) -> Result<Option<cdma_hlr::model::SubscriberRingtoneCodecBlob>, String> {
        Ok(None)
    }
    async fn list_prls(
        &self,
        _: u32,
        _: u32,
        _: cdma_hlr::model::PrlListFilter,
    ) -> Result<(Vec<cdma_hlr::model::Prl>, u32), String> {
        Ok((vec![], 0))
    }
    async fn get_prl(&self, _: Uuid) -> Result<Option<cdma_hlr::model::Prl>, String> {
        Ok(None)
    }
    async fn get_default_prl(&self) -> Result<Option<cdma_hlr::model::Prl>, String> {
        Ok(None)
    }
    async fn create_prl(
        &self,
        _: &str,
        _: &[u8],
        _: i32,
        _: i16,
        _: &str,
    ) -> Result<cdma_hlr::model::Prl, String> {
        unimplemented!()
    }
    async fn update_prl(
        &self,
        _: Uuid,
        _: Option<&str>,
        _: Option<&[u8]>,
        _: Option<(i32, i16)>,
        _: Option<&str>,
    ) -> Result<cdma_hlr::model::Prl, String> {
        unimplemented!()
    }
    async fn soft_delete_prl(
        &self,
        _: Uuid,
    ) -> Result<Result<(), cdma_hlr::model::PrlDeleteBlocked>, String> {
        Ok(Ok(()))
    }
    async fn set_default_prl(&self, _: Uuid) -> Result<(), String> {
        Ok(())
    }
    async fn set_subscriber_prl_override(&self, _: Uuid, _: Option<Uuid>) -> Result<(), String> {
        Ok(())
    }
    async fn set_subscriber_spc(&self, _: Uuid, _: Option<String>) -> Result<(), String> {
        Ok(())
    }
    async fn set_subscriber_firstchp_override(
        &self,
        _: Uuid,
        _: Option<u16>,
    ) -> Result<(), String> {
        Ok(())
    }
    async fn save_otasp_session(&self, _: &cdma_hlr::model::OtaspSessionRow) -> Result<(), String> {
        Ok(())
    }
    async fn list_otasp_sessions(
        &self,
        _: cdma_hlr::model::OtaspSessionFilter,
        _: u32,
        _: u32,
    ) -> Result<(Vec<cdma_hlr::model::OtaspSessionRow>, u32), String> {
        Ok((Vec::new(), 0))
    }
    async fn get_otasp_session(
        &self,
        _: Uuid,
    ) -> Result<Option<cdma_hlr::model::OtaspSessionRow>, String> {
        Ok(None)
    }
}

fn test_sms_submission(sms_id: Uuid, state: SmsState, destination_number: &str) -> SmsSubmission {
    let now = chrono::Utc::now();
    SmsSubmission {
        sms_id,
        originating_number: "5551234".to_string(),
        destination_number: Some(destination_number.to_string()),
        destination_esn: None,
        destination_imsi: None,
        originating_subscriber_id: None,
        destination_subscriber_id: None,
        text: "pending sms".to_string(),

        state,
        failure_reason: None,
        created_at: now,
        updated_at: now,
        teleservice_id: None,
        raw_user_data: None,
        from_interconnect: false,
        message_idempotency_key: None,
        metadata: Default::default(),
    }
}

fn test_sms_submission_for_esn(
    sms_id: Uuid,
    state: SmsState,
    destination_esn: u32,
) -> SmsSubmission {
    let now = chrono::Utc::now();
    SmsSubmission {
        sms_id,
        originating_number: "5551234".to_string(),
        destination_number: None,
        destination_esn: Some(destination_esn),
        destination_imsi: None,
        originating_subscriber_id: None,
        destination_subscriber_id: None,
        text: "pending sms".to_string(),

        state,
        failure_reason: None,
        created_at: now,
        updated_at: now,
        teleservice_id: None,
        raw_user_data: None,
        from_interconnect: false,
        message_idempotency_key: None,
        metadata: Default::default(),
    }
}

fn test_sms_attempt(
    attempt_id: Uuid,
    sms_id: Uuid,
    target_subscriber_id: Uuid,
) -> SmsDeliveryAttempt {
    let now = chrono::Utc::now();
    SmsDeliveryAttempt {
        sms_delivery_attempt_id: attempt_id,
        sms_id,
        attempt_number: 1,
        state: DeliveryAttemptState::Paging,
        target_subscriber_id: Some(target_subscriber_id),
        failure_reason: None,
        requested_at: now,
        completed_at: None,
        created_at: now,
        updated_at: now,
    }
}

fn test_bsc_with_smsc(_repo: Arc<FakeSmscRepository>) -> Bsc {
    Bsc::new(Config {
        bts: test_registry(OverheadParameters::default(), Some(idle_test_bts_client())),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        msc_voice_bearer: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
    })
}

#[test]
fn dtmf_digits_decode_correctly() {
    // DTMF mode: 1–9 map to '1'–'9', 0xA='0', 0xB='*', 0xC='#'
    assert_eq!(format_dtmf_digits(&[5, 5, 5, 1, 2, 2], false), "555122");
    assert_eq!(format_dtmf_digits(&[0xA, 1, 2, 3], false), "0123");
    assert_eq!(format_dtmf_digits(&[9, 0xA, 0xB, 0xC], false), "90*#");
    assert_eq!(format_dtmf_digits(&[], false), "");
    // ASCII mode
    assert_eq!(
        format_dtmf_digits(&[b'5', b'5', b'5', b'1', b'2', b'2'], true),
        "555122"
    );
}

#[test]
fn traffic_assignment_policy_prefers_rc1_before_rc3() {
    let policy = TrafficAssignmentConfig::default();

    let selected = select_initial_traffic_rcs(&policy, &[1, 3], &[1, 3], None, None, 6);

    assert_eq!(selected, Some((1, 1)));
}

#[test]
fn traffic_assignment_policy_can_force_rc3_only() {
    let policy = TrafficAssignmentConfig {
        supported_for_rcs: vec![3],
        supported_rev_rcs: vec![3],
        preferred_pairs: vec![crate::config::RcPairConfig::new(3, 3)],
        ..TrafficAssignmentConfig::default()
    };

    let selected = select_initial_traffic_rcs(&policy, &[1, 3], &[1, 3], None, None, 6);

    assert_eq!(selected, Some((3, 3)));
}

#[test]
fn traffic_assignment_falls_back_to_preferred_pair_for_p_rev6_mobile() {
    // A mob_p_rev=6 mobile that only lists high-rate forward RCs and no
    // reverse RCs should still negotiate via the implicit baseline fallback.
    let policy = TrafficAssignmentConfig::default();

    let selected = select_initial_traffic_rcs(&policy, &[4, 5, 6, 9], &[], Some(5), Some(28), 6);

    // Policy default preferred pair is (1,1); mob_p_rev>=6 implies baseline support.
    assert_eq!(selected, Some((1, 1)));
}

// ---- extract_page_address: overhead resolution ----
//
// Per C.S0005-E 2.6.2.2.5: None in access event means "equals
// overhead".  Page address must store fully-resolved values so
// send_general_page() can pick the minimum GPM subclass at page time.

#[test]
fn extract_page_address_class0_full_imsi_stores_resolved() {
    // MS sends MCC=310, IMSI_11_12=0x7f explicitly.
    let mut event = test_access_event();
    event.esn = Some(0x1234_5678);
    event.imsi_m_s1 = Some(0x91989e);
    event.imsi_m_s2 = Some(0x326);
    event.imsi_class = Some(0);
    event.imsi_mcc = Some(310);
    event.imsi_11_12 = Some(0x7f);

    let page_addr = super::access::extract_page_address(&event, 310, 0x7f);
    match page_addr {
        Some(MsPageAddress::ImsiS {
            imsi_m_s1,
            imsi_m_s2,
            mcc,
            imsi_11_12,
        }) => {
            assert_eq!(imsi_m_s1, 0x91989e);
            assert_eq!(imsi_m_s2, 0x326);
            assert_eq!(mcc, Some(310));
            assert_eq!(imsi_11_12, Some(0x7f));
        }
        other => panic!("expected class-0 IMSI page address, got {:?}", other),
    }
}

#[test]
fn extract_page_address_class0_omitted_fields_resolve_to_overhead() {
    // Per C.S0004-E 2.1.1.3.1.3: home subscriber omits MCC and
    // IMSI_11_12 because they match overhead.  Page address must
    // store resolved overhead values (310, 15).
    let mut event = test_access_event();
    event.imsi_m_s1 = Some(0x91989e);
    event.imsi_m_s2 = Some(0x326);
    event.imsi_class = Some(0);
    event.imsi_mcc = None;
    event.imsi_11_12 = None;

    let page_addr = super::access::extract_page_address(&event, 310, 15);
    match page_addr {
        Some(MsPageAddress::ImsiS {
            mcc, imsi_11_12, ..
        }) => {
            assert_eq!(mcc, Some(310), "omitted MCC must resolve to overhead");
            assert_eq!(
                imsi_11_12,
                Some(15),
                "omitted IMSI_11_12 must resolve to overhead"
            );
        }
        other => panic!("expected resolved class-0 page address, got {:?}", other),
    }
}

#[test]
fn extract_page_address_class0_roamer_preserves_foreign_mcc() {
    // Per C.S0004-E 2.1.1.3.1.3 type '10': roaming MS sends
    // MCC=450 explicitly (differs from overhead MCC=310), omits
    // IMSI_11_12 (matches overhead wildcard 0x7f).
    let mut event = test_access_event();
    event.imsi_m_s1 = Some(0x91989e);
    event.imsi_m_s2 = Some(0x326);
    event.imsi_class = Some(0);
    event.imsi_mcc = Some(450);
    event.imsi_11_12 = None;

    let page_addr = super::access::extract_page_address(&event, 310, 0x7f);
    match page_addr {
        Some(MsPageAddress::ImsiS {
            mcc, imsi_11_12, ..
        }) => {
            assert_eq!(mcc, Some(450), "roamer MCC must be preserved as-is");
            assert_eq!(
                imsi_11_12,
                Some(0x7f),
                "omitted IMSI_11_12 resolves to overhead"
            );
        }
        other => panic!("expected roamer page address, got {:?}", other),
    }
}

#[test]
fn extract_page_address_class1_prefers_imsi_s_over_esn() {
    let mut event = test_access_event();
    event.esn = Some(0x1234_5678);
    event.imsi_m_s1 = Some(0x91989e);
    event.imsi_m_s2 = Some(0x326);
    event.imsi_class = Some(1);
    event.imsi_addr_num = Some(6);

    let page_addr = super::access::extract_page_address(&event, 310, 0x7f);
    assert!(matches!(
        page_addr,
        Some(MsPageAddress::ImsiS {
            imsi_m_s1: 0x91989e,
            imsi_m_s2: 0x326,
            ..
        })
    ));
}

#[test]
fn extract_page_address_class1_falls_back_to_esn() {
    let mut event = test_access_event();
    event.esn = Some(0x1234_5678);
    event.imsi_m_s1 = None;
    event.imsi_m_s2 = None;
    event.imsi_class = Some(1);

    let page_addr = super::access::extract_page_address(&event, 310, 0x7f);
    assert!(matches!(page_addr, Some(MsPageAddress::Esn(0x1234_5678))));
}

// ---- forward address: type selection ----

#[test]
fn fwd_address_type00_home_subscriber_wildcard_imsi_11_12() {
    // Home subscriber (MCC=310) on cell with MCC=310, IMSI_11_12=wildcard.
    // Both implied → type 00.
    let addr = select_imsi_class0_forward_address(0x91989e, 0x326, Some(310), Some(99), 310, 0x7f);
    assert_eq!(
        addr,
        MsAddress::ImsiClass0 {
            imsi_m_s1: 0x91989e,
            imsi_m_s2: 0x326,
            mcc: 310,
            imsi_11_12: 99,
        }
    );
}

#[test]
fn fwd_address_type01_imsi_11_12_differs() {
    // MCC matches overhead, IMSI_11_12 differs.
    let addr = select_imsi_class0_forward_address(0x91989e, 0x326, Some(310), Some(99), 310, 0x62);
    assert_eq!(
        addr,
        MsAddress::ImsiClass0 {
            imsi_m_s1: 0x91989e,
            imsi_m_s2: 0x326,
            mcc: 310,
            imsi_11_12: 99,
        }
    );
}

#[test]
fn fwd_address_type10_roamer_mcc_differs() {
    // Per C.S0004-E 2.1.1.3.1.3 IMSI_CLASS_0_TYPE='10':
    // Roaming MS (MCC_O=0x0d1) on cell with MCC=310, wildcard IMSI_11_12.
    // MCC differs, IMSI_11_12 resolved from mobile's explicit value.
    let addr =
        select_imsi_class0_forward_address(0x91989e, 0x326, Some(0x0d1), Some(0x63), 310, 0x7f);
    assert_eq!(
        addr,
        MsAddress::ImsiClass0 {
            imsi_m_s1: 0x91989e,
            imsi_m_s2: 0x326,
            mcc: 0x0d1,
            imsi_11_12: 0x63,
        }
    );
}

#[test]
fn fwd_address_type11_roamer_both_differ() {
    // Roaming MS: MCC and IMSI_11_12 both differ from overhead.
    let addr =
        select_imsi_class0_forward_address(0x91989e, 0x326, Some(0x0d1), Some(0x63), 310, 0x62);
    assert_eq!(
        addr,
        MsAddress::ImsiClass0 {
            imsi_m_s1: 0x91989e,
            imsi_m_s2: 0x326,
            mcc: 0x0d1,
            imsi_11_12: 0x63,
        }
    );
}

#[test]
fn fwd_address_home_subscriber_omits_both_resolved_from_overhead() {
    // Home subscriber omits MCC and IMSI_11_12 (None = matches overhead).
    // Resolved to overhead values.
    let addr = select_imsi_class0_forward_address(0x91989e, 0x326, None, None, 310, 0x7f);
    assert_eq!(
        addr,
        MsAddress::ImsiClass0 {
            imsi_m_s1: 0x91989e,
            imsi_m_s2: 0x326,
            mcc: 310,
            imsi_11_12: 0x7f,
        }
    );
}

#[test]
fn reverse_regular_msg_seq_tracker_detects_duplicates_and_advances_window() {
    let mut msg_seq_rcvd = [false; 8];

    assert!(!mark_reverse_regular_msg_seq_received(&mut msg_seq_rcvd, 3));
    assert!(msg_seq_rcvd[3]);
    assert!(!msg_seq_rcvd[7]);

    assert!(mark_reverse_regular_msg_seq_received(&mut msg_seq_rcvd, 3));

    assert!(!mark_reverse_regular_msg_seq_received(&mut msg_seq_rcvd, 7));
    assert!(msg_seq_rcvd[7]);
    assert!(!msg_seq_rcvd[3]);
}

#[tokio::test]
async fn duplicate_reverse_traffic_data_burst_is_acked_but_not_reprocessed() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let (traffic_tx, mut traffic_rx) = broadcast::channel(32);

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: Some(traffic_tx),
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let esn = 0x1234_5678;
    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(esn);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_SMS);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination).await;

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());
    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::Active;
    }

    while traffic_rx.try_recv().is_ok() {}

    let mut data_burst = test_access_event();
    data_burst.message_id = MessageId::DataBurst;
    data_burst.msg_type_name = "Data Burst Message".to_string();
    data_burst.msg_seq = Some(1);
    data_burst.ack_seq = Some(3);
    data_burst.ack_req = true;
    data_burst.valid_ack = true;
    data_burst.traffic_walsh_code = Some(walsh_code);
    data_burst.burst_type = Some(3);
    data_burst.data_burst_num_msgs = Some(1);
    data_burst.data_burst_msg_number = Some(1);
    data_burst.data_burst_fields = Some(vec![
        0x00, 0x00, 0x02, 0x10, 0x02, 0x04, 0x05, 0x01, 0x95, 0x54, 0x48, 0x80, 0x06, 0x01, 0x84,
        0x08, 0x18, 0x00, 0x03, 0x20, 0x0A, 0x90, 0x01, 0x05, 0x10, 0x1C, 0x8D, 0x3A, 0x40, 0x0A,
        0x01, 0x40, 0x0E, 0x07, 0x05, 0x48, 0xBB, 0x49, 0xB1, 0x34, 0x80,
    ]);

    bsc.inject_access_event(data_burst.clone()).await;
    bsc.inject_access_event(data_burst).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should remain assigned");
    assert!(tc.reverse_regular_msg_seq_rcvd_ack[1]);
    assert!(!tc.reverse_regular_msg_seq_rcvd_ack[5]);

    let mut order_count = 0;
    let mut data_burst_count = 0;
    while let Ok(event) = traffic_rx.try_recv() {
        match event.mcsb.message_id {
            MessageId::Order => order_count += 1,
            MessageId::DataBurst => data_burst_count += 1,
            _ => {}
        }
    }

    assert_eq!(order_count, 2, "expected both reverse PDUs to be ACKed");
    // 1 Cause Code Data Burst from the first (non-duplicate) reverse
    // Data Burst. MO SMS is now routed to the MSC via ADDS Transfer
    // (not delivered back via traffic channel), so no forward SMS
    // DataBurst is generated here. The duplicate reverse Data Burst
    // does NOT generate a second Cause Code.
    assert_eq!(
        data_burst_count, 1,
        "expected one Cause Code only; MO SMS forwarded to MSC via ADDS Transfer"
    );
}

#[tokio::test]
async fn sms_service_connect_completion_sends_assignment_complete() {
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(16);
    let (mut bsc, _traffic_rx, walsh_code) = test_bsc_with_active_traffic_channel_and_msc_client(
        SERVICE_OPTION_SMS,
        Arc::new(msc_client),
    )
    .await;
    bsc.mobiles.update_tc(TEST_CELL, walsh_code, |_, tc| {
        tc.a1_call_id = Some(42);
        tc.channel_state = ChannelState::ServiceConnecting {
            sc_sent_at: Instant::now(),
        };
    });

    let mut completion = test_access_event();
    completion.message_id = MessageId::ServiceConnectCompletion;
    completion.msg_type_name = "Service Connect Completion Message".to_string();
    completion.msg_seq = Some(0);
    completion.valid_ack = true;
    completion.ack_seq = Some(0);
    completion.traffic_walsh_code = Some(walsh_code);
    bsc.inject_access_event(completion).await;

    let outbound = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            let message = msc_endpoint.recv_from_bsc().await.unwrap();
            if message.message_type() == cdma_ios::MessageType::AssignmentComplete {
                return message;
            }
        }
    })
    .await
    .expect("SMS Service Connect Completion should send A1 Assignment Complete");
    assert_eq!(outbound.call_id(), Some(42));
}

#[tokio::test]
async fn traffic_mo_sms_without_cached_subscriber_is_forwarded_to_the_msc() {
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(16);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_SMS,
            Arc::new(msc_client),
        )
        .await;
    bsc.mobiles
        .update_tc(TEST_CELL, walsh_code, |_, tc| tc.a1_call_id = Some(42));
    bsc.mobiles[0].phone_number = None;
    bsc.mobiles[0].subscriber_id = None;

    while traffic_rx.try_recv().is_ok() {}

    let mut data_burst = test_access_event();
    data_burst.message_id = MessageId::DataBurst;
    data_burst.msg_type_name = "Data Burst Message".to_string();
    data_burst.msg_seq = Some(1);
    data_burst.ack_seq = Some(3);
    data_burst.ack_req = true;
    data_burst.valid_ack = true;
    data_burst.traffic_walsh_code = Some(walsh_code);
    data_burst.burst_type = Some(3);
    data_burst.data_burst_num_msgs = Some(1);
    data_burst.data_burst_msg_number = Some(1);
    data_burst.data_burst_fields = Some(vec![
        0x00, 0x00, 0x02, 0x10, 0x02, 0x04, 0x05, 0x01, 0x95, 0x54, 0x48, 0x80, 0x06, 0x01, 0x84,
        0x08, 0x18, 0x00, 0x03, 0x20, 0x0A, 0x90, 0x01, 0x05, 0x10, 0x1C, 0x8D, 0x3A, 0x40, 0x0A,
        0x01, 0x40, 0x0E, 0x07, 0x05, 0x48, 0xBB, 0x49, 0xB1, 0x34, 0x80,
    ]);

    bsc.inject_access_event(data_burst).await;

    let mut saw_bs_ack = false;
    let mut cause_fields = None;
    while let Ok(event) = traffic_rx.try_recv() {
        match event.mcsb.message_id {
            MessageId::Order => saw_bs_ack = true,
            MessageId::DataBurst => {
                cause_fields = event.data_burst.as_ref().map(|db| db.fields.clone());
            }
            _ => {}
        }
    }

    assert!(saw_bs_ack, "expected L2 BS Ack for reverse DBM");
    let fields = cause_fields.expect("expected SMS Cause Code DBM");
    assert_eq!(fields[0], 0x02, "SMS Acknowledge message type");
    assert_eq!(fields[1], 0x07, "Cause Codes parameter");
    assert_eq!(fields[3] & 0x03, 0, "the radio received the message");
    let outbound = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::AddsDeliver).await;
    assert_eq!(outbound.call_id(), Some(42));
}

#[tokio::test]
async fn traffic_mo_sms_with_a1_call_id_uses_adds_deliver() {
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(4);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_SMS,
            Arc::new(msc_client),
        )
        .await;
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());
    bsc.mobiles[0].subscriber_id = Some(Uuid::new_v4());
    bsc.mobiles.update_tc(TEST_CELL, walsh_code, |_, tc| {
        tc.a1_call_id = Some(42);
    });

    while traffic_rx.try_recv().is_ok() {}
    while tokio::time::timeout(Duration::from_millis(20), msc_endpoint.recv_from_bsc())
        .await
        .ok()
        .flatten()
        .is_some()
    {}

    let mut data_burst = test_access_event();
    data_burst.message_id = MessageId::DataBurst;
    data_burst.msg_type_name = "Data Burst Message".to_string();
    data_burst.msg_seq = Some(1);
    data_burst.ack_seq = Some(3);
    data_burst.ack_req = true;
    data_burst.valid_ack = true;
    data_burst.traffic_walsh_code = Some(walsh_code);
    data_burst.burst_type = Some(3);
    data_burst.data_burst_num_msgs = Some(1);
    data_burst.data_burst_msg_number = Some(1);
    data_burst.data_burst_fields = Some(vec![
        0x00, 0x00, 0x02, 0x10, 0x02, 0x04, 0x05, 0x01, 0x95, 0x54, 0x48, 0x80, 0x06, 0x01, 0x84,
        0x08, 0x18, 0x00, 0x03, 0x20, 0x0A, 0x90, 0x01, 0x05, 0x10, 0x1C, 0x8D, 0x3A, 0x40, 0x0A,
        0x01, 0x40, 0x0E, 0x07, 0x05, 0x48, 0xBB, 0x49, 0xB1, 0x34, 0x80,
    ]);

    bsc.inject_access_event(data_burst).await;

    let outbound = tokio::time::timeout(Duration::from_secs(1), msc_endpoint.recv_from_bsc())
        .await
        .expect("ADDS Deliver should be sent")
        .expect("A1 endpoint should receive ADDS Deliver");
    assert_eq!(outbound.message_type(), cdma_ios::MessageType::AddsDeliver);
    assert_eq!(outbound.call_id(), Some(42));

    let decoded = outbound.decode().expect("ADDS Deliver should decode");
    let deliver = cdma_ios::AddsDeliverMessage::decode(&decoded.payload)
        .expect("ADDS Deliver payload should decode");
    assert_eq!(deliver.adds_user_part.burst_type, 0x03);
}

#[tokio::test]
async fn packet_traffic_mo_sms_carries_identity_without_msc_call_context() {
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(4);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_PACKET_DATA_RC3,
            Arc::new(msc_client),
        )
        .await;
    bsc.mobiles[0].imsi = Some("000000000002280".to_string());
    bsc.mobiles[0].esn = Some(0x8085_7e58);
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());
    bsc.mobiles[0].subscriber_id = Some(Uuid::new_v4());
    bsc.mobiles.update_tc(TEST_CELL, walsh_code, |_, tc| {
        tc.a1_call_id = Some(42);
    });

    while traffic_rx.try_recv().is_ok() {}
    while tokio::time::timeout(Duration::from_millis(20), msc_endpoint.recv_from_bsc())
        .await
        .ok()
        .flatten()
        .is_some()
    {}

    let mut data_burst = test_access_event();
    data_burst.message_id = MessageId::DataBurst;
    data_burst.msg_type_name = "Data Burst Message".to_string();
    data_burst.msg_seq = Some(1);
    data_burst.ack_seq = Some(3);
    data_burst.ack_req = true;
    data_burst.valid_ack = true;
    data_burst.traffic_walsh_code = Some(walsh_code);
    data_burst.burst_type = Some(3);
    data_burst.data_burst_num_msgs = Some(1);
    data_burst.data_burst_msg_number = Some(1);
    data_burst.data_burst_fields = Some(vec![
        0x00, 0x00, 0x02, 0x10, 0x02, 0x04, 0x05, 0x01, 0x95, 0x54, 0x48, 0x80, 0x06, 0x01, 0x84,
        0x08, 0x18, 0x00, 0x03, 0x20, 0x0A, 0x90, 0x01, 0x05, 0x10, 0x1C, 0x8D, 0x3A, 0x40, 0x0A,
        0x01, 0x40, 0x0E, 0x07, 0x05, 0x48, 0xBB, 0x49, 0xB1, 0x34, 0x80,
    ]);

    let expected_payload = data_burst.data_burst_fields.clone().unwrap();
    bsc.inject_access_event(data_burst).await;

    let outbound = tokio::time::timeout(Duration::from_secs(1), msc_endpoint.recv_from_bsc())
        .await
        .expect("ADDS Transfer should be sent")
        .expect("A1 endpoint should receive ADDS Transfer");
    assert_eq!(outbound.message_type(), cdma_ios::MessageType::AddsTransfer);
    assert_eq!(outbound.call_id(), None);
    let decoded = outbound.decode().unwrap();
    let transfer = cdma_ios::AddsTransferMessage::decode(&decoded.payload).unwrap();
    assert_eq!(transfer.adds_user_part.data, expected_payload);
    assert_eq!(
        transfer.mobile_identity_imsi,
        cdma_ios::MobileIdentity::Imsi("000000000002280".to_string())
    );
    assert_eq!(
        transfer.mobile_identity_esn,
        Some(cdma_ios::MobileIdentity::Esn(0x8085_7e58))
    );
    assert_eq!(
        transfer.adds_user_part.burst_type,
        cdma_common::consts::BURST_TYPE_SMS
    );
}

#[tokio::test]
async fn pmrm_ack_of_bs_ack_advances_waiting_ms_ack() {
    let (mut bsc, _traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;

    bsc.send_traffic_bs_ack(TEST_CELL, walsh_code, DEFAULT_TRAFFIC_ACK_SEQ)
        .expect("BS Ack should send via bearer");

    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::WaitingMsAck {
            bs_ack_sent_at: Instant::now(),
        };
    }

    let mut pmrm = test_access_event();
    pmrm.message_id = MessageId::PowerMeasurementReport;
    pmrm.msg_type_name = "Power Measurement Report Message".to_string();
    pmrm.msg_seq = Some(3);
    pmrm.ack_seq = Some(0);
    pmrm.ack_req = false;
    pmrm.traffic_walsh_code = Some(walsh_code);

    bsc.inject_access_event(pmrm).await;
    assert!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .is_some_and(|tc| matches!(tc.channel_state, ChannelState::ServiceConnecting { .. })),
        "matching ACK_SEQ should move WaitingMsAck into ServiceConnecting"
    );
}

#[tokio::test]
async fn assigned_timeout_tears_down_packet_traffic_channel() {
    let (mut bsc, _traffic_rx, _walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;

    let tc = bsc.mobiles[0].traffic_channel.as_mut().unwrap();
    tc.channel_state = ChannelState::Assigned {
        assigned_at: Instant::now() - Duration::from_millis(5001),
    };

    bsc.poll_traffic_channel_lifecycle(Duration::from_millis(5000))
        .await;

    assert!(
        bsc.mobiles[0].traffic_channel.is_none(),
        "packet traffic channel should be torn down after assignment timeout"
    );
}

#[tokio::test]
async fn assigned_lifecycle_does_not_teardown_before_timeout() {
    let (mut bsc, _traffic_rx, _walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;

    let tc = bsc.mobiles[0].traffic_channel.as_mut().unwrap();
    tc.channel_state = ChannelState::Assigned {
        assigned_at: Instant::now() - Duration::from_millis(4999),
    };

    bsc.poll_traffic_channel_lifecycle(Duration::from_millis(5000))
        .await;

    assert!(
        bsc.mobiles[0].traffic_channel.is_some(),
        "traffic channel should remain before assignment timeout"
    );
}

#[tokio::test]
async fn waiting_ms_ack_timeout_tears_down_voice_traffic_channel() {
    let (mut bsc, _traffic_rx, _walsh_code) = test_bsc_with_active_traffic_channel(3).await;

    let tc = bsc.mobiles[0].traffic_channel.as_mut().unwrap();
    tc.channel_state = ChannelState::WaitingMsAck {
        bs_ack_sent_at: Instant::now() - Duration::from_millis(5001),
    };

    bsc.poll_traffic_channel_lifecycle(Duration::from_millis(5000))
        .await;

    assert!(
        bsc.mobiles[0].traffic_channel.is_none(),
        "voice traffic channel should be torn down after generic MS Ack timeout"
    );
}

#[tokio::test]
async fn waiting_ms_ack_timeout_tears_down_packet_traffic_channel() {
    let (mut bsc, _traffic_rx, _walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;

    let tc = bsc.mobiles[0].traffic_channel.as_mut().unwrap();
    tc.channel_state = ChannelState::WaitingMsAck {
        bs_ack_sent_at: Instant::now() - Duration::from_millis(5001),
    };

    bsc.poll_traffic_channel_lifecycle(Duration::from_millis(5000))
        .await;

    assert!(
        bsc.mobiles[0].traffic_channel.is_none(),
        "packet traffic channel should be torn down after generic MS Ack timeout"
    );
}

#[tokio::test]
async fn waiting_ms_ack_lifecycle_does_not_teardown_before_timeout() {
    let (mut bsc, _traffic_rx, _walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;

    let tc = bsc.mobiles[0].traffic_channel.as_mut().unwrap();
    tc.channel_state = ChannelState::WaitingMsAck {
        bs_ack_sent_at: Instant::now() - Duration::from_millis(4999),
    };

    bsc.poll_traffic_channel_lifecycle(Duration::from_millis(5000))
        .await;

    assert!(
        bsc.mobiles[0].traffic_channel.is_some(),
        "traffic channel should remain before generic MS Ack timeout"
    );
}

#[tokio::test]
async fn traffic_release_guard_preserves_then_tears_down_packet_traffic_channel() {
    let (mut bsc, _traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;

    let tc = bsc.mobiles[0].traffic_channel.as_mut().unwrap();
    tc.channel_state = ChannelState::Releasing {
        release_guard_started_at: Instant::now()
            - (traffic_channel::TRAFFIC_RELEASE_GUARD - Duration::from_millis(50)),
    };

    bsc.poll_traffic_channel_lifecycle(Duration::from_millis(5000))
        .await;
    assert!(
        bsc.mobiles[0].traffic_channel.is_some(),
        "packet traffic channel must remain before the release guard expires"
    );

    complete_traffic_release_guard(&mut bsc, walsh_code).await;

    assert!(
        bsc.mobiles[0].traffic_channel.is_none(),
        "packet traffic channel should be torn down after the release guard"
    );
}

#[tokio::test]
async fn traffic_lifecycle_ignores_channels_after_waiting_ms_ack() {
    let (mut bsc, _traffic_rx, _walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;

    let tc = bsc.mobiles[0].traffic_channel.as_mut().unwrap();
    tc.channel_state = ChannelState::Active;

    bsc.poll_traffic_channel_lifecycle(Duration::from_millis(5000))
        .await;

    assert!(
        bsc.mobiles[0].traffic_channel.is_some(),
        "active traffic channel should not be handled by generic MS Ack timeout"
    );
}

#[tokio::test]
async fn service_connect_completion_ack_clears_pending_traffic_retry() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let esn = 0x1234_5678;
    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(esn);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_SMS);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination).await;

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());
    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::ServiceConnecting {
            sc_sent_at: Instant::now(),
        };
    }

    bsc.send_service_connect(TEST_CELL, walsh_code, 0)
        .expect("Service Connect should produce FchForward");

    let mut completion = test_access_event();
    completion.message_id = MessageId::ServiceConnectCompletion;
    completion.msg_type_name = "Service Connect Completion Message".to_string();
    completion.msg_seq = Some(0);
    completion.valid_ack = true;
    completion.ack_seq = Some(0);
    completion.traffic_walsh_code = Some(walsh_code);

    bsc.inject_access_event(completion).await;

    assert!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .is_some_and(|tc| tc.channel_state.is_service_negotiated()),
        "Service Connect Completion should still negotiate service"
    );
}

#[tokio::test]
async fn service_connect_completion_ack_seq_7_clears_pending_traffic_retry() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let esn = 0x1234_5678;
    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(esn);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_SMS);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination).await;

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());
    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::ServiceConnecting {
            sc_sent_at: Instant::now(),
        };
    }

    bsc.send_service_connect(TEST_CELL, walsh_code, 0)
        .expect("Service Connect should produce FchForward");

    let mut completion = test_access_event();
    completion.message_id = MessageId::ServiceConnectCompletion;
    completion.msg_type_name = "Service Connect Completion Message".to_string();
    completion.msg_seq = Some(0);
    completion.valid_ack = false;
    completion.ack_seq = Some(DEFAULT_TRAFFIC_ACK_SEQ);
    completion.traffic_walsh_code = Some(walsh_code);

    bsc.inject_access_event(completion).await;

    assert!(
        bsc.mobiles[0]
            .traffic_channel
            .as_ref()
            .is_some_and(|tc| tc.channel_state.is_service_negotiated()),
        "Service Connect Completion should still negotiate service"
    );
}

#[tokio::test]
async fn voice_service_connect_retry_targets_voice_channel() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut registration = test_access_event();
    registration.message_id = MessageId::Registration;
    registration.msg_type_name = "Registration Message".to_string();
    registration.msg_seq = Some(1);
    registration.ack_req = true;
    registration.esn = Some(0x1234_5678);
    registration.imsi_m_s1 = Some(0x0091_989e);
    registration.imsi_m_s2 = Some(0x0326);
    registration.imsi_class = Some(0);
    registration.imsi_mcc = Some(310);
    registration.imsi_11_12 = Some(99);
    registration.mob_p_rev = Some(6);
    registration.slot_cycle_index = Some(2);
    registration.scm = Some(0x2a);
    registration.for_supported_rcs = vec![1, 2, 3, 4, 5];
    registration.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(registration).await;
    bsc.mobiles[0].phone_number = Some("5551234567".to_string());

    let addr = bsc.mobiles[0].fwd_address.clone();
    bsc.allocate_voice_channel_for_mobile(&addr, 3, None, 1, 1, None, None, None, None, None)
        .await
        .expect("voice traffic channel should be assigned");
    bsc.mobiles[0].set_state(MsState::TrafficActive);

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("voice channel should be assigned")
        .walsh_code;

    bsc.send_service_connect(TEST_CELL, walsh_code, 0)
        .expect("Service Connect should produce FchForward");

    assert!(
        bsc.mobiles[0].traffic_channel.is_some(),
        "voice traffic channel should remain assigned"
    );
}

#[tokio::test]
async fn origination_retry_reuses_pending_traffic_channel() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels.clone(),
        traffic_rx_pool.clone(),
        traffic_rx_removals,
    );

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let esn = 0x1234_5678;
    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(esn);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_SMS);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination.clone()).await;

    let first_walsh = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned")
        .walsh_code;
    assert_eq!(bsc.mobiles[0].traffic_channel.as_ref().unwrap().for_rc, 1);
    assert_eq!(bsc.mobiles[0].traffic_channel.as_ref().unwrap().rev_rc, 1);
    assert_eq!(bsc.mobiles[0].state, MsState::TrafficAssigning);
    assert_eq!(traffic_channels.len(), 1);
    assert_eq!(traffic_rx_pool.lock().len(), 1);
    assert_eq!(traffic_rx_pool.lock()[0].walsh_code, first_walsh);

    let first_assigned_at = match bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .unwrap()
        .channel_state
    {
        ChannelState::Assigned { assigned_at } => assigned_at,
        _ => panic!("expected Assigned state"),
    };

    let mut retry = origination.clone();
    retry.msg_seq = Some(3);
    bsc.inject_access_event(retry).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should remain assigned");
    assert_eq!(bsc.mobiles[0].state, MsState::TrafficAssigning);
    assert_eq!(tc.walsh_code, first_walsh);
    match tc.channel_state {
        ChannelState::Assigned { assigned_at } => assert!(assigned_at >= first_assigned_at),
        _ => panic!("expected Assigned state"),
    }
    assert_eq!(traffic_channels.len(), 1);
    assert_eq!(traffic_rx_pool.lock().len(), 1);
    assert_eq!(traffic_rx_pool.lock()[0].walsh_code, first_walsh);

    let pch_types = pch_message_types(&bts_client);
    assert_eq!(
        pch_types
            .iter()
            .filter(|&&msg| msg == MessageId::ExtChannelAssignment)
            .count(),
        2
    );
    let messages = bts_client.pch_messages.lock();
    let assignment_ack_req_count = messages
        .iter()
        .filter(|message| {
            message.air_interface_message.as_ref().and_then(|aim| {
                MessageId::from_wire(
                    cdma_common::lac::message_types::WireChannel::ForwardCommon,
                    aim.message_type,
                )
            }) == Some(MessageId::ExtChannelAssignment)
                && message.layer2_ack_request_results.is_some()
        })
        .count();
    assert_eq!(assignment_ack_req_count, 0);
}

#[tokio::test]
async fn legacy_origination_uses_cam_for_rc1_assignment() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool.clone(),
        traffic_rx_removals,
    );

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(5);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_SMS);
    origination.for_supported_rcs = vec![1];
    origination.rev_supported_rcs = vec![1];

    bsc.inject_access_event(origination).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned");
    assert_eq!((tc.for_rc, tc.rev_rc), (1, 1));
    assert_eq!(tc.rc_label, "RC1");
    assert_eq!(
        tc.service_negotiation_mode,
        ServiceNegotiationMode::ServiceOptionNegotiation
    );
    assert_eq!(traffic_rx_pool.lock()[0].assigned_rev_rc, 1);

    let messages = bts_client.pch_messages.lock();
    let cam_wire_type = MessageId::ChannelAssignment
        .wire_type(cdma_common::lac::message_types::WireChannel::ForwardCommon)
        .unwrap();
    let cam_msg = messages
        .iter()
        .find(|message| {
            message
                .air_interface_message
                .as_ref()
                .map(|aim| aim.message_type)
                == Some(cam_wire_type)
        })
        .expect("legacy RC1 assignment should emit CAM");
    let aim = cam_msg.air_interface_message.as_ref().unwrap();
    let mut bits = Bitstream::new_bytes(&aim.message);
    let cam = lac::paging_messages::ChannelAssignmentMessage::from_sdu(&mut bits).unwrap();
    assert_eq!(cam.assign_mode, 0b000);
    assert!(cam_msg.layer2_ack_request_results.is_none());
    assert!(cam_msg.abis_ack_notify.is_none());
    assert!(!messages.iter().any(|message| {
        message.air_interface_message.as_ref().and_then(|aim| {
            MessageId::from_wire(
                cdma_common::lac::message_types::WireChannel::ForwardCommon,
                aim.message_type,
            )
        }) == Some(MessageId::ExtChannelAssignment)
    }));
}

#[tokio::test]
async fn origination_without_special_service_uses_legacy_so1_rc1_assignment() {
    use std::sync::Arc;
    let (traffic_tx, mut traffic_rx) = tokio::sync::broadcast::channel(8);
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool,
        traffic_rx_removals,
    );

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: Some(traffic_tx),
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(3);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x6a);
    origination.service_option = None;
    origination.for_supported_rcs.clear();
    origination.rev_supported_rcs.clear();

    bsc.inject_access_event(origination).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("default SO1 should receive a traffic assignment");
    assert_eq!((tc.for_rc, tc.rev_rc), (1, 1));
    assert_eq!(tc.service_option, SERVICE_OPTION_BASIC_VOICE);
    assert_eq!(tc.origination_service_option, None);
    assert_eq!(
        tc.service_negotiation_mode,
        ServiceNegotiationMode::ServiceOptionNegotiation
    );
    let walsh_code = tc.walsh_code;

    bsc.mobiles[0]
        .find_traffic_channel_by_walsh_mut(walsh_code)
        .expect("traffic channel should remain assigned")
        .mark_waiting_ms_ack();
    bsc.advance_waiting_ms_ack(
        TEST_CELL,
        walsh_code,
        0,
        "Mobile Station Acknowledgment Order",
    )
    .await;

    let response = traffic_rx
        .try_recv()
        .expect("legacy SO1 setup should send a Service Option Response Order");
    let order = response
        .order
        .expect("traffic event should carry an Order Message");
    assert_eq!(
        order.forward_detail().expect("response order should parse"),
        lac::paging_messages::ForwardOrderDetail::ServiceOptionResponse {
            service_option: SERVICE_OPTION_BASIC_VOICE,
        }
    );

    let messages = bts_client.pch_messages.lock();
    let cam_wire_type = MessageId::ChannelAssignment
        .wire_type(cdma_common::lac::message_types::WireChannel::ForwardCommon)
        .unwrap();
    let cam_msg = messages
        .iter()
        .find(|message| {
            message
                .air_interface_message
                .as_ref()
                .map(|aim| aim.message_type)
                == Some(cam_wire_type)
        })
        .expect("default SO1 should use a legacy CAM");
    let mut bits = Bitstream::new_bytes(&cam_msg.air_interface_message.as_ref().unwrap().message);
    let cam = lac::paging_messages::ChannelAssignmentMessage::from_sdu(&mut bits).unwrap();
    assert_eq!(cam.assign_mode, 0b000);
    assert_eq!(cam.default_config, None);
    assert_eq!(cam.granted_mode, None);
    assert!(cam_msg.layer2_ack_request_results.is_none());
    assert!(cam_msg.abis_ack_notify.is_none());
}

#[tokio::test]
async fn legacy_origination_rejects_unsupported_rc3_before_cam() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels.clone(),
        traffic_rx_pool.clone(),
        traffic_rx_removals,
    );

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig {
            supported_for_rcs: vec![3],
            supported_rev_rcs: vec![3],
            preferred_pairs: vec![crate::config::RcPairConfig::new(3, 3)],
            ..TrafficAssignmentConfig::default()
        },
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(5);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_SMS);
    origination.for_supported_rcs = vec![1, 3];
    origination.rev_supported_rcs = vec![1, 3];

    bsc.inject_access_event(origination).await;

    assert!(bsc.mobiles[0].traffic_channel.is_none());
    assert_eq!(bsc.mobiles[0].state, MsState::Registered);
    assert!(traffic_channels.is_empty());
    assert!(traffic_rx_pool.lock().is_empty());

    let pch_types = pch_message_types(&bts_client);
    assert!(!pch_types.contains(&MessageId::ChannelAssignment));
    assert!(!pch_types.contains(&MessageId::ExtChannelAssignment));
}

#[tokio::test]
async fn origination_prefers_policy_rc1_over_mobile_rc3_preference() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool.clone(),
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_SMS);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];
    origination.for_rc_pref = Some(3);
    origination.rev_rc_pref = Some(3);

    bsc.inject_access_event(origination).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned");
    assert_eq!((tc.for_rc, tc.rev_rc), (1, 1));
    assert_eq!(tc.rc_label, "RC1");
    assert_eq!(traffic_rx_pool.lock()[0].assigned_rev_rc, 1);
}

#[tokio::test]
async fn origination_can_prefer_rc3_when_policy_requests_it() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool.clone(),
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig {
            supported_for_rcs: vec![1, 3],
            supported_rev_rcs: vec![1, 3],
            preferred_pairs: vec![crate::config::RcPairConfig::new(3, 3)],
            ..TrafficAssignmentConfig::default()
        },
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_SMS);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];
    origination.for_rc_pref = Some(1);
    origination.rev_rc_pref = Some(1);

    bsc.inject_access_event(origination).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned");
    assert_eq!((tc.for_rc, tc.rev_rc), (3, 3));
    assert_eq!(tc.rc_label, "RC3");
    assert_eq!(traffic_rx_pool.lock()[0].assigned_rev_rc, 3);
}

#[tokio::test]
async fn packet_data_origination_assigns_non_voice_traffic_channel() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool.clone(),
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should be assigned");
    assert_eq!(bsc.mobiles[0].state, MsState::TrafficAssigning);
    assert_eq!(tc.service_option, SERVICE_OPTION_PACKET_DATA);
    assert!(matches!(tc.channel_state, ChannelState::Assigned { .. }));
    assert!(tc.recent_primary_frames.is_empty());
    assert_eq!(traffic_rx_pool.lock().len(), 1);
}

#[tokio::test]
async fn so12_p_rev3_origination_assigns_rc2_packet_traffic() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool.clone(),
        traffic_rx_removals,
    );

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0xb3d5_f586);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(3);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x6a);
    origination.service_option = Some(SERVICE_OPTION_ASYNC_DATA);
    origination.for_supported_rcs = vec![1];
    origination.rev_supported_rcs = vec![1];

    bsc.inject_access_event(origination).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("SO12 traffic channel should be assigned");
    assert_eq!(tc.service_option, SERVICE_OPTION_ASYNC_DATA);
    assert_eq!((tc.for_rc, tc.rev_rc), (2, 2));
    assert_eq!(
        tc.service_negotiation_mode,
        ServiceNegotiationMode::ServiceNegotiation
    );
    assert_eq!(traffic_rx_pool.lock()[0].assigned_rev_rc, 2);
    assert_eq!(
        pch_message_types(&bts_client),
        vec![MessageId::ChannelAssignment],
        "the Channel Assignment carries the Origination acknowledgment"
    );
}

#[tokio::test]
async fn packet_origination_retry_replaces_stale_pending_traffic_channel() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels.clone(),
        traffic_rx_pool.clone(),
        traffic_rx_removals.clone(),
    );

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination.clone()).await;

    let first_walsh = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should be assigned")
        .walsh_code;
    assert_eq!(traffic_channels.len(), 1);
    assert_eq!(traffic_rx_pool.lock().len(), 1);
    assert_eq!(traffic_rx_removals.lock().len(), 0);

    let mut retry = origination;
    retry.msg_seq = Some(3);
    bsc.inject_access_event(retry).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should be reassigned");
    assert_eq!(bsc.mobiles[0].state, MsState::TrafficAssigning);
    assert_eq!(tc.service_option, SERVICE_OPTION_PACKET_DATA);
    assert!(matches!(tc.channel_state, ChannelState::Assigned { .. }));
    assert_eq!(traffic_channels.len(), 1);
    assert_eq!(traffic_rx_pool.lock().len(), 1);
    assert!(
        traffic_rx_removals.lock().contains(&first_walsh),
        "retry should remove the stale pending RX before fresh assignment"
    );

    let pch_types = pch_message_types(&bts_client);
    assert_eq!(
        pch_types
            .iter()
            .filter(|&&msg| msg == MessageId::ExtChannelAssignment)
            .count(),
        2
    );
}

#[tokio::test]
async fn unsupported_origination_service_option_gets_release_rejection() {
    let bts_client = Arc::new(CapturingBtsClient::default());
    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(4);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(3);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x6a);
    // SO 65000: in the manufacturer range (≥ 32768) but not on the
    // renegotiate-to-EVRC whitelist, so we still reject on F-PCH.
    // SO 32768 is whitelisted and covered by separate tests below.
    origination.service_option = Some(65000);

    bsc.inject_access_event(origination).await;

    assert_eq!(bsc.mobiles.tracked_count(), 1);
    assert!(
        bsc.mobiles[0].traffic_channel.is_none(),
        "unsupported SO must not assign traffic"
    );

    let messages = bts_client.pch_messages.lock();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].layer2_ack_request_results.is_some());
    assert!(messages[0].abis_ack_notify.is_some());
    let aim = messages[0]
        .air_interface_message
        .as_ref()
        .expect("Release rejection should carry an air-interface message");
    assert_eq!(aim.message_type, 0x07);

    let mut bits = Bitstream::new_bytes(&aim.message);
    let order = lac::paging_messages::OrderMessage::from_sdu(&mut bits)
        .expect("Release rejection should decode as an Order");
    assert_eq!(order.order, RELEASE_ORDER_CODE, "expected Release Order");
    assert_eq!(
        order.ordq, 0b00000010,
        "ORDQ=2 means requested service option is rejected"
    );
    assert!(order.order_specific_fields.is_empty());
}

/// SO 32768 is accepted without substituting another voice service option.
#[tokio::test]
async fn so32768_origination_is_accepted_without_renegotiation() {
    let bts_client = Arc::new(CapturingBtsClient::default());
    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(4);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(3);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x6a);
    origination.service_option = Some(SERVICE_OPTION_QCELP13);
    origination.for_supported_rcs = vec![1];
    origination.rev_supported_rcs = vec![1];

    bsc.inject_access_event(origination).await;
    bsc.access_tx
        .send_due_bs_acks(tokio::time::Instant::now() + super::access::BS_ACK_HOLD);

    let messages = bts_client.pch_messages.lock();
    let release_orders: Vec<_> = messages
        .iter()
        .filter_map(|m| m.air_interface_message.as_ref())
        .filter(|aim| aim.message_type == 0x07)
        .filter_map(|aim| {
            let mut bits = Bitstream::new_bytes(&aim.message);
            lac::paging_messages::OrderMessage::from_sdu(&mut bits).ok()
        })
        .filter(|o| o.order == RELEASE_ORDER_CODE)
        .collect();
    assert!(
        release_orders.is_empty(),
        "SO 32768 must not be rejected on F-PCH, got {} Release Order(s)",
        release_orders.len()
    );

    let bs_acks: Vec<_> = messages
        .iter()
        .filter_map(|m| m.air_interface_message.as_ref())
        .filter(|aim| aim.message_type == 0x07)
        .filter_map(|aim| {
            let mut bits = Bitstream::new_bytes(&aim.message);
            lac::paging_messages::OrderMessage::from_sdu(&mut bits).ok()
        })
        .filter(|o| o.order == 0b010000)
        .collect();
    assert!(
        !bs_acks.is_empty(),
        "BS Ack Order must be sent on F-PCH for accepted SO 32768 access"
    );
}

/// On the legacy SO-negotiation path (SERV_NEG disabled, P_REV < 6), after
/// the F-TCH BS Ack handshake the BSC must send a Service Option Request
/// Order (forward Order code 0b010011) on F-TCH proposing the assigned SO
/// when it differs from the MS's origination SO. Channel transitions to
/// WaitingServiceResponse.
#[tokio::test]
async fn legacy_so_renegotiation_sends_service_option_request_order_after_bs_ack() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_EVRC_A).await;
    while traffic_rx.try_recv().is_ok() {}

    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.service_negotiation_mode = ServiceNegotiationMode::ServiceOptionNegotiation;
        tc.origination_service_option = Some(SERVICE_OPTION_QCELP13);
        tc.service_option = SERVICE_OPTION_EVRC_A;
        tc.mark_waiting_ms_ack();
    }

    bsc.advance_waiting_ms_ack(
        TEST_CELL,
        walsh_code,
        0,
        "Mobile Station Acknowledgment Order",
    )
    .await;

    let event = traffic_rx
        .recv()
        .await
        .expect("Service Option Request Order should emit a traffic event");
    let order = event
        .order
        .as_ref()
        .expect("traffic event should carry an Order Message");
    assert_eq!(
        order.order, 0b010011,
        "expected Service Option Request Order"
    );
    assert_eq!(order.ordq, 0);
    assert_eq!(
        order
            .forward_detail()
            .expect("Service Option Request Order should parse"),
        lac::paging_messages::ForwardOrderDetail::ServiceOptionRequest {
            service_option: SERVICE_OPTION_EVRC_A
        }
    );
    assert!(event.mcsb.ack_req);
    assert_eq!(
        bsc.mobiles[0]
            .find_traffic_channel_by_walsh(walsh_code)
            .expect("traffic channel should exist")
            .state_label(),
        "WaitingServiceResponse"
    );
}

/// Build an r-tch reverse Service Option Response Order event with the
/// given SERVICE_OPTION value. Per C.S0005-E §2.7.3.3 the order_specific
/// layout on r-tch is [ORDQ, SO_hi, SO_lo].
fn test_reverse_service_option_response_order(walsh_code: u8, so: u16) -> AccessChannelEvent {
    let mut event = test_access_event();
    event.message_id = MessageId::Order;
    event.msg_type_name = "Order Message".to_string();
    event.msg_seq = Some(1);
    event.ack_req = false;
    event.traffic_walsh_code = Some(walsh_code);
    event.order_code = Some(0b010100);
    let so_be = so.to_be_bytes();
    event.decoded_l3 = Some(AccessMessage::Order(cdma_common::access::OrderMessage {
        header: AccessMessageHeader {
            pd: 0,
            message_id: MessageId::Order,
        },
        order: 0b010100,
        add_record_len: 3,
        order_specific: vec![0, so_be[0], so_be[1]],
        remaining_bits: 0,
    }));
    event
}

/// MS accepts our Service Option Request Order: the Service Option
/// Response Order carries the same SO we proposed (SO 3). The BSC must
/// complete service negotiation and mark the channel Active.
#[tokio::test]
async fn so_response_order_accept_completes_service_negotiation() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_EVRC_A).await;
    while traffic_rx.try_recv().is_ok() {}

    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.service_negotiation_mode = ServiceNegotiationMode::ServiceOptionNegotiation;
        tc.origination_service_option = Some(SERVICE_OPTION_QCELP13);
        tc.service_option = SERVICE_OPTION_EVRC_A;
        tc.mark_waiting_service_response();
    }

    bsc.inject_access_event(test_reverse_service_option_response_order(
        walsh_code,
        SERVICE_OPTION_EVRC_A,
    ))
    .await;

    assert_eq!(
        bsc.mobiles[0]
            .find_traffic_channel_by_walsh(walsh_code)
            .expect("traffic channel should exist")
            .state_label(),
        "Active",
        "accepting MS should drive the channel to Active"
    );
}

/// MS rejects our Service Option Request Order: the Service Option
/// Response Order carries 0xFFFF (or any SO not matching what we proposed).
/// The BSC must release the channel.
#[tokio::test]
async fn so_response_order_reject_tears_down_channel() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_EVRC_A).await;
    while traffic_rx.try_recv().is_ok() {}

    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.service_negotiation_mode = ServiceNegotiationMode::ServiceOptionNegotiation;
        tc.origination_service_option = Some(SERVICE_OPTION_QCELP13);
        tc.service_option = SERVICE_OPTION_EVRC_A;
        tc.mark_waiting_service_response();
    }

    bsc.inject_access_event(test_reverse_service_option_response_order(
        walsh_code, 0xFFFF,
    ))
    .await;

    let tc_state = bsc.mobiles[0]
        .find_traffic_channel_by_walsh(walsh_code)
        .map(|tc| tc.state_label());
    assert!(
        matches!(tc_state, Some("Releasing") | None),
        "rejecting MS should release the channel, got {:?}",
        tc_state
    );
}

/// Build an r-tch Mobile Station Reject Order rejecting an Order Message
/// with a specific REJECTED_ORDER code. Per C.S0005-E §2.7.3-1 / §3.7.4.6
/// the r-dsch order_specific layout is
/// [ORDQ, REJECTED_TYPE, REJECTED_ORDER, REJECTED_ORDQ, trailing...].
fn test_reverse_ms_reject_of_order(walsh_code: u8, rejected_order: u8) -> AccessChannelEvent {
    let mut event = test_access_event();
    event.message_id = MessageId::Order;
    event.msg_type_name = "Order Message".to_string();
    event.msg_seq = Some(1);
    event.ack_req = false;
    event.traffic_walsh_code = Some(walsh_code);
    event.order_code = Some(0b011111);
    event.decoded_l3 = Some(AccessMessage::Order(cdma_common::access::OrderMessage {
        header: AccessMessageHeader {
            pd: 0,
            message_id: MessageId::Order,
        },
        order: 0b011111,
        add_record_len: 5,
        // ORDQ=0x02 "message not accepted in this state",
        // REJECTED_TYPE=0x01 (Order), REJECTED_ORDER (6-bit value in
        // byte's low bits), REJECTED_ORDQ=0x00.
        order_specific: vec![0x02, 0x01, rejected_order & 0x3f, 0x00, 0x00],
        remaining_bits: 0,
    }));
    event
}

/// MS sends an MS Reject Order rejecting our Service Option Request Order
/// (typical when the MS is in SERV_NEG-enabled state, e.g. P_REV>=6 that
/// the BSC's legacy path didn't expect). Channel must release.
#[tokio::test]
async fn ms_reject_of_so_request_order_tears_down_channel() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_EVRC_A).await;
    while traffic_rx.try_recv().is_ok() {}

    {
        let tc = bsc.mobiles[0]
            .find_traffic_channel_by_walsh_mut(walsh_code)
            .expect("traffic channel should exist");
        tc.service_negotiation_mode = ServiceNegotiationMode::ServiceOptionNegotiation;
        tc.origination_service_option = Some(SERVICE_OPTION_QCELP13);
        tc.service_option = SERVICE_OPTION_EVRC_A;
        tc.mark_waiting_service_response();
    }

    bsc.inject_access_event(test_reverse_ms_reject_of_order(walsh_code, 0b010011))
        .await;

    let tc_state = bsc.mobiles[0]
        .find_traffic_channel_by_walsh(walsh_code)
        .map(|tc| tc.state_label());
    assert!(
        matches!(tc_state, Some("Releasing") | None),
        "MS Reject of SOReq should release the channel, got {:?}",
        tc_state
    );
}

#[tokio::test]
async fn supported_packet_origination_so_is_not_rejected_when_assignment_falls_back() {
    let bts_client = Arc::new(CapturingBtsClient::default());
    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(4);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(3);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x6a);
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA);

    bsc.inject_access_event(origination).await;
    bsc.access_tx.send_due_bs_acks(tokio::time::Instant::now());
    assert!(
        bts_client.pch_messages.lock().is_empty(),
        "the BS Ack is held until the hold expires"
    );
    bsc.access_tx
        .send_due_bs_acks(tokio::time::Instant::now() + super::access::BS_ACK_HOLD);

    assert_eq!(bsc.mobiles.tracked_count(), 1);
    assert!(
        bsc.mobiles[0].traffic_channel.is_none(),
        "fallback packet SO path must not assign traffic when no channel is available"
    );

    let messages = bts_client.pch_messages.lock();
    assert_eq!(messages.len(), 1);
    assert!(messages[0].layer2_ack_request_results.is_none());
    assert!(messages[0].abis_ack_notify.is_none());
    let aim = messages[0]
        .air_interface_message
        .as_ref()
        .expect("fallback should carry an air-interface message");
    assert_eq!(aim.message_type, 0x07);

    let mut bits = Bitstream::new_bytes(&aim.message);
    let order = lac::paging_messages::OrderMessage::from_sdu(&mut bits)
        .expect("fallback should decode as an Order");
    assert_eq!(order.order, 0b010000, "expected BS Ack Order");
    assert_eq!(order.ordq, 0);
    assert!(order.order_specific_fields.is_empty());
}

#[tokio::test]
async fn packet_data_service_connect_completion_marks_channel_active() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination).await;

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);

    let mut completion = test_access_event();
    completion.message_id = MessageId::ServiceConnectCompletion;
    completion.msg_type_name = "Service Connect Completion Message".to_string();
    completion.traffic_walsh_code = Some(walsh_code);

    bsc.inject_access_event(completion).await;

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should remain assigned");
    assert!(matches!(tc.channel_state, ChannelState::Active));
}

#[tokio::test]
async fn packet_data_send_service_connect_uses_origination_sr_id_and_omits_optional_fields() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA);
    origination.decoded_l3 = Some(test_origination_l3(SERVICE_OPTION_PACKET_DATA, 3));
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination).await;

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);
    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::ServiceConnecting {
            sc_sent_at: Instant::now(),
        };
    }

    bsc.send_service_connect(TEST_CELL, walsh_code, 0)
        .expect("packet-data Service Connect should produce FchForward");
}

#[tokio::test]
async fn so33_service_connect_includes_rlp_sync_blob_and_uses_origination_sr_id() {
    use std::sync::{Arc, mpsc::channel};
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let (traffic_tx, mut traffic_rx) = broadcast::channel(32);

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: Some(traffic_tx),
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA_RC3);
    origination.decoded_l3 = Some(test_origination_l3(SERVICE_OPTION_PACKET_DATA_RC3, 1));
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination).await;

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);
    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::ServiceConnecting {
            sc_sent_at: Instant::now(),
        };
    }

    bsc.send_service_connect(TEST_CELL, walsh_code, 0)
        .expect("SO33 Service Connect should produce FchForward");

    let event = traffic_rx
        .try_recv()
        .expect("SO33 Service Connect should emit a traffic event");
    let service_connect = event
        .service_connect
        .as_ref()
        .expect("traffic event should carry Service Connect details");
    let conn = service_connect
        .connections
        .iter()
        .find(|conn| conn.service_option == SERVICE_OPTION_PACKET_DATA_RC3)
        .expect("Service Connect should include the SO33 connection");

    assert_eq!(conn.sr_id, 1);
    assert!(conn.rlp_info_incl);
    assert_eq!(
        conn.rlp_blob.as_deref(),
        Some(&[0x2c, 0x2d, 0x92, 0x49, 0x20][..])
    );
    assert!(conn.qos_parms.is_none());
}

#[tokio::test]
async fn packet_data_reverse_bearer_primary_frame_feeds_packet_session() {
    use std::sync::Arc;
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination).await;

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);
    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::Active;
        tc.packet_session_id = Some("packet-test-session".to_string());
    }

    let (packet_uplink_tx, mut packet_uplink_rx) =
        tokio::sync::mpsc::channel::<crate::packet::PacketBearerFrame>(4);
    bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .expect("packet-data traffic channel should remain assigned")
        .packet_uplink_tx = Some(packet_uplink_tx);

    let mut information = vec![0u8]; // MUX1 MM=0, primary traffic only.
    information.extend(vec![1u8; 171]);
    let fch = ReverseFchDcchFrame {
        channel_family: ChannelFamily::Fch,
        soft_handoff_leg: 0,
        fsn: 0,
        fqi: true,
        reverse_link_quality: 0,
        scaling: 0,
        packet_arrival_time_error: 0,
        frame_content: FrameContent::FchRc3_9600,
        fpc_s: 0,
        eib: false,
        reverse_link_information: information,
        message_crc: 0,
    };

    assert!(
        bsc.route_reverse_bearer_packet_primary(TEST_CELL, walsh_code, &fch)
            .await
    );

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should remain assigned");
    assert_eq!(tc.recent_primary_frames.len(), 1);
    assert_eq!(tc.recent_primary_frames[0].bits, vec![1u8; 171]);
    assert_eq!(tc.recent_primary_frames[0].rate_bps, 9600);

    let packet_frame = packet_uplink_rx
        .try_recv()
        .expect("packet session should receive reverse bearer primary frame");
    assert_eq!(packet_frame.session_id, "packet-test-session");
    assert_eq!(packet_frame.bits, vec![1u8; 171]);
    assert_eq!(packet_frame.num_bits, 171);
    assert_eq!(packet_frame.rate_bps, 9600);
}

#[tokio::test]
async fn closed_packet_session_sends_release_before_traffic_teardown() {
    use std::sync::Arc;
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let (traffic_tx, mut traffic_rx) = broadcast::channel(32);

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals.clone(),
            )),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: Some(traffic_tx),
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut origination = test_access_event();
    origination.message_id = MessageId::Origination;
    origination.msg_type_name = "Origination Message".to_string();
    origination.msg_seq = Some(2);
    origination.ack_req = true;
    origination.esn = Some(0x1234_5678);
    origination.imsi_m_s1 = Some(0x0091_989e);
    origination.imsi_m_s2 = Some(0x0326);
    origination.imsi_class = Some(0);
    origination.imsi_mcc = Some(310);
    origination.imsi_11_12 = Some(99);
    origination.mob_p_rev = Some(6);
    origination.slot_cycle_index = Some(2);
    origination.scm = Some(0x2a);
    origination.service_option = Some(SERVICE_OPTION_PACKET_DATA);
    origination.for_supported_rcs = vec![1, 2, 3, 4, 5];
    origination.rev_supported_rcs = vec![1, 2, 3, 4];

    bsc.inject_access_event(origination).await;

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("packet-data traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);
    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::Active;
        tc.packet_session_id = Some("packet-test-session".to_string());
    }

    let (packet_uplink_tx, packet_uplink_rx) =
        tokio::sync::mpsc::channel::<crate::packet::PacketBearerFrame>(4);
    drop(packet_uplink_rx);
    bsc.mobiles[0]
        .traffic_channel
        .as_mut()
        .expect("packet-data traffic channel should remain assigned")
        .packet_uplink_tx = Some(packet_uplink_tx);

    let mut information = vec![0u8];
    information.extend(vec![1u8; 171]);
    let fch = ReverseFchDcchFrame {
        channel_family: ChannelFamily::Fch,
        soft_handoff_leg: 0,
        fsn: 0,
        fqi: true,
        reverse_link_quality: 0,
        scaling: 0,
        packet_arrival_time_error: 0,
        frame_content: FrameContent::FchRc3_9600,
        fpc_s: 0,
        eib: false,
        reverse_link_information: information,
        message_crc: 0,
    };

    assert!(
        !bsc.route_reverse_bearer_packet_primary(TEST_CELL, walsh_code, &fch)
            .await
    );
    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("closed packet uplink should keep TCH pending MS release");
    assert!(
        matches!(tc.channel_state, ChannelState::Releasing { .. }),
        "closed packet uplink should put the radio traffic channel into release"
    );
    assert!(
        !traffic_rx_removals.lock().contains(&walsh_code),
        "BSC should not remove BTS RX before release signaling completes"
    );

    let mut saw_release = false;
    while let Ok(event) = traffic_rx.try_recv() {
        if let Some(order) = event.order {
            if order.order == RELEASE_ORDER_CODE {
                saw_release = true;
                break;
            }
        }
    }
    assert!(saw_release, "Release Order must be sent on F-TCH");

    bsc.inject_access_event(test_ms_release_order(walsh_code))
        .await;

    assert!(
        bsc.mobiles[0].traffic_channel.is_some(),
        "MS Release Order should retain the radio traffic channel through the guard"
    );
    assert!(
        !traffic_rx_removals.lock().contains(&walsh_code),
        "BSC should retain BTS RX during the release guard"
    );

    complete_traffic_release_guard(&mut bsc, walsh_code).await;

    assert!(bsc.mobiles[0].traffic_channel.is_none());
    assert!(traffic_rx_removals.lock().contains(&walsh_code));
}

#[test]
fn rc3_mux1_signaling_frame_exposes_only_primary_as_voice_payload() {
    let mut information = vec![1, 0, 1, 0]; // MUX1 MM=1010: 16 primary + 152 signaling.
    information.extend(vec![1u8; 16]);
    information.extend(vec![0u8; 152]);
    let fch = ReverseFchDcchFrame {
        channel_family: ChannelFamily::Fch,
        soft_handoff_leg: 0,
        fsn: 0,
        fqi: true,
        reverse_link_quality: 0,
        scaling: 0,
        packet_arrival_time_error: 0,
        frame_content: FrameContent::FchRc3_9600,
        fpc_s: 0,
        eib: false,
        reverse_link_information: information,
        message_crc: 0,
    };

    let event = Bsc::bearer_reverse_primary_to_event(10, &fch, 0)
        .expect("MUX1 frame should expose the primary portion");

    assert_eq!(event.traffic_primary_rate_bps, Some(1500));
    assert_eq!(
        event.traffic_primary_bits.as_deref(),
        Some(&vec![1u8; 16][..])
    );
    assert_eq!(event.traffic_voice_rate_bps, Some(1500));
    assert_eq!(
        event.traffic_voice_bits.as_deref(),
        Some(&vec![1u8; 16][..])
    );
}

#[test]
fn rc3_mux1_signaling_only_frame_is_not_voice_payload() {
    let mut information = vec![1, 0, 1, 1]; // MUX1 MM=1011: signaling only.
    information.extend(vec![0u8; 168]);
    let fch = ReverseFchDcchFrame {
        channel_family: ChannelFamily::Fch,
        soft_handoff_leg: 0,
        fsn: 0,
        fqi: true,
        reverse_link_quality: 0,
        scaling: 0,
        packet_arrival_time_error: 0,
        frame_content: FrameContent::FchRc3_9600,
        fpc_s: 0,
        eib: false,
        reverse_link_information: information,
        message_crc: 0,
    };

    assert!(Bsc::bearer_reverse_primary_to_event(10, &fch, 0).is_none());
}

#[tokio::test]
async fn registration_from_paged_ms_cancels_retry_and_delivers_sms() {
    let bts_client = Arc::new(CapturingBtsClient::default());

    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(16);
    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: Arc::new(msc_client),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let esn = 0x1234_5678;
    let mut registration = test_access_event();
    registration.message_id = MessageId::Registration;
    registration.msg_type_name = "Registration Message".to_string();
    registration.msg_seq = Some(3);
    registration.ack_req = true;
    registration.esn = Some(esn);
    registration.imsi_m_s1 = Some(0x0091_989e);
    registration.imsi_m_s2 = Some(0x0326);
    registration.imsi_class = Some(0);
    registration.imsi_mcc = Some(310);
    registration.imsi_11_12 = Some(99);
    registration.mob_p_rev = Some(6);
    registration.slot_cycle_index = Some(2);
    registration.scm = Some(0x2a);

    bsc.inject_access_event(registration.clone()).await;
    bts_client.pch_messages.lock().clear();

    bsc.inject_sms_request(SmsRequest {
        originating_number: "5551234".to_string(),
        text: "pending sms".to_string(),
        target_address: Some(format!("ESN:0x{:08X}", esn)),
        target_subscriber_id: None,
        timeout_ms: Some(60_000),
        destination_number: None,
        sms_id: None,
        delivery_attempt_id: None,
        a1_tag: None,
        raw_payload: None,
    });
    assert!(bsc.paging.has_pending_page(), "expected page to be pending");
    bts_client.pch_messages.lock().clear();

    registration.msg_seq = Some(4);
    bsc.inject_access_event(registration).await;
    assert!(
        bsc.paging.has_pending_page(),
        "registration must wait for the MSC"
    );
    let mut call_id = None;
    while let Ok(Some(message)) =
        tokio::time::timeout(Duration::from_millis(10), msc_endpoint.recv_from_bsc()).await
    {
        call_id = message.call_id();
    }
    let accept = cdma_ios::LocationUpdatingAcceptMessage {
        location_area_identification: None,
    };
    bsc.handle_incoming_a1_message(cdma_ios::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::LocationUpdatingAccept,
            accept.encode().unwrap(),
        ),
        call_id,
    ))
    .await;

    assert!(
        !bsc.paging.has_pending_page(),
        "expected pending page to be cleared after same-MS registration"
    );

    let saw_data_burst = bts_client
        .pch_messages
        .lock()
        .iter()
        .filter_map(|message| message.air_interface_message.as_ref())
        .any(|aim| {
            MessageId::from_wire(
                cdma_common::lac::message_types::WireChannel::ForwardCommon,
                aim.message_type,
            ) == Some(MessageId::DataBurst)
        });
    assert!(
        saw_data_burst,
        "expected SMS Data Burst to be emitted after same-MS registration"
    );
}

#[tokio::test]
async fn sms_target_imsi_s_matches_registered_imsi_class0_mobile() {
    let (paging_tx, mut paging_rx) = broadcast::channel(16);

    let mut bsc = Bsc::new(Config {
        bts: test_registry(OverheadParameters::default(), Some(idle_test_bts_client())),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: Some(paging_tx),
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut registration = test_access_event();
    registration.message_id = MessageId::Registration;
    registration.msg_type_name = "Registration Message".to_string();
    registration.msg_seq = Some(3);
    registration.ack_req = true;
    registration.esn = Some(0x1234_5678);
    registration.imsi_m_s1 = Some(0x0091_989e);
    registration.imsi_m_s2 = Some(0x0326);
    registration.imsi_class = Some(0);
    registration.imsi_mcc = Some(310);
    registration.imsi_11_12 = Some(99);
    registration.mob_p_rev = Some(6);
    registration.slot_cycle_index = Some(2);
    registration.scm = Some(0x2a);

    bsc.inject_access_event(registration).await;
    while paging_rx.try_recv().is_ok() {}

    bsc.inject_sms_request(SmsRequest {
        originating_number: "5551234".to_string(),
        text: "imsi target sms".to_string(),
        target_address: Some("IMSI_S:s1=9541790,s2=806".to_string()),
        target_subscriber_id: None,
        timeout_ms: Some(60_000),
        destination_number: None,
        sms_id: None,
        delivery_attempt_id: None,
        a1_tag: None,
        raw_payload: None,
    });

    assert!(
        bsc.paging.has_pending_page(),
        "expected page to be pending for IMSI_S target against class-0 registered mobile"
    );
    // SMS delivery registers a pending page record. The structural paging
    // supplier folds those records into the first GPM emitted in each
    // paging slot; it is not pushed as an immediate directed paging event.
    while let Ok(event) = paging_rx.try_recv() {
        assert!(
            !matches!(event.message, PagingChannelMessage::GeneralPage(_)),
            "did not expect an immediate GPM before the paging supplier runs"
        );
    }
}

// deliver_pending_sms_for_destination_includes_stuck_paging_submissions removed:
// SMSC redelivery sweep is now MSC-owned; BSC no longer calls deliver_pending_sms_for_destination.

#[tokio::test]
async fn duplicate_access_probe_gets_l2_ack_only() {
    let mut bsc = Bsc::new(Config {
        bts: test_registry(OverheadParameters::default(), Some(idle_test_bts_client())),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let esn = 0x1234_5678;
    let mut registration = test_access_event();
    registration.message_id = MessageId::Registration;
    registration.msg_type_name = "Registration Message".to_string();
    registration.msg_seq = Some(3);
    registration.ack_req = true;
    registration.esn = Some(esn);
    registration.imsi_m_s1 = Some(0x0091_989e);
    registration.imsi_m_s2 = Some(0x0326);
    registration.imsi_class = Some(0);
    registration.imsi_mcc = Some(310);
    registration.imsi_11_12 = Some(99);
    registration.mob_p_rev = Some(6);
    registration.slot_cycle_index = Some(2);
    registration.scm = Some(0x2a);
    bsc.inject_access_event(registration).await;

    bsc.inject_sms_request(SmsRequest {
        originating_number: "5551234".to_string(),
        text: "page response sms".to_string(),
        target_address: Some(format!("ESN:0x{esn:08X}")),
        target_subscriber_id: None,
        timeout_ms: Some(60_000),
        destination_number: None,
        sms_id: None,
        delivery_attempt_id: None,
        a1_tag: None,
        raw_payload: None,
    });
    assert!(bsc.paging.has_pending_page(), "expected page to be pending");

    let mut page_response = test_access_event();
    page_response.message_id = MessageId::PageResponse;
    page_response.msg_type_name = "Page Response Message".to_string();
    page_response.msg_seq = Some(4);
    page_response.ack_req = true;
    page_response.esn = Some(esn);
    page_response.imsi_m_s1 = Some(0x0091_989e);
    page_response.imsi_m_s2 = Some(0x0326);
    page_response.imsi_class = Some(0);
    page_response.imsi_mcc = Some(310);
    page_response.imsi_11_12 = Some(99);
    page_response.mob_p_rev = Some(6);
    page_response.slot_cycle_index = Some(2);
    page_response.scm = Some(0x2a);

    bsc.inject_access_event(page_response.clone()).await;
    assert!(
        !bsc.paging.has_pending_page(),
        "expected pending page to clear after page response"
    );

    // Per C.S0004-E 3.1.1.2.2.2: duplicate access probe gets L2 ack
    // only — the SDU is discarded, not re-processed. Verify the
    // duplicate is detected (MSG_SEQ_RCVD[4] should be true).
    assert!(
        bsc.mobiles[0].access_msg_seq_rcvd[4],
        "expected MSG_SEQ=4 to be marked as received"
    );

    // Inject the same page response again — should be treated as
    // duplicate and acknowledged at L2 without re-processing.
    bsc.inject_access_event(page_response).await;
    // The duplicate should not change registration count or cause errors.
    assert_eq!(bsc.mobiles.tracked_count(), 1);
}

#[tokio::test]
async fn sms_page_gpm_includes_so6_special_service() {
    let bts_client = Arc::new(CapturingBtsClient::default());

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let esn = 0x1234_5678;
    let mut registration = test_access_event();
    registration.message_id = MessageId::Registration;
    registration.msg_type_name = "Registration Message".to_string();
    registration.msg_seq = Some(3);
    registration.ack_req = true;
    registration.esn = Some(esn);
    registration.mob_p_rev = Some(3);
    registration.slot_cycle_index = Some(1);
    registration.scm = Some(0x6a);

    bsc.inject_access_event(registration).await;
    bts_client.pch_messages.lock().clear();

    bsc.inject_sms_request(SmsRequest {
        originating_number: "5551234".to_string(),
        text: "pending sms".to_string(),
        target_address: Some(format!("ESN:0x{:08X}", esn)),
        target_subscriber_id: None,
        timeout_ms: Some(60_000),
        destination_number: None,
        sms_id: None,
        delivery_attempt_id: None,
        a1_tag: None,
        raw_payload: None,
    });

    let messages = bts_client.pch_messages.lock();
    let aim = messages
        .iter()
        .filter_map(|message| message.air_interface_message.as_ref())
        .find(|aim| {
            MessageId::from_wire(
                cdma_common::lac::message_types::WireChannel::ForwardCommon,
                aim.message_type,
            ) == Some(MessageId::GeneralPage)
        })
        .expect("SMS page should send a General Page Message via Abis");

    let mut bits = Bitstream::new_bytes(&aim.message);
    let gpm = lac::paging_messages::GeneralPageMessage::from_sdu(&mut bits)
        .expect("captured GPM should decode");
    assert_eq!(gpm.page_records.len(), 1);
    match &gpm.page_records[0] {
        lac::paging_messages::GeneralPageRecord::Class1 {
            special_service,
            service_option,
            ..
        } => {
            assert!(*special_service, "SMS page must set SPECIAL_SERVICE");
            assert_eq!(
                *service_option,
                Some(SERVICE_OPTION_SMS),
                "SMS page must announce SO6"
            );
        }
        record => panic!("expected ESN Class1 page record, got {record:?}"),
    }
}

#[test]
fn access_duplicate_detection_clears_after_inactivity_timeout() {
    let mut access = AccessService::new();
    let mut mobile = MobileStation::new_for_test(
        MsAddress::Esn(0x1234_5678),
        Some(0x1234_5678),
        None,
        6,
        MsState::Registered,
        2,
        None,
    );
    let last_activity = Instant::now();
    mobile.last_access_activity = Some(last_activity);
    mobile.access_msg_seq_rcvd[4] = true;
    mobile.access_msg_seq_rcvd[0] = true;

    let mut event = test_access_event();
    event.msg_seq = Some(4);
    let decision = access.handle_known_mobile_msg_seq(
        &mut mobile,
        &event,
        last_activity + access::ACCESS_INACTIVITY_TIMEOUT + Duration::from_millis(1),
    );

    assert!(matches!(decision, access::AccessDuplicateDecision::NewSdu));
    assert!(
        mobile.access_msg_seq_rcvd[4],
        "current MSG_SEQ should be marked after reset"
    );
    assert!(
        !mobile.access_msg_seq_rcvd[0],
        "stale MSG_SEQ state should be cleared after inactivity"
    );
}

#[test]
fn pch_l2_ack_clears_pending_sms_ack() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let sms_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let bts_client = Arc::new(CapturingBtsClient::default());
        let mut bsc = test_bsc_with_max_slot_cycle_index(2);
        bsc.config
            .bts
            .resolve(None)
            .expect("one enrolled cell")
            .set_control(bts_client.clone() as Arc<dyn BtsControlClient>);
        let addr = MsAddress::ImsiS {
            imsi_m_s1: 16369843,
            imsi_m_s2: 999,
        };
        bsc.mobiles.push(MobileStation::new_for_test(
            addr.clone(),
            None,
            None,
            6,
            MsState::PageResponseReceived,
            2,
            Some(100),
        ));

        bsc.sms.pending_acks.push(PendingSmsAck {
            key: SmsAckKey::PchCorrelation(77),
            sms_id: Some(sms_id),
            delivery_attempt_id: Some(attempt_id),
            addr: addr.clone(),
            sent_at: Instant::now(),
            a1_tag: None,
            escalation: None,
        });

        bsc.handle_pch_transfer_ack(PchTransferAckEvent {
            correlation_id: Some(77),
            cause: None,
            bts_l2_termination: Some(true),
        })
        .await;

        assert!(bsc.sms.pending_acks.is_empty());
        assert_eq!(
            bsc.mobiles.get(&addr).map(|ms| ms.state.clone()),
            Some(MsState::Registered)
        );

        let messages = bts_client.pch_messages.lock();
        assert_eq!(
            messages.len(),
            1,
            "SMS ACK should trigger one Release Order"
        );
        let aim = messages[0]
            .air_interface_message
            .as_ref()
            .expect("Release Order should carry an air-interface message");
        assert_eq!(
            MessageId::from_wire(
                cdma_common::lac::message_types::WireChannel::ForwardCommon,
                aim.message_type,
            ),
            Some(MessageId::Order)
        );
        let mut bits = Bitstream::new_bytes(&aim.message);
        let order = lac::paging_messages::OrderMessage::from_sdu(&mut bits)
            .expect("Release Order should decode");
        assert_eq!(order.order, RELEASE_ORDER_CODE);
        assert_eq!(order.ordq, 0);
        assert!(order.order_specific_fields.is_empty());
        assert!(messages[0].layer2_ack_request_results.is_none());
        assert!(messages[0].abis_ack_notify.is_none());
    });
}

#[test]
fn stale_pch_sms_ack_is_still_cleared_on_bts_l2_result() {
    // PCH acks owned by BTS are only removed via handle_pch_transfer_ack
    // (not by expire_stale_acks, which only touches traffic-owned acks).
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let sms_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let mut bsc = test_bsc_with_max_slot_cycle_index(2);

        bsc.sms.pending_acks.push(PendingSmsAck {
            key: SmsAckKey::PchCorrelation(77),
            sms_id: Some(sms_id),
            delivery_attempt_id: Some(attempt_id),
            addr: MsAddress::ImsiS {
                imsi_m_s1: 16369843,
                imsi_m_s2: 999,
            },
            sent_at: Instant::now() - Duration::from_secs(6),
            a1_tag: None,
            escalation: None,
        });

        // PCH correlation acks are NOT expired by expire_stale_acks
        // (that only removes TrafficMsgSeq keys). The ack should remain.
        assert_eq!(bsc.sms.pending_acks.len(), 1);

        bsc.handle_pch_transfer_ack(PchTransferAckEvent {
            correlation_id: Some(77),
            cause: None,
            bts_l2_termination: Some(true),
        })
        .await;

        assert!(bsc.sms.pending_acks.is_empty());
    });
}

#[test]
fn pch_failure_clears_pending_sms_ack() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let sms_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let mut bsc = test_bsc_with_max_slot_cycle_index(2);

        bsc.sms.pending_acks.push(PendingSmsAck {
            key: SmsAckKey::PchCorrelation(88),
            sms_id: Some(sms_id),
            delivery_attempt_id: Some(attempt_id),
            addr: MsAddress::ImsiS {
                imsi_m_s1: 16369843,
                imsi_m_s2: 999,
            },
            sent_at: Instant::now(),
            a1_tag: None,
            escalation: None,
        });

        bsc.handle_pch_transfer_ack(PchTransferAckEvent {
            correlation_id: Some(88),
            cause: Some(0x07),
            bts_l2_termination: None,
        })
        .await;

        assert!(bsc.sms.pending_acks.is_empty());
    });
}

#[test]
fn correlated_gpm_page_response_ack_does_not_clear_pending_sms_page() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut bsc = test_bsc_with_max_slot_cycle_index(2);
        bsc.paging.queue_sms_page(PendingPage {
            sms: SmsRequest {
                originating_number: "5551234".to_string(),
                text: "pending".to_string(),
                target_address: Some("ESN:0x11111111".to_string()),
                target_subscriber_id: None,
                timeout_ms: Some(60_000),
                destination_number: Some("5559999".to_string()),
                sms_id: None,
                delivery_attempt_id: None,
                a1_tag: None,
                raw_payload: None,
            },
            page_address: MsPageAddress::Esn(0x1111_1111),
            fwd_address: MsAddress::Esn(0x1111_1111),
            pgslot: Some(100),
            slot_cycle_index: 2,
            started_at: Instant::now(),
            timeout: Duration::from_secs(60),
            retry_count: 0,
            next_retry_at: tokio::time::Instant::now(),
            last_target_chip: None,
            page_msg_seq: Some(3),
            page_correlation_id: Some(77),
        });

        bsc.handle_pch_transfer_ack(PchTransferAckEvent {
            correlation_id: Some(77),
            cause: None,
            bts_l2_termination: Some(true),
        })
        .await;

        assert!(bsc.paging.has_pending_sms_page());
    });
}

#[test]
fn correlated_gpm_page_failure_clears_pending_sms_page() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut bsc = test_bsc_with_max_slot_cycle_index(2);
        bsc.paging.queue_sms_page(PendingPage {
            sms: SmsRequest {
                originating_number: "5551234".to_string(),
                text: "pending".to_string(),
                target_address: Some("ESN:0x11111111".to_string()),
                target_subscriber_id: None,
                timeout_ms: Some(60_000),
                destination_number: Some("5559999".to_string()),
                sms_id: None,
                delivery_attempt_id: None,
                a1_tag: None,
                raw_payload: None,
            },
            page_address: MsPageAddress::Esn(0x1111_1111),
            fwd_address: MsAddress::Esn(0x1111_1111),
            pgslot: Some(100),
            slot_cycle_index: 2,
            started_at: Instant::now(),
            timeout: Duration::from_secs(60),
            retry_count: 0,
            next_retry_at: tokio::time::Instant::now(),
            last_target_chip: None,
            page_msg_seq: Some(3),
            page_correlation_id: Some(77),
        });

        bsc.handle_pch_transfer_ack(PchTransferAckEvent {
            correlation_id: Some(77),
            cause: Some(0x07),
            bts_l2_termination: None,
        })
        .await;

        assert!(!bsc.paging.has_pending_sms_page());
    });
}

#[test]
fn rejected_sms_request_warns_and_does_not_page() {
    // BSC no longer updates SMSC state; it just warns and returns.
    // Verify the page-in-progress guard still prevents double paging.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let sms_id = Uuid::new_v4();
        let subscriber_id = Uuid::new_v4();

        let mut bsc = test_bsc_with_max_slot_cycle_index(2);

        bsc.mobiles.push(MobileStation::new_for_test(
            MsAddress::Esn(0x1234_5678),
            Some(0x1234_5678),
            None,
            6,
            MsState::Registered,
            2,
            Some(100),
        ));

        bsc.paging.queue_sms_page(PendingPage {
            sms: SmsRequest {
                originating_number: "5551234".to_string(),
                text: "existing".to_string(),
                target_address: Some("ESN:0x11111111".to_string()),
                target_subscriber_id: Some(subscriber_id),
                timeout_ms: Some(60_000),
                destination_number: Some("5559999".to_string()),
                sms_id: None,
                delivery_attempt_id: None,
                a1_tag: None,
                raw_payload: None,
            },
            page_address: MsPageAddress::Esn(0x1111_1111),
            fwd_address: MsAddress::Esn(0x1111_1111),
            pgslot: Some(100),
            slot_cycle_index: 2,
            started_at: Instant::now(),
            timeout: Duration::from_secs(60),
            retry_count: 0,
            next_retry_at: tokio::time::Instant::now(),
            last_target_chip: None,
            page_msg_seq: None,
            page_correlation_id: None,
        });

        bsc.handle_sms_request(SmsRequest {
            originating_number: "5551234".to_string(),
            text: "pending sms".to_string(),
            target_address: Some("ESN:0x12345678".to_string()),
            target_subscriber_id: Some(subscriber_id),
            timeout_ms: Some(60_000),
            destination_number: Some("5550001".to_string()),
            sms_id: Some(sms_id),
            delivery_attempt_id: None,
            a1_tag: None,
            raw_payload: None,
        });

        // The page queue should still have only the original page
        assert!(
            bsc.paging.has_pending_sms_page(),
            "original page must remain queued"
        );
    });
}

// duplicate_mo_sms_reuses_recent_submission_and_attempt was removed.
// MO SMS is now forwarded to MSC via ADDS Transfer (access) or ADDS Deliver
// (traffic). Deduplication is MSC/SMSC responsibility; BSC no longer
// calls record_or_deliver_mo_sms.

pub struct Frame {
    data: Bitstream,
}

pub struct FrameReader {
    sof: bool,
    bits_remaining: usize,
    data: Vec<u8>,
    message_length: usize,
}

impl FrameReader {
    pub fn new() -> FrameReader {
        FrameReader {
            sof: false,
            bits_remaining: 0,
            data: Vec::new(),
            message_length: 0,
        }
    }

    /// Maximum accumulated message size in bits. The 8-bit MSG_LENGTH
    /// field encodes at most 255 octets = 2040 bits; cap slightly above
    /// that to catch corruption without allocating unboundedly.
    const MAX_MESSAGE_BITS: usize = 2048;

    pub fn process(&mut self, frame: &mut Bitstream) -> Result<Option<Frame>, Error> {
        assert_eq!(32, frame.len());
        let som = frame.read_bits(1)?;

        if som == 1 {
            self.data.clear();
            self.data.extend(frame.bits());
            self.message_length = frame.read_bits(8)? as usize * 8;

            if self.message_length < 38 || self.message_length > Self::MAX_MESSAGE_BITS {
                self.data.clear();
                debug!("skipping invalid message_length={}", self.message_length);
                self.message_length = 0;
            }

            Ok(None)
        } else {
            if self.data.is_empty() || self.message_length == 0 {
                Ok(None)
            } else {
                self.data.extend(frame.bits());

                // Guard against runaway accumulation.
                if self.data.len() > Self::MAX_MESSAGE_BITS {
                    debug!("accumulated data exceeds max, resetting");
                    self.data.clear();
                    self.message_length = 0;
                    return Ok(None);
                }

                if self.data.len() >= self.message_length {
                    let crc = bts_lac::crc30(&Bitstream::new_init(
                        &self.data[0..self.message_length - 30],
                    ));
                    let msg_crc = Bitstream::new_init(
                        &self.data[self.message_length - 30..self.message_length],
                    )
                    .read_bits(30)?;

                    let crc_valid = msg_crc as u32 == crc;
                    debug!("CRC {}", if crc_valid { "GOOD" } else { "BAD" });

                    let result = if crc_valid {
                        Some(Frame {
                            data: Bitstream::new_init(&self.data[8..self.message_length - 30]),
                        })
                    } else {
                        None
                    };

                    self.data.clear();
                    self.message_length = 0;
                    return Ok(result);
                }
                Ok(None)
            }
        }
    }
}

/// Paging Channel Frame Reader that handles SCI (Synchronized Capsule Indicator) field
/// Based on C.S0003-E MAC and C.S0004-E LAC specifications
///
/// Supports both 4800 bps (48 bits per half-frame) and 9600 bps (96 bits per half-frame) rates
/// as specified in the CDMA2000 standards.
pub struct PchFrameReader {
    data: Vec<u8>,
    message_length: usize,
    in_message: bool,
    data_rate: PagingChannelRate,
}

#[derive(Clone, Copy, Debug)]
pub enum PagingChannelRate {
    Rate4800, // 48 bits per half-frame (PCH_FRAME_SIZE=96 ÷ 2)
    Rate9600, // 96 bits per half-frame (PCH_FRAME_SIZE=192 ÷ 2)
}

impl PchFrameReader {
    pub fn new() -> PchFrameReader {
        Self::new_with_rate(PagingChannelRate::Rate9600)
    }

    pub fn new_with_rate(data_rate: PagingChannelRate) -> PchFrameReader {
        PchFrameReader {
            data: Vec::new(),
            message_length: 0,
            in_message: false,
            data_rate,
        }
    }

    fn half_frame_bits(&self) -> usize {
        match self.data_rate {
            PagingChannelRate::Rate4800 => 48, // PCH_FRAME_SIZE=96 ÷ 2
            PagingChannelRate::Rate9600 => 96, // PCH_FRAME_SIZE=192 ÷ 2
        }
    }

    /// Process a paging channel half-frame
    /// - 4800 bps: 48 bits per half-frame (1 SCI bit + 48 payload bits)
    /// - 9600 bps: 96 bits per half-frame (1 SCI bit + 96 payload bits)
    /// Each half-frame starts with SCI (Synchronized Capsule Indicator) bit followed by payload
    pub fn process(&mut self, half_frame: &mut Bitstream) -> Result<Option<Frame>, Error> {
        let expected_bits = self.half_frame_bits();
        assert_eq!(
            expected_bits,
            half_frame.len(),
            "Half-frame length mismatch: expected {} bits for {:?}, got {}",
            expected_bits,
            self.data_rate,
            half_frame.len()
        );

        // Read SCI (Synchronized Capsule Indicator) bit
        let sci = half_frame.read_bits(1)?;
        debug!("SCI: {}", sci);

        if sci == 1 {
            // SCI = 1: Start of synchronized message capsule
            debug!("SCI=1: Starting new synchronized message capsule");
            self.data.clear();
            self.data.extend(half_frame.bits());

            // Read message length from the first 8 bits after SCI
            let mut temp_stream = Bitstream::new_init(half_frame.bits());
            self.message_length = temp_stream.read_bits(8)? as usize * 8;
            debug!("Message length: {} bits", self.message_length);

            if self.message_length < 38 {
                // Minimum: 8-bit length + 30-bit CRC
                debug!("Skipping invalid message length: {}", self.message_length);
                self.data.clear();
                self.in_message = false;
                return Ok(None);
            }

            self.in_message = true;
            Ok(None)
        } else {
            // SCI = 0: Continuation of message or unsynchronized data
            if !self.in_message {
                debug!("SCI=0: Discarding half-frame (no active message)");
                return Ok(None);
            }

            debug!("SCI=0: Continuing message");
            self.data.extend(half_frame.bits());

            // Check if we have enough bits for complete message
            if self.data.len() >= self.message_length {
                debug!(
                    "Complete message received, length: {} bits",
                    self.message_length
                );

                // Calculate and verify CRC30
                let crc = bts_lac::crc30(&Bitstream::new_init(
                    &self.data[0..self.message_length - 30],
                ));
                let msg_crc =
                    Bitstream::new_init(&self.data[self.message_length - 30..self.message_length])
                        .read_bits(30)?;

                debug!("CRC calculated: 0x{:08x}, received: 0x{:08x}", crc, msg_crc);

                let crc_valid = msg_crc as u32 == crc;
                debug!("CRC {}", if crc_valid { "VALID" } else { "INVALID" });

                if !crc_valid {
                    debug!("CRC validation failed, discarding message");
                    self.data.clear();
                    self.in_message = false;
                    return Ok(None);
                }

                // Extract message payload (skip 8-bit length field, exclude 30-bit CRC)
                let frame_data = Frame {
                    data: Bitstream::new_init(&self.data[8..self.message_length - 30]),
                };

                self.data.clear();
                self.in_message = false;

                debug!("Returning valid paging channel frame");
                return Ok(Some(frame_data));
            }

            Ok(None)
        }
    }
}

// ── Welcome SMS tests ────────────────────────────────────────────────
// Welcome SMS is now MSC-owned; BSC only does HLR upsert_mobile_seen.
// The tests below verify the HLR path still fires on registration.

fn build_welcome_test_bsc(
    hlr: Arc<FakeHlrRepository>,
    _sms_tx: mpsc::Sender<SmsRequest>,
    _welcome_cfg: Option<cdma_msc::WelcomeSmsConfig>,
) -> Bsc {
    build_welcome_test_bsc_with_msc(hlr, test_msc_client())
}

fn build_welcome_test_bsc_with_msc(
    hlr: Arc<FakeHlrRepository>,
    msc_client: Arc<dyn crate::a1_edge::MscClient>,
) -> Bsc {
    Bsc::new(Config {
        bts: test_registry(OverheadParameters::default(), None),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: Some(hlr as Arc<dyn HlrRepository>),
        msc_client,
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    })
}

fn fake_hlr_for_welcome(mobile_seen: cdma_hlr::MobileSeenUpsert) -> Arc<FakeHlrRepository> {
    let now = chrono::Utc::now();
    let subscriber_id = Uuid::new_v4();
    Arc::new(FakeHlrRepository {
        subscriber: Subscriber {
            subscriber_id,
            phone_number: "5550001".to_string(),
            display_name: "Test".to_string(),
            status: SubscriberStatus::Active,
            created_at: now,
            updated_at: now,
            number_type: cdma_hlr::model::NumberType::NetworkSpecific,
            number_plan: cdma_hlr::model::NumberPlan::IsdnE164,
            has_ringtone: false,
            ringtone_duration_ms: None,
            prl_override_id: None,
            service_programming_code: None,
            firstchp_override: None,
        },
        binding: RegistrationBinding {
            subscriber_id,
            serving_bs_id: "bsc-test".to_string(),
            state: RegistrationState::Registered,
            imsi: None,
            esn: Some(0x1234_5678),
            meid: None,
            mob_p_rev: Some(6),
            pgslot: Some(1769),
            slot_cycle_index: Some(2),
            last_msg_seq: Some(1),
            last_registered_at: now,
            last_seen_at: now,
            updated_at: now,
        },
        mobile_seen_result: mobile_seen,
        required_meid: None,
        fail_identity_lookup: false,
        binding_writes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    })
}

fn registration_event() -> AccessChannelEvent {
    let mut evt = test_access_event();
    evt.message_id = MessageId::Registration;
    evt.msg_type_name = "Registration Message".to_string();
    evt.msg_seq = Some(1);
    evt.ack_req = true;
    evt.esn = Some(0x1234_5678);
    evt.imsi_m_s1 = Some(0x0091_989e);
    evt.imsi_m_s2 = Some(0x0326);
    evt.imsi_class = Some(0);
    evt.imsi_mcc = Some(310);
    evt.imsi_11_12 = Some(99);
    evt.mob_p_rev = Some(6);
    evt.scm = Some(0x2a);
    evt.slot_cycle_index = Some(2);
    evt
}

async fn drain_hlr_and_apply(bsc: &mut Bsc) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(result) = bsc.access_identity.wakeups.try_recv() {
        bsc.handle_access_identity_wakeup(result).await;
    }
    while let Ok(resolution) = bsc.hlr_result_rx.try_recv() {
        bsc.apply_hlr_resolution(resolution);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
}

#[tokio::test]
async fn registration_only_resolves_display_metadata_in_hlr() {
    let hlr = fake_hlr_for_welcome(cdma_hlr::MobileSeenUpsert {
        is_new: true,
        previous_last_seen_at: None,
    });
    let mut bsc = build_welcome_test_bsc_with_msc(
        hlr.clone(),
        Arc::new(crate::bsc::test_utils::AutoAssignmentMscClient::without_registration_accept()),
    );

    bsc.inject_access_event(registration_event()).await;
    drain_hlr_and_apply(&mut bsc).await;

    assert_eq!(
        bsc.mobiles.tracked_count(),
        1,
        "registration should add a mobile"
    );
    assert!(
        bsc.mobiles[0].phone_number.is_some(),
        "HLR resolution should populate phone_number"
    );
    assert_eq!(
        hlr.binding_writes
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(
        bsc.mobiles[0].registration_status,
        super::mobiles::RegistrationStatus::Pending
    );
}

// F-SCH activation tests using the in-process BTS resource controller.

/// Build a BSC + active SO33 traffic channel with `enable_f_sch=true`.
/// Returns the BSC, a traffic-event receiver (for asserting ESCAM), the
/// shared MS ESN, and the assigned FCH walsh code.
async fn fsch_test_bsc() -> (Bsc, broadcast::Receiver<TrafficEvent>, u32, u8) {
    use std::sync::Arc;
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let (traffic_tx, traffic_rx) = broadcast::channel(32);

    // Force RC3; F-SCH is RC3-only here.
    let mut traffic_assignment = TrafficAssignmentConfig {
        supported_for_rcs: vec![3],
        supported_rev_rcs: vec![3],
        preferred_pairs: vec![crate::config::RcPairConfig::new(3, 3)],
        ..TrafficAssignmentConfig::default()
    };
    traffic_assignment.enable_f_sch = true;

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(test_bts_client(
                walsh_allocator,
                traffic_channels,
                traffic_rx_pool,
                traffic_rx_removals,
            )),
        ),
        traffic_assignment,
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: Some(traffic_tx),
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-fsch-test".to_string(),
        msc_voice_bearer: None,
    });

    // Drive an SO33 origination through the access event path so the
    // mobile lands in TrafficActive with RC3 + p_rev=6 + RC pref including 3.
    let esn: u32 = 0x1234_5678;
    let mut event = test_access_event();
    event.message_id = MessageId::Origination;
    event.msg_type_name = "Origination Message".to_string();
    event.msg_seq = Some(2);
    event.ack_req = true;
    event.esn = Some(esn);
    event.imsi_m_s1 = Some(0x0091_989e);
    event.imsi_m_s2 = Some(0x0326);
    event.imsi_class = Some(0);
    event.imsi_mcc = Some(310);
    event.imsi_11_12 = Some(99);
    event.mob_p_rev = Some(6);
    event.slot_cycle_index = Some(2);
    event.scm = Some(0x2a);
    event.service_option = Some(SERVICE_OPTION_PACKET_DATA_RC3);
    event.for_supported_rcs = vec![1, 2, 3, 4, 5];
    event.rev_supported_rcs = vec![1, 2, 3, 4];
    bsc.inject_access_event(event).await;

    let walsh_code = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("SO33 traffic channel should be assigned")
        .walsh_code;
    bsc.mobiles[0].set_state(MsState::TrafficActive);
    if let Some(tc) = bsc.mobiles[0].traffic_channel.as_mut() {
        tc.channel_state = ChannelState::Active;
    }
    // Capability fields are populated by the access decoder in production
    // but the test access-event injection stops short of that. Set them
    // directly so the F-SCH eligibility predicate sees a fully-capable MS.
    bsc.mobiles[0].mob_p_rev = 6;
    bsc.mobiles[0].for_supported_rcs = vec![1, 2, 3, 4, 5];
    bsc.mobiles[0].for_preferred_rc = Some(3);

    (bsc, traffic_rx, esn, walsh_code)
}

#[tokio::test]
async fn fsch_disabled_flag_leaves_tc_without_w32() {
    // Default config has enable_f_sch=false; the access-event-driven
    // BtsSetup must not include Sch in physical_channels, so the BTS
    // doesn't allocate a W(32) and tc.sch_walsh_code stays None.
    let (bsc, _rx, _walsh) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;
    let stored = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .and_then(|tc| tc.sch_walsh_code);
    assert!(
        stored.is_none(),
        "default-disabled F-SCH must leave tc.sch_walsh_code = None"
    );
}

#[tokio::test]
async fn fsch_eligibility_drops_w32_when_p_rev_below_6() {
    use crate::addressing::ms_eligible_for_fsch_phase1;
    // The eligibility predicate is the gate now (used at allocation time).
    // Confirm a P_REV<6 mobile fails it even with the flag on.
    assert!(
        !ms_eligible_for_fsch_phase1(
            true,
            SERVICE_OPTION_PACKET_DATA_RC3,
            3,
            5,
            Some(3),
            &[1, 2, 3, 4, 5]
        ),
        "MOB_P_REV<6 must fail the F-SCH eligibility gate"
    );
    assert!(
        ms_eligible_for_fsch_phase1(
            true,
            SERVICE_OPTION_PACKET_DATA_RC3,
            3,
            6,
            Some(3),
            &[1, 2, 3, 4, 5]
        ),
        "MOB_P_REV>=6 with SO33+RC3 must pass the gate"
    );
    assert!(
        !ms_eligible_for_fsch_phase1(true, SERVICE_OPTION_SMS, 3, 6, Some(3), &[1, 2, 3, 4, 5]),
        "non-SO33 service options must fail the gate"
    );
    assert!(
        !ms_eligible_for_fsch_phase1(
            false,
            SERVICE_OPTION_PACKET_DATA_RC3,
            3,
            6,
            Some(3),
            &[1, 2, 3, 4, 5]
        ),
        "enable_f_sch=false must fail the gate regardless of mobile"
    );
}

#[tokio::test]
async fn fsch_eligible_so33_call_defers_sch_until_burst_activation() {
    let (bsc, _rx, _esn, _walsh) = fsch_test_bsc().await;
    let stored = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .and_then(|tc| tc.sch_walsh_code);
    assert!(
        stored.is_none(),
        "eligible SO33 + RC3 + P_REV=6 call must defer SCH code allocation until Abis Burst"
    );
}

#[tokio::test]
async fn fsch_activate_commits_burst_and_sends_escam() {
    let (mut bsc, mut traffic_rx, _esn, walsh) = fsch_test_bsc().await;

    let sch_code = bsc
        .try_activate_fsch(TEST_CELL, walsh)
        .await
        .expect("ESCAM-only activation must succeed when tc.sch_walsh_code is set");
    let stored = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .and_then(|tc| tc.sch_walsh_code)
        .expect("burst activation must stamp SCH code");
    assert_eq!(
        sch_code, stored,
        "try_activate_fsch returns the committed SCH code"
    );

    // ESCAM is sent on the F-FCH; it surfaces on the traffic broadcast.
    let mut saw_escam = false;
    while let Ok(event) = traffic_rx.try_recv() {
        if event.mcsb.message_id == MessageId::ExtendedSupplementalChannelAssignment {
            saw_escam = true;
            break;
        }
    }
    assert!(
        saw_escam,
        "ESCAM should be queued on F-FCH after try_activate_fsch"
    );
}

#[tokio::test]
async fn fsch_release_rollback_clears_state_and_frees_code() {
    let (mut bsc, _traffic_rx, _esn, walsh) = fsch_test_bsc().await;

    let profile = cdma_common::sch::Rc3FschProfile::from_rate_bps(
        bsc.config.traffic_assignment.f_sch_rate_bps,
    )
    .unwrap();
    let sch_code = bsc
        .try_activate_fsch(TEST_CELL, walsh)
        .await
        .expect("initial F-SCH activation should succeed");

    bsc.release_fsch_allocation(TEST_CELL, walsh, sch_code, profile, true, "test rollback")
        .await;

    let stored = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .and_then(|tc| tc.sch_walsh_code);
    assert!(
        stored.is_none(),
        "release rollback must clear BSC SCH state"
    );

    let reacquired = bsc
        .try_activate_fsch(TEST_CELL, walsh)
        .await
        .expect("SCH should be allocatable again after rollback release");
    assert_eq!(
        reacquired, sch_code,
        "rollback release should free the original supplemental code"
    );
}

#[tokio::test]
async fn fsch_activate_returns_none_when_no_w32_stamped() {
    let (mut bsc, _rx, walsh) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_PACKET_DATA_RC3).await;
    let result = bsc.try_activate_fsch(TEST_CELL, walsh).await;
    assert!(
        result.is_none(),
        "try_activate_fsch must return None when no W(32) was reserved"
    );
}

/// A P_REV 3 SO32768 call uses RC2 and the requested-service CAM form.
#[tokio::test]
async fn qcelp13k_origination_assigns_rc2_traffic_channel() {
    let traffic_channels: TrafficChannelPool = Arc::new(ChannelRegistry::new());
    let walsh_allocator = Arc::new(Mutex::new(WalshAllocator::new()));
    let traffic_rx_pool = Arc::new(Mutex::new(Vec::new()));
    let traffic_rx_removals = Arc::new(Mutex::new(Vec::new()));
    let bts_client = test_capturing_bts_client(
        walsh_allocator,
        traffic_channels,
        traffic_rx_pool.clone(),
        traffic_rx_removals,
    );

    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: test_msc_client(),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut registration = test_access_event();
    registration.message_id = MessageId::Registration;
    registration.msg_type_name = "Registration Message".to_string();
    registration.msg_seq = Some(1);
    registration.ack_req = true;
    registration.esn = Some(0x1234_5678);
    registration.imsi_m_s1 = Some(0x0091_989e);
    registration.imsi_m_s2 = Some(0x0326);
    registration.imsi_class = Some(0);
    registration.imsi_mcc = Some(310);
    registration.imsi_11_12 = Some(99);
    registration.mob_p_rev = Some(3);
    registration.slot_cycle_index = Some(2);
    registration.scm = Some(0x6a);
    registration.for_supported_rcs = vec![1];
    registration.rev_supported_rcs = vec![1];
    bsc.inject_access_event(registration).await;

    let addr = bsc.mobiles[0].fwd_address.clone();
    bsc.allocate_voice_channel_for_mobile(
        &addr,
        SERVICE_OPTION_QCELP13,
        None,
        1,
        1,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("QCELP-13K voice traffic channel should be assigned");

    let tc = bsc.mobiles[0]
        .traffic_channel
        .as_ref()
        .expect("traffic channel should be assigned");
    assert_eq!(
        (tc.for_rc, tc.rev_rc),
        (2, 2),
        "QCELP-13K must pick RC2/RC2 — neither RC1 nor RC3"
    );
    assert_eq!(tc.rc_label, "RC2");
    assert_eq!(tc.service_option, SERVICE_OPTION_QCELP13);
    assert_eq!(tc.origination_service_option, None);
    assert_eq!(
        tc.service_negotiation_mode,
        ServiceNegotiationMode::ServiceNegotiation
    );
    assert_eq!(
        traffic_rx_pool.lock()[0].assigned_rev_rc,
        2,
        "reverse RX request must be RC2"
    );
    let power = bsc.mobiles.snapshot(bsc.bts())[0]
        .traffic_power
        .clone()
        .expect("RC2 assignment should publish traffic power state");
    assert_eq!(
        (power.forward_radio_config, power.reverse_radio_config),
        (2, 2)
    );

    let messages = bts_client.pch_messages.lock();
    let cam_wire_type = MessageId::ChannelAssignment
        .wire_type(cdma_common::lac::message_types::WireChannel::ForwardCommon)
        .expect("CAM has a forward-common wire type");
    let cam_msg = messages
        .iter()
        .find(|m| {
            m.air_interface_message.as_ref().map(|aim| aim.message_type) == Some(cam_wire_type)
        })
        .expect("CAM should be emitted for P_REV 3 mobile");
    assert!(cam_msg.layer2_ack_request_results.is_none());
    let aim = cam_msg
        .air_interface_message
        .as_ref()
        .expect("CAM carries an air-interface message");
    let mut bits = Bitstream::new_bytes(&aim.message);
    let cam = lac::paging_messages::ChannelAssignmentMessage::from_sdu(&mut bits)
        .expect("CAM should decode");
    assert_eq!(cam.assign_mode, 0b100);
    assert_eq!(cam.default_config, Some(0b001));
    assert_eq!(cam.granted_mode, Some(0b10));
    assert_eq!(cam.bypass_alert_answer, Some(false));
    assert!(!cam.freq_incl);
}

/// ORDER and ORDQ of each captured PCH Order. The Order SDU starts with
/// ORDER(6) and ADD_RECORD_LEN(3), and ORDQ(8) opens the additional record when
/// one is present (C.S0005-E §3.7.2.3.2.7).
fn pch_orders(client: &CapturingNetworkBtsClient) -> Vec<(u8, u8)> {
    client
        .pch_messages
        .lock()
        .iter()
        .filter_map(|message| {
            let aim = message.air_interface_message.as_ref()?;
            let id = MessageId::from_wire(
                cdma_common::lac::message_types::WireChannel::ForwardCommon,
                aim.message_type,
            )?;
            if id != MessageId::Order || aim.message.len() < 2 {
                return None;
            }
            let b = &aim.message;
            let add_record_len = ((b[0] & 0x03) << 1) | (b[1] >> 7);
            let ordq = if add_record_len == 0 {
                0
            } else {
                ((b[1] & 0x7F) << 1) | (b.get(2).copied().unwrap_or(0) >> 7)
            };
            Some((b[0] >> 2, ordq))
        })
        .collect()
}

#[tokio::test]
async fn authenticated_registration_waits_for_the_msc_and_relays_its_reject() {
    const BS_ACK_ORDER: u8 = 0b010000;
    const REGISTRATION_ORDER: u8 = 0b011011;
    const REGISTRATION_REJECTED_ORDQ: u8 = 0b10;

    let bts_client = test_capturing_bts_client(
        Arc::new(Mutex::new(WalshAllocator::new())),
        Arc::new(ChannelRegistry::new()),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(4);
    let msc: Arc<dyn crate::a1_edge::MscClient> = Arc::new(msc_client);
    let mut overhead = OverheadParameters::default();
    overhead.auth_mode = Some(1);
    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            overhead,
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: msc,
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-auth-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut registration = registration_event();
    registration.authentication = Some(cdma_common::events::GlobalChallengeResponse {
        authr: 0x2_1234,
        randc: 0xAB,
        count: 5,
        rand: Some(0xAB00_0001),
    });
    bsc.inject_access_event(registration).await;
    assert_eq!(
        bsc.mobiles[0].registration_status,
        super::mobiles::RegistrationStatus::Pending
    );
    assert_eq!(
        bsc.mobiles.snapshot(&bsc.config.bts)[0].state,
        "Registering"
    );

    let outbound = tokio::time::timeout(Duration::from_secs(1), msc_endpoint.recv_from_bsc())
        .await
        .expect("Location Updating Request should be sent")
        .expect("A1 endpoint should receive it");
    let call_id = outbound.call_id().expect("registration must be correlated");
    let decoded = outbound.decode().unwrap();
    let cli3 = cdma_ios::CompleteLayer3InformationMessage::decode(&decoded.payload).unwrap();
    let lur = cli3
        .layer3_information
        .decode_location_updating_request()
        .unwrap();
    assert_eq!(
        lur.authentication_response_parameter.map(|p| p.signature()),
        Some(0x2_1234)
    );
    assert_eq!(
        lur.authentication_confirmation_parameter.map(|p| p.0),
        Some(0xAB)
    );
    assert_eq!(lur.authentication_parameter_count.map(|p| p.0), Some(5));
    assert_eq!(
        lur.authentication_challenge_parameter
            .and_then(|p| p.rand()),
        Some(0xAB00_0001)
    );
    assert_eq!(pch_orders(&bts_client), vec![(BS_ACK_ORDER, 0)]);

    let reject = cdma_ios::LocationUpdatingRejectMessage {
        reject_cause: cdma_ios::RejectCause(0x03),
    };
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::LocationUpdatingReject,
            reject.encode().unwrap(),
        ),
        Some(call_id),
    ))
    .await;
    assert_eq!(
        pch_orders(&bts_client),
        vec![
            (BS_ACK_ORDER, 0),
            (REGISTRATION_ORDER, REGISTRATION_REJECTED_ORDQ)
        ]
    );
    assert_eq!(
        bsc.mobiles[0].registration_status,
        super::mobiles::RegistrationStatus::Rejected
    );
    assert_eq!(
        bsc.mobiles.snapshot(&bsc.config.bts)[0].state,
        "RegistrationRejected"
    );
    let address = bsc.mobiles[0].fwd_address.clone();
    bsc.mobiles.mark_registered(&address);
    assert_eq!(
        bsc.mobiles.snapshot(&bsc.config.bts)[0].state,
        "RegistrationRejected"
    );
}

fn msc_registration_bsc(
    bts_client: &Arc<CapturingNetworkBtsClient>,
) -> (Bsc, crate::a1_edge::InProcessMscEndpoint) {
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(4);
    let msc: Arc<dyn crate::a1_edge::MscClient> = Arc::new(msc_client);
    let bts = test_registry(
        OverheadParameters::default(),
        Some(bts_client.clone() as Arc<dyn BtsControlClient>),
    );
    let bsc = Bsc::new(Config {
        bts,
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: msc,
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-closed-test".to_string(),
        msc_voice_bearer: None,
    });
    (bsc, msc_endpoint)
}

#[tokio::test]
async fn registration_waits_for_the_msc_and_rejects_on_timeout() {
    const BS_ACK_ORDER: u8 = 0b010000;
    const REGISTRATION_ORDER: u8 = 0b011011;
    const REGISTRATION_REJECTED_ORDQ: u8 = 0b10;

    let bts_client = test_capturing_bts_client(
        Arc::new(Mutex::new(WalshAllocator::new())),
        Arc::new(ChannelRegistry::new()),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let (mut bsc, msc_endpoint) = msc_registration_bsc(&bts_client);
    bsc.inject_access_event(registration_event()).await;
    assert_eq!(
        bsc.mobiles[0].registration_status,
        super::mobiles::RegistrationStatus::Pending
    );
    assert_eq!(
        bsc.mobiles.snapshot(&bsc.config.bts)[0].state,
        "Registering"
    );

    let outbound = tokio::time::timeout(Duration::from_secs(1), msc_endpoint.recv_from_bsc())
        .await
        .expect("Location Updating Request should be sent")
        .expect("A1 endpoint should receive it");
    let call_id = outbound
        .call_id()
        .expect("a held registration is correlated");
    let lur =
        cdma_ios::CompleteLayer3InformationMessage::decode(&outbound.decode().unwrap().payload)
            .unwrap()
            .layer3_information
            .decode_location_updating_request()
            .unwrap();
    assert_eq!(
        lur.authentication_event, None,
        "AUTH = '00' cells do not report missing authentication"
    );
    assert_eq!(
        pch_orders(&bts_client),
        vec![(BS_ACK_ORDER, 0)],
        "only the layer 2 acknowledgment goes out before the MSC answers"
    );

    bsc.expire_pending_registrations();
    assert_eq!(
        pch_orders(&bts_client).len(),
        1,
        "the MSC still has time to answer"
    );
    bsc.expire_pending_registrations_at(
        tokio::time::Instant::now() + super::a1::REGISTRATION_RESULT_TIMEOUT,
    );
    assert_eq!(
        pch_orders(&bts_client),
        vec![
            (BS_ACK_ORDER, 0),
            (REGISTRATION_ORDER, REGISTRATION_REJECTED_ORDQ)
        ]
    );

    let accept = cdma_ios::LocationUpdatingAcceptMessage {
        location_area_identification: None,
    };
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::LocationUpdatingAccept,
            accept.encode().unwrap(),
        ),
        Some(call_id),
    ))
    .await;
    assert_eq!(
        pch_orders(&bts_client).len(),
        2,
        "a late accept cannot reverse the timeout"
    );
    assert_eq!(
        bsc.mobiles[0].registration_status,
        super::mobiles::RegistrationStatus::Rejected
    );
    assert_eq!(
        bsc.mobiles.snapshot(&bsc.config.bts)[0].state,
        "RegistrationRejected"
    );
}

#[tokio::test]
async fn registration_relays_the_msc_accept() {
    const REGISTRATION_ORDER: u8 = 0b011011;

    let bts_client = test_capturing_bts_client(
        Arc::new(Mutex::new(WalshAllocator::new())),
        Arc::new(ChannelRegistry::new()),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let (mut bsc, msc_endpoint) = msc_registration_bsc(&bts_client);
    bsc.inject_access_event(registration_event()).await;
    assert_eq!(
        bsc.mobiles[0].registration_status,
        super::mobiles::RegistrationStatus::Pending
    );
    assert_eq!(
        bsc.mobiles.snapshot(&bsc.config.bts)[0].state,
        "Registering"
    );
    let outbound = tokio::time::timeout(Duration::from_secs(1), msc_endpoint.recv_from_bsc())
        .await
        .unwrap()
        .unwrap();
    let accept = cdma_ios::LocationUpdatingAcceptMessage {
        location_area_identification: None,
    };
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::LocationUpdatingAccept,
            accept.encode().unwrap(),
        ),
        outbound.call_id(),
    ))
    .await;
    assert!(
        pch_orders(&bts_client)
            .iter()
            .any(|(order, ordq)| *order == REGISTRATION_ORDER && *ordq == 0),
        "Registration Accepted Order follows the MSC accept"
    );
    assert_eq!(bsc.mobiles[0].state, MsState::Registered);
    assert_eq!(bsc.mobiles.snapshot(&bsc.config.bts)[0].state, "Registered");
}

#[tokio::test]
async fn undecodable_imsi_registers_with_the_default_imsi() {
    const REGISTRATION_ORDER: u8 = 0b011011;
    const UNPROGRAMMED_ESN: u32 = 0x4CDC_1D09;
    const UNPROGRAMMED_IMSI_M_S1: u32 = 0x00FF_FC9E;
    const UNPROGRAMMED_IMSI_M_S2: u16 = 0x01BC;
    const DEFAULT_IMSI: &str = "000000000003769";

    let bts_client = test_capturing_bts_client(
        Arc::new(Mutex::new(WalshAllocator::new())),
        Arc::new(ChannelRegistry::new()),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let (mut bsc, msc_endpoint) = msc_registration_bsc(&bts_client);
    let mut event = registration_event();
    event.esn = Some(UNPROGRAMMED_ESN);
    event.imsi_m_s1 = Some(UNPROGRAMMED_IMSI_M_S1);
    event.imsi_m_s2 = Some(UNPROGRAMMED_IMSI_M_S2);
    event.imsi_mcc = None;
    event.imsi_11_12 = None;
    bsc.inject_access_event(event).await;

    let outbound = tokio::time::timeout(Duration::from_secs(1), msc_endpoint.recv_from_bsc())
        .await
        .expect("Location Updating Request should be sent")
        .expect("A1 endpoint should receive it");
    let lur =
        cdma_ios::CompleteLayer3InformationMessage::decode(&outbound.decode().unwrap().payload)
            .unwrap()
            .layer3_information
            .decode_location_updating_request()
            .unwrap();
    assert_eq!(
        lur.mobile_identity_imsi,
        cdma_ios::MobileIdentity::Imsi(DEFAULT_IMSI.to_string())
    );
    assert_eq!(
        lur.mobile_identity_esn,
        Some(cdma_ios::MobileIdentity::Esn(UNPROGRAMMED_ESN))
    );
    assert_eq!(bsc.mobiles[0].imsi.as_deref(), Some(DEFAULT_IMSI));
    assert_eq!(bsc.mobiles[0].fwd_address, MsAddress::Esn(UNPROGRAMMED_ESN));

    let accept = cdma_ios::LocationUpdatingAcceptMessage {
        location_area_identification: None,
    };
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::LocationUpdatingAccept,
            accept.encode().unwrap(),
        ),
        outbound.call_id(),
    ))
    .await;
    assert!(
        pch_orders(&bts_client)
            .iter()
            .any(|(order, ordq)| *order == REGISTRATION_ORDER && *ordq == 0),
        "Registration Accepted Order follows the MSC accept"
    );
    assert!(
        bts_client.pch_messages.lock().iter().all(|message| {
            message.mobile_identities
                == [cdma_abis::control::typed::MobileIdentity::Esn(
                    UNPROGRAMMED_ESN,
                )]
        }),
        "every directed message is addressed by ESN"
    );
    assert_eq!(bsc.mobiles[0].state, MsState::Registered);
}

#[tokio::test]
async fn clear_before_assignment_ends_the_mobiles_access_attempt() {
    const INTERCEPT_ORDER: u8 = 0b001001;
    const RELEASE_ORDER: u8 = 0b010101;
    for (leg_role, expected) in [
        (VoiceLegRole::Caller, INTERCEPT_ORDER),
        (VoiceLegRole::Callee, RELEASE_ORDER),
    ] {
        let bts_client = test_capturing_bts_client(
            Arc::new(Mutex::new(WalshAllocator::new())),
            Arc::new(ChannelRegistry::new()),
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        );
        let (mut bsc, _msc_endpoint) = msc_registration_bsc(&bts_client);
        bsc.inject_access_event(registration_event()).await;
        let fwd_address = bsc.mobiles[0].fwd_address.clone();
        let before = pch_orders(&bts_client).len();
        const CALL_ID: u64 = 4242;
        bsc.a1.push_pending_assignment(
            CALL_ID,
            super::a1::PendingA1Assignment {
                fwd_address,
                ack_msg_seq: 0,
                requested_tx_time: None,
                tx_deadline: None,
                kind: PendingA1AssignmentKind::Voice {
                    session_id: uuid::Uuid::new_v4(),
                    leg_role,
                    renegotiate_from_so: None,
                },
                bind_existing_traffic: false,
            },
        );
        bsc.handle_a1_clear_command(
            Some(CALL_ID),
            cdma_ios::ClearCommandMessage {
                cause: cdma_ios::Cause(0x09),
                cause_layer3: None,
            },
        );
        assert_eq!(
            pch_orders(&bts_client)[before..],
            [(expected, 0)],
            "{leg_role:?}"
        );
    }
}

#[test]
fn global_challenge_ies_report_missing_and_mismatched_rand() {
    use super::a1::A1GlobalChallengeIes;
    let mut event = registration_event();
    assert_eq!(
        A1GlobalChallengeIes::from_event(&event, false),
        A1GlobalChallengeIes::default()
    );
    assert_eq!(
        A1GlobalChallengeIes::from_event(&event, true)
            .event
            .map(|e| e.0),
        Some(cdma_ios::AUTHENTICATION_EVENT_PARAMETERS_NOT_RECEIVED)
    );
    event.authentication = Some(cdma_common::events::GlobalChallengeResponse {
        authr: 1,
        randc: 0x11,
        count: 0,
        rand: None,
    });
    let ies = A1GlobalChallengeIes::from_event(&event, true);
    assert!(ies.challenge.is_none());
    assert_eq!(
        ies.event.map(|e| e.0),
        Some(cdma_ios::AUTHENTICATION_EVENT_RANDC_MISMATCH)
    );
}

fn traffic_order_event(
    walsh_code: u8,
    msg_seq: u8,
    order: u8,
    order_specific: Vec<u8>,
) -> AccessChannelEvent {
    let mut event = test_access_event();
    event.message_id = MessageId::Order;
    event.msg_type_name = "Order Message".to_string();
    event.msg_seq = Some(msg_seq);
    event.ack_req = false;
    event.traffic_walsh_code = Some(walsh_code);
    event.order_code = Some(order);
    event.decoded_l3 = Some(AccessMessage::Order(cdma_common::access::OrderMessage {
        header: AccessMessageHeader {
            pd: 1,
            message_id: MessageId::Order,
        },
        order,
        add_record_len: order_specific.len() as u8,
        order_specific,
        remaining_bits: 0,
    }));
    event
}

async fn next_a1_from_bsc(
    endpoint: &crate::a1_edge::InProcessMscEndpoint,
    message_type: cdma_ios::MessageType,
) -> crate::a1_edge::EncodedA1Message {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(1), endpoint.recv_from_bsc())
            .await
            .expect("BSC should send an A1 message")
            .expect("A1 endpoint should receive it");
        if message.message_type() == message_type {
            return message;
        }
    }
}

#[tokio::test]
async fn traffic_ssd_update_is_relayed_between_a1_and_the_mobile() {
    const CALL_ID: u64 = 77;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0]
        .serving_cell
        .expect("test mobile has a serving cell");
    bsc.mobiles
        .update_tc(cell, walsh_code, |_, tc| tc.a1_call_id = Some(CALL_ID));
    while traffic_rx.try_recv().is_ok() {}

    let request = cdma_ios::SsdUpdateRequestMessage {
        authentication_challenge_parameter_randssd: cdma_ios::SsdUpdateChallengeParameter([
            0x04, 0x4d, 0x18, 0xee, 0xaa, 0x05, 0x89, 0x5c,
        ]),
    };
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::SsdUpdateRequest,
            request.encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let ssdum = traffic_rx.try_recv().expect("SSD Update Message on F-TCH");
    assert_eq!(ssdum.mcsb.message_id, MessageId::SsdUpdate);
    assert_eq!(ssdum.sdu_hex.to_lowercase(), "4d18eeaa05895c");

    bsc.inject_access_event(traffic_order_event(
        walsh_code,
        1,
        0b000010,
        vec![0x00, 0xDE, 0xAD, 0xBE, 0xEF],
    ))
    .await;
    let challenge =
        next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::BaseStationChallenge).await;
    assert_eq!(challenge.call_id(), Some(CALL_ID));
    let challenge =
        cdma_ios::BaseStationChallengeMessage::decode(&challenge.decode().unwrap().payload)
            .unwrap();
    assert_eq!(
        challenge.authentication_challenge_parameter_randbs.randbs(),
        Some(0xDEAD_BEEF)
    );

    while traffic_rx.try_recv().is_ok() {}
    let response = cdma_ios::BaseStationChallengeResponseMessage {
        authentication_response_parameter_authbs: cdma_ios::AuthenticationResponseParameter::new(
            cdma_ios::AuthSignatureType::Authbs,
            0x2_ABCD,
        ),
    };
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::BaseStationChallengeResponse,
            response.encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let confirmation = traffic_rx
        .try_recv()
        .expect("BS Challenge Confirmation on F-TCH");
    let order = confirmation.order.expect("an Order");
    assert_eq!(order.order, 0b000010);
    assert_eq!(order.order_specific_fields, vec![0xAA, 0xF3, 0x40]);

    bsc.inject_access_event(traffic_order_event(walsh_code, 2, 0b000011, vec![0x01]))
        .await;
    let result = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::SsdUpdateResponse).await;
    let result =
        cdma_ios::SsdUpdateResponseMessage::decode(&result.decode().unwrap().payload).unwrap();
    assert_eq!(result.cause_layer_3.map(|c| c.cause_value), Some(0x3B));
}

#[tokio::test]
async fn acknowledged_otasp_data_burst_is_reported_delivered() {
    const CALL_ID: u64 = 78;
    const TAG: u32 = 0x8000_000E;
    const MS_ACK_ORDER: u8 = 0b010000;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0]
        .serving_cell
        .expect("test mobile has a serving cell");
    bsc.mobiles
        .update_tc(cell, walsh_code, |_, tc| tc.a1_call_id = Some(CALL_ID));
    while traffic_rx.try_recv().is_ok() {}

    let deliver = cdma_ios::AddsDeliverMessage {
        adds_user_part: cdma_ios::AddsUserPart {
            burst_type: cdma_common::consts::BURST_TYPE_OTASP,
            data: vec![0x04],
        },
        tag: Some(cdma_ios::Tag(TAG)),
    };
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::AddsDeliver,
            deliver.encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let burst = traffic_rx.try_recv().expect("Data Burst on F-TCH");
    assert_eq!(burst.mcsb.message_id, MessageId::DataBurst);

    let mut ack = traffic_order_event(walsh_code, 1, MS_ACK_ORDER, vec![]);
    ack.valid_ack = true;
    ack.ack_seq = Some(burst.mcsb.msg_seq);
    bsc.inject_access_event(ack).await;
    let reply = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::AddsDeliverAck).await;
    let reply = cdma_ios::AddsDeliverAckMessage::decode(&reply.decode().unwrap().payload).unwrap();
    assert_eq!(reply.tag, Some(cdma_ios::Tag(TAG)));
    assert_eq!(
        reply.cause, None,
        "an acknowledged burst is reported delivered"
    );
    assert!(bsc.pending_otasp_dbm.is_empty());
}

#[tokio::test]
async fn private_long_code_request_waits_for_msc_authorization() {
    const LONG_CODE_TRANSITION_REQUEST: u8 = 0b010111;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    const CALL_ID: u64 = 77;
    let cell = bsc.mobiles[0].serving_cell.unwrap();
    bsc.mobiles
        .update_tc(cell, walsh_code, |_, tc| tc.a1_call_id = Some(CALL_ID));
    while traffic_rx.try_recv().is_ok() {}

    bsc.inject_access_event(traffic_order_event(
        walsh_code,
        1,
        LONG_CODE_TRANSITION_REQUEST,
        vec![0x01],
    ))
    .await;
    assert!(traffic_rx.try_recv().is_err());
    let request = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::PrivacyModeComplete).await;
    let request =
        cdma_ios::PrivacyModeCompleteMessage::decode(&request.decode().unwrap().payload).unwrap();
    assert!(request.voice_privacy_request);
    let command = cdma_ios::PrivacyModeCommandMessage {
        encryption_information: cdma_ios::EncryptionInformation::private_long_code(0, false)
            .unwrap(),
    };
    bsc.handle_incoming_a1_message(cdma_ios::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::PrivacyModeCommand,
            command.encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let reply = traffic_rx
        .try_recv()
        .expect("Long Code Transition Request Order on F-TCH");
    let order = reply.order.expect("an Order");
    assert_eq!(order.order, LONG_CODE_TRANSITION_REQUEST);
    assert_eq!(order.ordq, 0x00);
    assert!(order.order_specific_fields.is_empty());
}

#[test]
fn access_event_proto_carries_cave_fields() {
    use crate::grpc::proto;
    let mut event = traffic_order_event(10, 1, 0b000010, vec![0x00, 0xDE, 0xAD, 0xBE, 0xEF]);
    event.authentication = Some(cdma_common::events::GlobalChallengeResponse {
        authr: 0x2_ABCD,
        randc: 0x34,
        count: 3,
        rand: Some(0x34A2_B05F),
    });
    let converted = crate::grpc::to_proto_access_event(&event);
    assert_eq!(
        converted.authentication,
        Some(proto::AccessAuthentication {
            authr: 0x2_ABCD,
            randc: 0x34,
            count: 3,
            rand: Some(0x34A2_B05F),
        })
    );
    match converted.body {
        Some(proto::access_event::Body::Order(order)) => {
            assert_eq!(order.randbs, Some(0xDEAD_BEEF))
        }
        other => panic!("expected an order, got {other:?}"),
    }

    let mut response = test_access_event();
    response.decoded_l3 = Some(AccessMessage::AuthChallengeResponse(
        cdma_common::access::AuthChallengeResponseMessage {
            header: AccessMessageHeader {
                pd: 1,
                message_id: MessageId::AuthChallengeResponse,
            },
            authu: 0x1_2345,
            remaining_bits: 0,
        },
    ));
    assert_eq!(
        crate::grpc::to_proto_access_event(&response).body,
        Some(proto::access_event::Body::AuthChallengeResponse(
            proto::AccessAuthChallengeResponse { authu: 0x1_2345 }
        ))
    );
}

#[tokio::test]
async fn traffic_event_proto_decodes_ssd_update_and_unique_challenge() {
    use crate::grpc::proto;
    const CALL_ID: u64 = 78;
    let (msc_client, _msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0].serving_cell.expect("serving cell");
    bsc.mobiles
        .update_tc(cell, walsh_code, |_, tc| tc.a1_call_id = Some(CALL_ID));
    while traffic_rx.try_recv().is_ok() {}

    let ssd_update = cdma_ios::SsdUpdateRequestMessage {
        authentication_challenge_parameter_randssd: cdma_ios::SsdUpdateChallengeParameter([
            0x04, 0x4d, 0x18, 0xee, 0xaa, 0x05, 0x89, 0x5c,
        ]),
    };
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::SsdUpdateRequest,
            ssd_update.encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let event = traffic_rx.try_recv().expect("SSD Update Message on F-TCH");
    assert_eq!(
        crate::grpc::to_proto_traffic_event(&event).body,
        Some(proto::traffic_event::Body::SsdUpdate(
            proto::ForwardSsdUpdate {
                randssd: 0x4d18_eeaa_0589_5c,
            }
        ))
    );

    let challenge =
        cdma_ios::AuthenticationRequestMessage::Dtap(cdma_ios::AuthenticationRequestDtapMessage {
            authentication_challenge_parameter_randu:
                cdma_ios::AuthenticationChallengeParameter::new(
                    cdma_ios::RandomNumberType::Randu,
                    0xAB_CDEF,
                ),
        });
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::AuthenticationRequest,
            challenge.encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let event = traffic_rx
        .try_recv()
        .expect("Authentication Challenge Message on F-TCH");
    assert_eq!(
        crate::grpc::to_proto_traffic_event(&event).body,
        Some(proto::traffic_event::Body::AuthChallenge(
            proto::ForwardAuthenticationChallenge {
                randu: 0xAB_CDEF,
                gen_cmea_key: false,
            }
        ))
    );
}

#[tokio::test]
async fn implicit_registration_is_not_reported_separately_when_auth_is_required() {
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let msc: Arc<dyn crate::a1_edge::MscClient> = Arc::new(msc_client);
    let mut overhead = OverheadParameters::default();
    overhead.auth_mode = Some(1);
    let bts_client = test_capturing_bts_client(
        Arc::new(Mutex::new(WalshAllocator::new())),
        Arc::new(ChannelRegistry::new()),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            overhead,
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: msc,
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-implicit-test".to_string(),
        msc_voice_bearer: None,
    });

    let mut page_response = registration_event();
    page_response.message_id = MessageId::PageResponse;
    page_response.decoded_l3 = None;
    page_response.authentication = Some(cdma_common::events::GlobalChallengeResponse {
        authr: 0x2_1234,
        randc: 0xAB,
        count: 5,
        rand: Some(0xAB00_0001),
    });
    bsc.inject_access_event(page_response).await;
    tokio::task::yield_now().await;

    while let Ok(Some(message)) =
        tokio::time::timeout(Duration::from_millis(200), msc_endpoint.recv_from_bsc()).await
    {
        assert!(
            message.call_id().is_some(),
            "no uncorrelated Location Updating Request for an implicit registration"
        );
    }
}

#[tokio::test]
async fn handset_privacy_request_schedules_private_mask_only_after_accepted_response() {
    use cdma_common::phy::long_code_privacy::{
        LONG_CODE_RESPONSE_PRIVATE, LONG_CODE_TRANSITION_ORDER, LongCodePrivacy,
    };
    const CALL_ID: u64 = 77;
    const PRIVATE_MASK: u64 = 0x147_80cc_b8df;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0].serving_cell.expect("serving cell");
    let public_mask =
        cdma_common::phy::long_code::LongCodeGenerator::new_traffic_channel(0x8085_7e58).mask();
    let privacy = Arc::new(LongCodePrivacy::new(public_mask, PRIVATE_MASK));
    bsc.mobiles.update_tc(cell, walsh_code, |_, tc| {
        tc.long_code_privacy = Some(privacy.clone());
        tc.a1_call_id = Some(CALL_ID);
    });
    while traffic_rx.try_recv().is_ok() {}
    bsc.inject_access_event(traffic_order_event(
        walsh_code,
        1,
        LONG_CODE_TRANSITION_ORDER,
        vec![1],
    ))
    .await;
    assert!(privacy.pending().is_none());
    assert!(traffic_rx.try_recv().is_err());
    let request = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::PrivacyModeComplete).await;
    assert!(
        cdma_ios::PrivacyModeCompleteMessage::decode(&request.decode().unwrap().payload)
            .unwrap()
            .voice_privacy_request
    );
    let command = cdma_ios::PrivacyModeCommandMessage {
        encryption_information: cdma_ios::EncryptionInformation::private_long_code(
            PRIVATE_MASK,
            true,
        )
        .unwrap(),
    };
    bsc.handle_incoming_a1_message(cdma_ios::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::PrivacyModeCommand,
            command.encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let reply = traffic_rx.try_recv().expect("private transition request");
    assert_eq!(reply.order.as_ref().unwrap().ordq, 1);
    assert_ne!(
        u8::from_str_radix(&reply.sdu_hex[..2], 16).unwrap() & 0x80,
        0
    );
    let transition = privacy.pending().expect("explicit action time pending");
    assert_eq!(privacy.mask_at(transition.action_chip), public_mask);
    bsc.inject_access_event(traffic_order_event(
        walsh_code,
        2,
        LONG_CODE_TRANSITION_ORDER,
        vec![LONG_CODE_RESPONSE_PRIVATE],
    ))
    .await;
    assert!(privacy.pending().is_none());
    assert_eq!(privacy.status_at(transition.action_chip - 1), "pending");
    assert_eq!(privacy.mask_at(transition.action_chip - 1), public_mask);
    assert_eq!(privacy.status_at(transition.action_chip), "private");
    assert_eq!(privacy.mask_at(transition.action_chip), PRIVATE_MASK);
}

#[tokio::test]
async fn rejected_privacy_request_keeps_the_call_on_public_code() {
    use cdma_common::phy::long_code_privacy::{
        LONG_CODE_TRANSITION_ORDER, LongCodePrivacy, MOBILE_STATION_REJECT_ORDER,
    };
    const PRIVATE_MASK: u64 = 0x147_80cc_b8df;
    const REJECT_UNSUPPORTED_CAPABILITY: u8 = 0b00000110;
    const PRIVATE_REQUEST: u8 = 1;
    let (msc_client, _msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, _traffic_rx, walsh_code) = test_bsc_with_active_traffic_channel_and_msc_client(
        SERVICE_OPTION_QCELP13,
        Arc::new(msc_client),
    )
    .await;
    let cell = bsc.mobiles[0].serving_cell.expect("serving cell");
    let privacy = Arc::new(LongCodePrivacy::new(
        cdma_common::phy::long_code::LongCodeGenerator::new_traffic_channel(0x8085_7e58).mask(),
        PRIVATE_MASK,
    ));
    bsc.mobiles.update_tc(cell, walsh_code, |_, tc| {
        tc.long_code_privacy = Some(privacy.clone());
    });
    bsc.request_long_code_transition(cell, walsh_code, true);
    assert!(privacy.pending().is_some());
    let order_wire = MessageId::Order
        .wire_type(cdma_common::lac::message_types::WireChannel::ForwardDedicated)
        .unwrap();
    bsc.inject_access_event(traffic_order_event(
        walsh_code,
        2,
        MOBILE_STATION_REJECT_ORDER,
        vec![
            REJECT_UNSUPPORTED_CAPABILITY,
            order_wire,
            LONG_CODE_TRANSITION_ORDER,
            PRIVATE_REQUEST,
            0,
        ],
    ))
    .await;
    assert!(privacy.pending().is_none());
    let tc = bsc.mobiles.get_traffic_channel(cell, walsh_code).unwrap();
    assert!(tc.privacy_report_at.is_none());
    assert!(!tc.is_releasing());
    assert_eq!(privacy.status_at(u64::MAX), "public");
}

#[tokio::test]
async fn meid_response_requires_recent_query_and_matching_cell() {
    use super::meid::{MeidQueryChannel, PendingMeidQuery};
    use cdma_common::access::status_records::INFO_RECORD_MEID;
    use cdma_common::access::{AccessInfoRecord, StatusResponseMessage};
    use std::time::Instant;

    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    let mut hlr = fake_hlr_for_welcome(cdma_hlr::MobileSeenUpsert {
        is_new: false,
        previous_last_seen_at: None,
    });
    Arc::get_mut(&mut hlr).unwrap().required_meid = Some("00123456789ABC".to_string());
    let subscriber_id = hlr.subscriber.subscriber_id;
    bsc.config.hlr_repo = Some(hlr);
    let mut registration = test_registration_event_with_esn(0x8041_8ec6, 1);
    registration.scm = Some(0x38);
    bsc.inject_access_event(registration.clone()).await;
    drain_hlr_and_apply(&mut bsc).await;
    assert!(bsc.mobiles[0].subscriber_id.is_none());
    let addr = bsc.mobiles[0].fwd_address.clone();
    bsc.mobiles.update(&addr, |mobile| mobile.meid_query = None);
    let mut response = registration;
    response.mob_p_rev = None;
    response.slot_cycle_index = None;
    response.decoded_l3 = Some(AccessMessage::StatusResponse(StatusResponseMessage {
        header: AccessMessageHeader {
            pd: 1,
            message_id: MessageId::StatusResponse,
        },
        qual_info_type: 0,
        qual_info: vec![],
        records: vec![AccessInfoRecord {
            record_type: INFO_RECORD_MEID,
            data: vec![0x70, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xc0],
        }],
        remaining_bits: 0,
    }));
    bsc.handle_meid_response(&addr, &response);
    assert!(bsc.mobiles[0].meid.is_none());
    bsc.mobiles.update(&addr, |mobile| {
        mobile.meid_query = Some(PendingMeidQuery {
            sent_at: Instant::now() - Duration::from_secs(61),
            channel: MeidQueryChannel::Paging,
        })
    });
    bsc.handle_meid_response(&addr, &response);
    assert!(bsc.mobiles[0].meid.is_none());
    bsc.mobiles.update(&addr, |mobile| {
        mobile.meid_query = Some(PendingMeidQuery {
            sent_at: Instant::now(),
            channel: MeidQueryChannel::Paging,
        })
    });
    let cell = response.cell;
    response.cell = Some(cdma_common::events::AccessCellId {
        cell: 99,
        sector: 99,
    });
    bsc.handle_meid_response(&addr, &response);
    assert!(bsc.mobiles[0].meid.is_none());
    response.cell = cell;
    let esn = response.esn;
    response.esn = Some(0x1234_5678);
    bsc.handle_meid_response(&addr, &response);
    assert!(bsc.mobiles[0].meid.is_none());
    response.esn = esn;
    bsc.handle_meid_response(&addr, &response);
    assert_eq!(bsc.mobiles[0].meid.as_deref(), Some("00123456789ABC"));
    assert!(bsc.mobiles[0].meid_query.is_none());
    drain_hlr_and_apply(&mut bsc).await;
    drain_hlr_and_apply(&mut bsc).await;
    assert_eq!(bsc.mobiles[0].subscriber_id, Some(subscriber_id));
    assert_eq!(bsc.mobiles[0].phone_number.as_deref(), Some("5550001"));
    bsc.mobiles.update(&addr, |mobile| {
        mobile.subscriber_id = None;
        mobile.phone_number = None;
    });
    let registration = test_registration_event_with_esn(0x8041_8ec6, 2);
    bsc.resolve_subscriber_from_hlr(&registration, &addr);
    drain_hlr_and_apply(&mut bsc).await;
    assert_eq!(bsc.mobiles[0].subscriber_id, Some(subscriber_id));
}

fn cold_meid_bsc() -> (
    Bsc,
    crate::a1_edge::InProcessMscEndpoint,
    Arc<FakeHlrRepository>,
) {
    let mut hlr = fake_hlr_for_welcome(cdma_hlr::MobileSeenUpsert {
        is_new: false,
        previous_last_seen_at: None,
    });
    Arc::get_mut(&mut hlr).unwrap().required_meid = Some("00123456789abc".to_string());
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config.bts = test_registry(
        OverheadParameters {
            auth_mode: Some(1),
            ..Default::default()
        },
        Some(idle_test_bts_client()),
    );
    bsc.access_tx = AccessTx::new(bsc.config.bts.clone());
    bsc.config.hlr_repo = Some(hlr.clone());
    let (client, endpoint) = crate::a1_edge::InProcessMscClient::pair(16);
    let client = Arc::new(client);
    bsc.config.msc_client = client.clone();
    bsc.a1.msc_client = client;
    (bsc, endpoint, hlr)
}

fn meid_access_response(original: &AccessChannelEvent) -> AccessChannelEvent {
    let mut event = original.clone();
    event.message_id = MessageId::ExtStatusResponse;
    event.msg_seq = Some(original.msg_seq.unwrap_or_default() + 1);
    event.authentication = None;
    event.mob_p_rev = None;
    event.slot_cycle_index = None;
    event.decoded_l3 = Some(AccessMessage::StatusResponse(
        cdma_common::access::StatusResponseMessage {
            header: AccessMessageHeader {
                pd: 1,
                message_id: MessageId::StatusResponse,
            },
            qual_info_type: 0,
            qual_info: vec![],
            records: vec![cdma_common::access::AccessInfoRecord {
                record_type: cdma_common::access::status_records::INFO_RECORD_MEID,
                data: vec![0x70, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xc0],
            }],
            remaining_bits: 0,
        },
    ));
    event
}

async fn process_identity_wakeup(bsc: &mut Bsc) {
    let result = tokio::time::timeout(Duration::from_secs(1), bsc.access_identity.wakeups.recv())
        .await
        .unwrap()
        .unwrap();
    bsc.handle_access_identity_wakeup(result).await;
}

#[tokio::test]
async fn cold_registration_discovers_meid_before_a1_with_and_without_authr() {
    for authentication in [
        None,
        Some(cdma_common::events::GlobalChallengeResponse {
            authr: 0x2_1234,
            randc: 0xab,
            count: 5,
            rand: Some(0xab00_0001),
        }),
    ] {
        let (mut bsc, endpoint, hlr) = cold_meid_bsc();
        let mut event = registration_event();
        event.scm = Some(0x38);
        event.authentication = authentication;
        event.receive_time = Some(chrono::Utc::now());
        let addr = bsc.extract_fwd_address(&event).unwrap();
        bsc.inject_access_event(event.clone()).await;
        process_identity_wakeup(&mut bsc).await;
        assert!(bsc.access_identity.is_pending(&addr, event.cell));
        let query = bsc.mobiles.get(&addr).unwrap().meid_query.unwrap().sent_at;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), endpoint.recv_from_bsc())
                .await
                .is_err()
        );
        bsc.mobiles.update(&addr, |ms| {
            ms.last_access_activity = Some(Instant::now() - Duration::from_secs(11))
        });
        bsc.inject_access_event(event.clone()).await;
        assert_eq!(
            bsc.mobiles.get(&addr).unwrap().meid_query.unwrap().sent_at,
            query
        );
        bsc.inject_access_event(meid_access_response(&event)).await;
        process_identity_wakeup(&mut bsc).await;
        assert!(!bsc.access_identity.is_pending(&addr, event.cell));
        let message = tokio::time::timeout(Duration::from_secs(1), endpoint.recv_from_bsc())
            .await
            .unwrap()
            .unwrap();
        let cli3 =
            cdma_ios::CompleteLayer3InformationMessage::decode(&message.decode().unwrap().payload)
                .unwrap();
        let request = cli3
            .layer3_information
            .decode_location_updating_request()
            .unwrap();
        assert_eq!(
            request.slot_cycle_index,
            event.slot_cycle_index.map(cdma_ios::SlotCycleIndex)
        );
        assert!(request.classmark_information_type_2.is_some());
        assert_eq!(
            request.mobile_identity_meid,
            super::a1::meid_identity_from_hex("00123456789ABC")
        );
        assert_eq!(
            request
                .authentication_response_parameter
                .map(|value| value.signature()),
            authentication.map(|value| value.authr)
        );
        assert_eq!(
            request
                .authentication_challenge_parameter
                .and_then(|value| value.rand()),
            authentication.and_then(|value| value.rand)
        );
        assert_eq!(
            request.authentication_parameter_count.map(|value| value.0),
            authentication.map(|value| value.count)
        );
        drain_hlr_and_apply(&mut bsc).await;
        assert_eq!(
            bsc.mobiles.get(&addr).unwrap().subscriber_id,
            Some(hlr.subscriber.subscriber_id)
        );
        assert_eq!(
            hlr.binding_writes
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(10), endpoint.recv_from_bsc())
                .await
                .is_err()
        );
        let mut warm = event.clone();
        warm.msg_seq = Some(3);
        assert!(!bsc.defer_access_for_identity(&warm));
    }
}

#[tokio::test]
async fn subscriber_dependent_access_procedures_share_meid_discovery() {
    for message_id in [
        MessageId::Origination,
        MessageId::PageResponse,
        MessageId::Reconnect,
        MessageId::CallRecoveryRequest,
        MessageId::DataBurst,
    ] {
        let (mut bsc, endpoint, _) = cold_meid_bsc();
        let mut event = registration_event();
        event.message_id = message_id;
        event.scm = Some(0x38);
        event.authentication = None;
        let addr = bsc.extract_fwd_address(&event).unwrap();
        bsc.inject_access_event(event.clone()).await;
        process_identity_wakeup(&mut bsc).await;
        assert!(
            bsc.access_identity.is_pending(&addr, event.cell),
            "{message_id:?}"
        );
        assert!(bsc.mobiles.get(&addr).unwrap().meid_query.is_some());
        assert!(
            tokio::time::timeout(Duration::from_millis(10), endpoint.recv_from_bsc())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn meid_discovery_timeout_resumes_existing_policy_once_and_ignores_late_reply() {
    let (mut bsc, endpoint, _) = cold_meid_bsc();
    let mut event = registration_event();
    event.scm = Some(0x38);
    let addr = bsc.extract_fwd_address(&event).unwrap();
    bsc.inject_access_event(event.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    bsc.expire_access_identities(bsc.access_identity.next_deadline().unwrap())
        .await;
    assert!(!bsc.access_identity.is_pending(&addr, event.cell));
    assert!(bsc.mobiles.get(&addr).unwrap().meid_query.is_none());
    assert!(recv_a1_with_timeout(&endpoint).await.is_some());
    bsc.inject_access_event(meid_access_response(&event)).await;
    assert!(bsc.mobiles.get(&addr).unwrap().meid.is_none());
    assert!(
        tokio::time::timeout(Duration::from_millis(10), endpoint.recv_from_bsc())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn newer_access_and_cell_detach_cancel_stale_identity_lookup() {
    let (mut bsc, endpoint, _) = cold_meid_bsc();
    let mut event = registration_event();
    event.scm = Some(0x38);
    event.cell = Some(AccessCellId { cell: 1, sector: 1 });
    let addr = bsc.extract_fwd_address(&event).unwrap();
    bsc.inject_access_event(event.clone()).await;
    tokio::task::yield_now().await;
    event.msg_seq = Some(2);
    bsc.inject_access_event(event.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    assert!(bsc.access_identity.is_pending(&addr, event.cell));
    bsc.handle_cell_detached(event.cell.unwrap()).await;
    while let Ok(result) = bsc.access_identity.wakeups.try_recv() {
        bsc.handle_access_identity_wakeup(result).await;
    }
    assert!(!bsc.access_identity.is_pending(&addr, event.cell));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), endpoint.recv_from_bsc())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn cold_origination_and_page_response_resume_with_original_authentication() {
    for message_id in [MessageId::Origination, MessageId::PageResponse] {
        let (mut bsc, endpoint, _) = cold_meid_bsc();
        let mut event = registration_event();
        event.message_id = message_id;
        event.scm = Some(0x38);
        event.service_option = Some(SERVICE_OPTION_QCELP13);
        event.for_supported_rcs = vec![3];
        event.rev_supported_rcs = vec![3];
        event.authentication = Some(cdma_common::events::GlobalChallengeResponse {
            authr: 0x2_1234,
            randc: 0xab,
            count: 5,
            rand: Some(0xab00_0001),
        });
        let addr = bsc.extract_fwd_address(&event).unwrap();
        if message_id == MessageId::Origination {
            let mut origination = test_origination_l3(SERVICE_OPTION_QCELP13, 1);
            if let AccessMessage::Origination(message) = &mut origination {
                message.digits = vec![2, 2, 2, 2];
                message.num_fields = 4;
            }
            event.decoded_l3 = Some(origination);
        } else {
            let imsi = bsc.derive_registration_imsi(&event);
            bsc.paging.queue_voice_page(PendingVoicePage {
                session_id: Uuid::new_v4(),
                page_address: MsPageAddress::ImsiS {
                    imsi_m_s1: event.imsi_m_s1.unwrap(),
                    imsi_m_s2: event.imsi_m_s2.unwrap(),
                    mcc: event.imsi_mcc,
                    imsi_11_12: event.imsi_11_12,
                },
                fwd_address: addr.clone(),
                pgslot: Some(100),
                slot_cycle_index: 2,
                started_at: Instant::now(),
                timeout: Duration::from_secs(10),
                retry_count: 0,
                next_retry_at: tokio::time::Instant::now(),
                last_target_chip: None,
                service_option: SERVICE_OPTION_QCELP13,
                leg_role: VoiceLegRole::Callee,
                a1_tag: Some(cdma_ios::Tag(9)),
                a1_call_id: Some(42),
                imsi,
                page_msg_seq: Some(5),
                page_correlation_id: Some(55),
            });
        }
        bsc.inject_access_event(event.clone()).await;
        process_identity_wakeup(&mut bsc).await;
        bsc.inject_access_event(meid_access_response(&event)).await;
        process_identity_wakeup(&mut bsc).await;
        let encoded = tokio::time::timeout(Duration::from_secs(1), endpoint.recv_from_bsc())
            .await
            .unwrap()
            .unwrap();
        let decoded = encoded.decode().unwrap();
        if message_id == MessageId::Origination {
            let cli3 =
                cdma_ios::CompleteLayer3InformationMessage::decode(&decoded.payload).unwrap();
            let request = cli3.layer3_information.decode_cm_service_request().unwrap();
            assert_eq!(
                request.mobile_identity_meid,
                super::a1::meid_identity_from_hex("00123456789ABC")
            );
            assert_eq!(
                request
                    .authentication_response_parameter
                    .map(|value| value.signature()),
                Some(0x2_1234)
            );
            assert_eq!(
                request
                    .authentication_challenge_parameter
                    .and_then(|value| value.rand()),
                Some(0xab00_0001)
            );
        } else {
            assert_eq!(decoded.message_type, cdma_ios::MessageType::PagingResponse);
            assert_eq!(encoded.call_id(), Some(42));
            let response = cdma_ios::PagingResponseMessage::decode_a1(&decoded.payload).unwrap();
            assert_eq!(
                response.mobile_identity_meid,
                super::a1::meid_identity_from_hex("00123456789ABC")
            );
            assert_eq!(
                response
                    .authentication_response_parameter
                    .map(|value| value.signature()),
                Some(0x2_1234)
            );
            assert_eq!(
                response
                    .authentication_challenge_parameter
                    .and_then(|value| value.rand()),
                Some(0xab00_0001)
            );
        }
        assert!(!bsc.access_identity.is_pending(&addr, event.cell));
        assert_eq!(bsc.mobiles.get(&addr).unwrap().last_msg_seq, 2);
        assert_eq!(
            bsc.mobiles.get(&addr).unwrap().registration_status,
            super::mobiles::RegistrationStatus::Unregistered
        );
        bsc.handle_a1_clear_command(
            encoded.call_id(),
            cdma_ios::ClearCommandMessage {
                cause: cdma_ios::Cause(0x09),
                cause_layer3: None,
            },
        );
        bsc.mobiles.mark_registered(&addr);
        assert_eq!(
            bsc.mobiles.snapshot(&bsc.config.bts)[0].state,
            "NotRegistered"
        );
    }
}

#[tokio::test]
async fn cold_access_sms_resumes_with_meid_and_original_payload() {
    let (mut bsc, endpoint, _) = cold_meid_bsc();
    let mut event = registration_event();
    event.scm = None;
    event.mob_p_rev = None;
    event.message_id = MessageId::DataBurst;
    event.burst_type = Some(cdma_common::consts::BURST_TYPE_SMS);
    event.data_burst_fields = Some(vec![
        0x00, 0x00, 0x02, 0x10, 0x02, 0x04, 0x05, 0x01, 0x95, 0x54, 0x48, 0x80, 0x06, 0x01, 0x84,
        0x08, 0x18, 0x00, 0x03, 0x20, 0x0A, 0x90, 0x01, 0x05, 0x10, 0x1C, 0x8D, 0x3A, 0x40, 0x0A,
        0x01, 0x40, 0x0E, 0x07, 0x05, 0x48, 0xBB, 0x49, 0xB1, 0x34, 0x80,
    ]);
    event.authentication = Some(cdma_common::events::GlobalChallengeResponse {
        authr: 0x2_1234,
        randc: 0xab,
        count: 5,
        rand: Some(0xab00_0001),
    });
    bsc.inject_access_event(event.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    bsc.inject_access_event(meid_access_response(&event)).await;
    process_identity_wakeup(&mut bsc).await;
    let encoded = tokio::time::timeout(Duration::from_secs(1), endpoint.recv_from_bsc())
        .await
        .unwrap()
        .unwrap();
    let decoded = encoded.decode().unwrap();
    assert_eq!(decoded.message_type, cdma_ios::MessageType::AddsTransfer);
    let transfer = cdma_ios::AddsTransferMessage::decode(&decoded.payload).unwrap();
    assert_eq!(
        transfer.mobile_identity_meid,
        super::a1::meid_identity_from_hex("00123456789ABC")
    );
    assert_eq!(
        transfer.adds_user_part.data,
        event.data_burst_fields.unwrap()
    );
    assert_eq!(
        transfer
            .authentication_response_parameter
            .map(|value| value.signature()),
        Some(0x2_1234)
    );
    assert_eq!(
        transfer
            .authentication_challenge_parameter
            .and_then(|value| value.rand()),
        Some(0xab00_0001)
    );
}

#[tokio::test]
async fn meid_discovery_does_not_require_an_available_hlr() {
    let (mut bsc, endpoint, hlr) = cold_meid_bsc();
    let mut failed = (*hlr).clone();
    failed.fail_identity_lookup = true;
    bsc.config.hlr_repo = Some(Arc::new(failed));
    let mut event = registration_event();
    event.scm = Some(0x38);
    let addr = bsc.extract_fwd_address(&event).unwrap();
    bsc.inject_access_event(event.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    assert!(bsc.access_identity.is_pending(&addr, event.cell));
    assert!(bsc.mobiles.get(&addr).unwrap().meid_query.is_some());
    bsc.inject_access_event(meid_access_response(&event)).await;
    process_identity_wakeup(&mut bsc).await;
    assert!(!bsc.access_identity.is_pending(&addr, event.cell));
    assert!(recv_a1_with_timeout(&endpoint).await.is_some());
}

#[tokio::test]
async fn data_bursts_survive_new_registration_and_share_meid_discovery() {
    let (mut bsc, endpoint, _) = cold_meid_bsc();
    let mut event = registration_event();
    event.scm = Some(0x38);
    event.message_id = MessageId::DataBurst;
    event.burst_type = Some(cdma_common::consts::BURST_TYPE_OTASP);
    event.data_burst_fields = Some(vec![1, 2, 3]);
    let addr = bsc.extract_fwd_address(&event).unwrap();
    bsc.inject_access_event(event.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    let query = bsc.mobiles.get(&addr).unwrap().meid_query.unwrap().sent_at;
    event.msg_seq = Some(2);
    event.data_burst_fields = Some(vec![4, 5, 6]);
    bsc.inject_access_event(event.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    assert_eq!(
        bsc.mobiles.get(&addr).unwrap().meid_query.unwrap().sent_at,
        query
    );
    event.message_id = MessageId::Registration;
    event.msg_seq = Some(3);
    bsc.inject_access_event(event.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    bsc.inject_access_event(meid_access_response(&event)).await;
    process_identity_wakeup(&mut bsc).await;
    process_identity_wakeup(&mut bsc).await;
    process_identity_wakeup(&mut bsc).await;
    let mut payloads = Vec::new();
    let mut registrations = 0;
    for _ in 0..3 {
        let encoded = tokio::time::timeout(Duration::from_secs(1), endpoint.recv_from_bsc())
            .await
            .unwrap()
            .unwrap();
        let decoded = encoded.decode().unwrap();
        if decoded.message_type == cdma_ios::MessageType::CompleteLayer3Information {
            registrations += 1;
            continue;
        }
        let transfer = cdma_ios::AddsTransferMessage::decode(&decoded.payload).unwrap();
        assert_eq!(
            transfer.mobile_identity_meid,
            super::a1::meid_identity_from_hex("00123456789ABC")
        );
        payloads.push(transfer.adds_user_part.data);
    }
    assert_eq!(registrations, 1);
    payloads.sort();
    assert_eq!(payloads, vec![vec![1, 2, 3], vec![4, 5, 6]]);
    assert!(!bsc.access_identity.is_pending(&addr, event.cell));
}

#[tokio::test]
async fn release_cancels_pending_call_and_status_reject_resumes_registration() {
    const REJECT_UNSUPPORTED_CAPABILITY: u8 = 0b00000110;
    for order_code in [
        RELEASE_ORDER_CODE,
        traffic_signaling::reverse_order_code::MOBILE_STATION_REJECT,
    ] {
        let (mut bsc, endpoint, _) = cold_meid_bsc();
        let mut original = registration_event();
        original.scm = Some(0x38);
        let addr = bsc.extract_fwd_address(&original).unwrap();
        bsc.inject_access_event(original.clone()).await;
        process_identity_wakeup(&mut bsc).await;
        let mut order = original;
        order.message_id = MessageId::Order;
        order.msg_seq = Some(2);
        order.order_code = Some(order_code);
        order.decoded_l3 = Some(AccessMessage::Order(cdma_common::access::OrderMessage {
            header: AccessMessageHeader {
                pd: 1,
                message_id: MessageId::Order,
            },
            order: order_code,
            add_record_len: 2,
            order_specific: vec![
                REJECT_UNSUPPORTED_CAPABILITY,
                MessageId::StatusRequest
                    .wire_type(cdma_common::lac::message_types::WireChannel::ForwardCommon)
                    .unwrap(),
            ],
            remaining_bits: 0,
        }));
        bsc.inject_access_event(order.clone()).await;
        assert!(!bsc.access_identity.is_pending(&addr, order.cell));
        assert!(bsc.mobiles.get(&addr).unwrap().meid_query.is_none());
        let result = recv_a1_with_timeout(&endpoint).await;
        if order_code == RELEASE_ORDER_CODE {
            assert!(result.is_none());
        } else {
            assert_eq!(
                result.unwrap().0,
                cdma_ios::MessageType::CompleteLayer3Information
            );
        }
    }
}

#[tokio::test]
async fn changed_hardware_does_not_reuse_meid_or_subscriber_cache() {
    let (mut bsc, endpoint, _) = cold_meid_bsc();
    let mut original = registration_event();
    original.scm = Some(0x38);
    original.meid = Some("00123456789ABC".to_string());
    let addr = bsc.extract_fwd_address(&original).unwrap();
    bsc.inject_access_event(original.clone()).await;
    assert!(recv_a1_with_timeout(&endpoint).await.is_some());
    let stale = tokio::time::timeout(Duration::from_secs(1), bsc.hlr_result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    bsc.mobiles.update(&addr, |mobile| {
        mobile.subscriber_id = stale.subscriber_id;
        mobile.phone_number = stale.phone_number.clone();
    });
    let mut replacement = original;
    replacement.esn = Some(0x8765_4321);
    replacement.meid = None;
    bsc.inject_access_event(replacement.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    bsc.apply_hlr_resolution(stale);
    let mobile = bsc.mobiles.get(&addr).unwrap();
    assert!(mobile.meid.is_none());
    assert!(mobile.subscriber_id.is_none());
    let query = mobile.meid_query.unwrap().sent_at;
    bsc.inject_access_event(replacement).await;
    assert_eq!(
        bsc.mobiles.get(&addr).unwrap().meid_query.unwrap().sent_at,
        query
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(10), endpoint.recv_from_bsc())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn meid_discovery_is_independent_of_subscriber_matching() {
    let (mut bsc, endpoint, hlr) = cold_meid_bsc();
    let mut esn_provisioned = (*hlr).clone();
    esn_provisioned.required_meid = None;
    bsc.config.hlr_repo = Some(Arc::new(esn_provisioned));
    let mut event = registration_event();
    event.scm = Some(0x38);
    let addr = bsc.extract_fwd_address(&event).unwrap();
    bsc.inject_access_event(event.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    assert!(bsc.access_identity.is_pending(&addr, event.cell));
    assert!(bsc.mobiles.get(&addr).unwrap().meid_query.is_some());
    bsc.inject_access_event(meid_access_response(&event)).await;
    process_identity_wakeup(&mut bsc).await;
    assert!(!bsc.access_identity.is_pending(&addr, event.cell));
    assert!(recv_a1_with_timeout(&endpoint).await.is_some());
    event.msg_seq = Some(2);
    assert!(!bsc.defer_access_for_identity(&event));
}

#[tokio::test]
async fn deferred_registration_retains_ingress_auth_policy_during_enrollment() {
    for original_auth_mode in [0, 1] {
        let (mut bsc, endpoint, _) = cold_meid_bsc();
        let cell = bsc.config.bts.in_service()[0].clone();
        cell.set_auth_mode(original_auth_mode);
        let mut event = registration_event();
        event.scm = Some(0x38);
        event.authentication = None;
        bsc.inject_access_event(event.clone()).await;
        process_identity_wakeup(&mut bsc).await;
        cell.set_auth_mode(1 - original_auth_mode);
        bsc.inject_access_event(meid_access_response(&event)).await;
        process_identity_wakeup(&mut bsc).await;
        let message = tokio::time::timeout(Duration::from_secs(1), endpoint.recv_from_bsc())
            .await
            .unwrap()
            .unwrap();
        let cli3 =
            cdma_ios::CompleteLayer3InformationMessage::decode(&message.decode().unwrap().payload)
                .unwrap();
        let request = cli3
            .layer3_information
            .decode_location_updating_request()
            .unwrap();
        assert_eq!(
            request.authentication_event.is_some(),
            original_auth_mode != 0
        );
        assert!(request.authentication_response_parameter.is_none());
        assert!(bsc.dispatch_auth_required.is_none());
        assert_eq!(
            bsc.access_authentication_required(&event),
            original_auth_mode == 0
        );
    }
}

#[tokio::test]
async fn identity_status_request_replaces_held_registration_ack() {
    let (mut bsc, _endpoint, _) = cold_meid_bsc();
    let mut event = registration_event();
    event.scm = Some(0x38);
    bsc.inject_access_event(event).await;
    assert!(bsc.access_tx.next_held_bs_ack_due().is_some());
    process_identity_wakeup(&mut bsc).await;
    assert!(bsc.mobiles[0].meid_query.is_some());
    assert!(bsc.access_tx.next_held_bs_ack_due().is_none());
}

#[tokio::test]
async fn held_access_ack_falls_back_without_extending_original_deadline() {
    let (mut bsc, _endpoint, _) = cold_meid_bsc();
    let client = test_capturing_bts_client(
        Arc::new(Mutex::new(WalshAllocator::new())),
        Arc::new(ChannelRegistry::new()),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    bsc.config.bts = test_registry(OverheadParameters::default(), Some(client.clone()));
    bsc.access_tx = AccessTx::new(bsc.config.bts.clone());
    let mut event = registration_event();
    event.scm = Some(0x38);
    let addr = bsc.extract_fwd_address(&event).unwrap();
    bsc.inject_access_event(event.clone()).await;
    let due = bsc.access_tx.next_held_bs_ack_due().unwrap();
    assert!(pch_orders(&client).is_empty());
    bsc.access_tx
        .hold_bs_ack_order(event.cell, &addr, event.msg_seq.unwrap(), None, None);
    assert_eq!(bsc.access_tx.next_held_bs_ack_due(), Some(due));
    bsc.access_tx.send_due_bs_acks(due);
    assert_eq!(pch_orders(&client), vec![(ACKNOWLEDGMENT_ORDER_CODE, 0)]);
    assert!(bsc.access_tx.next_held_bs_ack_due().is_none());
}

#[tokio::test]
async fn meid_response_ack_is_combined_with_msc_registration_result() {
    const REGISTRATION_ACCEPTED_ORDER: u8 = 0b011011;
    let (mut bsc, endpoint, _) = cold_meid_bsc();
    let client = test_capturing_bts_client(
        Arc::new(Mutex::new(WalshAllocator::new())),
        Arc::new(ChannelRegistry::new()),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    bsc.config.bts = test_registry(
        OverheadParameters {
            auth_mode: Some(1),
            ..Default::default()
        },
        Some(client.clone()),
    );
    bsc.access_tx = AccessTx::new(bsc.config.bts.clone());
    let mut event = registration_event();
    event.scm = Some(0x38);
    bsc.inject_access_event(event.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    assert!(pch_orders(&client).is_empty());
    bsc.inject_access_event(meid_access_response(&event)).await;
    process_identity_wakeup(&mut bsc).await;
    let request = tokio::time::timeout(Duration::from_secs(1), endpoint.recv_from_bsc())
        .await
        .unwrap()
        .unwrap();
    assert!(bsc.access_tx.next_held_bs_ack_due().is_some());
    assert!(pch_orders(&client).is_empty());
    let response = cdma_ios::LocationUpdatingAcceptMessage {
        location_area_identification: None,
    };
    bsc.handle_incoming_a1_message(cdma_ios::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::LocationUpdatingAccept,
            response.encode().unwrap(),
        ),
        request.call_id(),
    ))
    .await;
    assert!(bsc.access_tx.next_held_bs_ack_due().is_none());
    assert_eq!(pch_orders(&client), vec![(REGISTRATION_ACCEPTED_ORDER, 0)]);
}

#[tokio::test]
async fn cold_origination_starts_meid_discovery() {
    let (mut bsc, _, _) = cold_meid_bsc();
    let mut event = registration_event();
    event.message_id = MessageId::Origination;
    event.scm = Some(0x38);
    let addr = bsc.extract_fwd_address(&event).unwrap();
    assert!(bsc.defer_access_for_identity(&event));
    process_identity_wakeup(&mut bsc).await;
    assert!(bsc.access_identity.is_pending(&addr, event.cell));
    assert!(bsc.mobiles.get(&addr).unwrap().meid_query.is_some());
}

#[tokio::test]
async fn origination_replacing_registration_refreshes_meid_query() {
    let (mut bsc, _, _) = cold_meid_bsc();
    let mut registration = registration_event();
    registration.scm = Some(0x38);
    let addr = bsc.extract_fwd_address(&registration).unwrap();
    bsc.inject_access_event(registration.clone()).await;
    process_identity_wakeup(&mut bsc).await;
    let first_query = bsc.mobiles.get(&addr).unwrap().meid_query.unwrap().sent_at;
    let mut origination = registration;
    origination.message_id = MessageId::Origination;
    origination.msg_seq = Some(origination.msg_seq.unwrap_or_default() + 1);
    assert!(bsc.defer_access_for_identity(&origination));
    process_identity_wakeup(&mut bsc).await;
    let second_query = bsc.mobiles.get(&addr).unwrap().meid_query.unwrap().sent_at;
    assert!(second_query > first_query);
    assert!(bsc.access_identity.is_pending(&addr, origination.cell));
    assert!(bsc.defer_access_for_identity(&origination));
    process_identity_wakeup(&mut bsc).await;
    assert_eq!(
        bsc.mobiles.get(&addr).unwrap().meid_query.unwrap().sent_at,
        second_query
    );
}

#[tokio::test]
async fn otapa_on_packet_traffic_releases_data_before_paging() {
    for packet_service in [SERVICE_OPTION_PACKET_DATA, SERVICE_OPTION_PACKET_DATA_RC3] {
        let (mut bsc, mut events, walsh) =
            test_bsc_with_active_traffic_channel(packet_service).await;
        bsc.mobiles[0].mob_p_rev = 6;
        bsc.mobiles[0].subscriber_id = Some(Uuid::new_v4());
        bsc.mobiles[0].phone_number = Some("5551234567".to_string());
        bsc.mobiles[0].traffic_channel.as_mut().unwrap().a1_call_id = Some(42);
        while events.try_recv().is_ok() {}
        let address = bsc.mobiles[0].fwd_address.clone();
        for _ in 0..2 {
            bsc.start_bs_voice_call_for_mobile(
                &address,
                cdma_common::consts::SERVICE_OPTION_OTASP,
                Some(cdma_ios::Tag(77)),
                Some(77),
                None,
            );
        }
        assert_eq!(bsc.voice.deferred_pages_after_release.len(), 1);
        let deferred = &bsc.voice.deferred_pages_after_release[0];
        assert_eq!(
            deferred.service_option,
            cdma_common::consts::SERVICE_OPTION_OTASP
        );
        assert_eq!(deferred.a1_call_id, Some(77));
        assert!(!bsc.paging.has_pending_voice_page());
        let traffic = bsc.mobiles[0].traffic_channel.as_ref().unwrap();
        assert!(traffic.is_releasing());
        assert_eq!(traffic.a1_call_id, Some(42));
        assert_eq!(traffic.voice_service_option, None);
        let messages: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(messages.iter().any(|event| {
            event
                .order
                .as_ref()
                .is_some_and(|order| order.order == RELEASE_ORDER_CODE)
        }));
        assert!(messages.iter().all(|event| event.service_request.is_none()));
        complete_traffic_release_guard(&mut bsc, walsh).await;
        assert!(bsc.mobiles[0].traffic_channel().is_none());
        assert!(bsc.voice.deferred_pages_after_release.is_empty());
        assert!(bsc.paging.pending_voice_page_for_address(&address));
    }
}

#[tokio::test]
async fn fresh_otapa_service_connect_has_no_primary_user_traffic() {
    let (mut bsc, mut events, walsh) =
        test_bsc_with_active_traffic_channel(cdma_common::consts::SERVICE_OPTION_OTASP).await;
    while events.try_recv().is_ok() {}
    bsc.send_service_connect(TEST_CELL, walsh, 0).unwrap();
    let connect = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| event.service_connect)
        .unwrap();
    assert_eq!(connect.connections.len(), 1);
    assert_eq!(
        connect.connections[0].service_option,
        cdma_common::consts::SERVICE_OPTION_OTASP
    );
    assert_eq!(connect.connections[0].for_traffic, 0);
    assert_eq!(connect.connections[0].rev_traffic, 0);
    assert!(connect.for_sch_config.is_none());
}

#[tokio::test]
async fn implicit_registration_waits_for_assignment_and_preserves_prior_status() {
    use super::mobiles::RegistrationStatus;

    for message_id in [MessageId::Origination, MessageId::PageResponse] {
        for prior_status in [
            None,
            Some(RegistrationStatus::Accepted),
            Some(RegistrationStatus::Rejected),
        ] {
            let bts_client = test_capturing_bts_client(
                Arc::new(Mutex::new(WalshAllocator::new())),
                Arc::new(ChannelRegistry::new()),
                Arc::new(Mutex::new(Vec::new())),
                Arc::new(Mutex::new(Vec::new())),
            );
            let (mut bsc, msc_endpoint) = msc_registration_bsc(&bts_client);
            let mut event = registration_event();
            event.message_id = message_id;
            if let Some(status) = prior_status {
                super::access::AccessService.ensure_registered(&mut bsc, &event);
                bsc.mobiles[0].registration_status = status;
            }
            super::access::AccessService.ensure_registered(&mut bsc, &event);
            let expected = prior_status.unwrap_or(RegistrationStatus::Unregistered);
            assert_eq!(bsc.mobiles[0].registration_status, expected);
            assert!(
                tokio::time::timeout(Duration::from_millis(10), msc_endpoint.recv_from_bsc())
                    .await
                    .is_err()
            );

            const CALL_ID: u64 = 4242;
            let address = bsc.mobiles[0].fwd_address.clone();
            let pending = || super::a1::PendingA1Assignment {
                fwd_address: address.clone(),
                ack_msg_seq: 0,
                requested_tx_time: None,
                tx_deadline: None,
                kind: PendingA1AssignmentKind::Voice {
                    session_id: uuid::Uuid::new_v4(),
                    leg_role: if message_id == MessageId::Origination {
                        VoiceLegRole::Caller
                    } else {
                        VoiceLegRole::Callee
                    },
                    renegotiate_from_so: None,
                },
                bind_existing_traffic: false,
            };
            bsc.a1.push_pending_assignment(CALL_ID, pending());
            bsc.handle_a1_clear_command(
                Some(CALL_ID),
                cdma_ios::ClearCommandMessage {
                    cause: cdma_ios::Cause(0x09),
                    cause_layer3: None,
                },
            );
            assert_eq!(bsc.mobiles[0].registration_status, expected);
            if prior_status.is_none() {
                assert_eq!(
                    bsc.mobiles.snapshot(&bsc.config.bts)[0].state,
                    "NotRegistered"
                );
            }
            bsc.a1.push_pending_assignment(CALL_ID, pending());
            bsc.handle_incoming_a1_message(test_assignment_request_message(CALL_ID, 1, 3))
                .await;
            assert_eq!(
                bsc.mobiles[0].registration_status,
                RegistrationStatus::Accepted
            );
        }
    }
}

#[tokio::test]
async fn first_access_message_records_access_delay_for_a_new_mobile() {
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    let mut event = test_registration_event_with_esn(0x1234_5678, 0);
    event.access_signal.serving_one_way_delay_100ns = Some(7);
    super::access::AccessService.ensure_registered(&mut bsc, &event);
    let reading = bsc.mobiles[0]
        .access_delay
        .as_ref()
        .expect("access delay from the first access message");
    assert_eq!(reading.cell, TEST_CELL);
    assert_eq!(reading.one_way_delay_100ns, 7);
}

#[tokio::test]
async fn traffic_activity_does_not_extend_common_channel_duplicate_lifetime() {
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    let mut event = test_registration_event_with_esn(0x1234_5678, 0);
    super::access::AccessService.ensure_registered(&mut bsc, &event);
    let address = bsc.mobiles[0].fwd_address.clone();
    let last_access = Instant::now();
    bsc.mobiles[0].last_access_activity = Some(last_access);
    let now = last_access + access::ACCESS_INACTIVITY_TIMEOUT + Duration::from_millis(1);
    bsc.record_mobile_activity(&address, &event, now);
    assert_eq!(bsc.mobiles[0].last_activity, Some(now));
    assert_eq!(bsc.mobiles[0].last_access_activity, Some(last_access));
    let mut access = AccessService::new();
    assert!(matches!(
        access.handle_known_mobile_msg_seq(&mut bsc.mobiles[0], &event, now),
        access::AccessDuplicateDecision::NewSdu
    ));
    assert!(matches!(
        access.handle_known_mobile_msg_seq(&mut bsc.mobiles[0], &event, now),
        access::AccessDuplicateDecision::Duplicate { .. }
    ));
    event.msg_seq = Some(1);
    assert!(matches!(
        access.handle_known_mobile_msg_seq(&mut bsc.mobiles[0], &event, now),
        access::AccessDuplicateDecision::NewSdu
    ));
}

#[tokio::test]
async fn cam_and_ecam_mark_common_channel_inactive_before_next_access() {
    for mob_p_rev in [3, 6] {
        let mut bsc = test_bsc_with_max_slot_cycle_index(2);
        let mut event = test_registration_event_with_esn(0x1234_5678, 0);
        event.mob_p_rev = Some(mob_p_rev);
        super::access::AccessService.ensure_registered(&mut bsc, &event);
        let address = bsc.mobiles[0].fwd_address.clone();
        let now = Instant::now();
        bsc.mobiles[0].last_access_activity = Some(now);
        bsc.mobiles[0].access_msg_seq_rcvd[0] = true;
        let params = bsc.serving_params(&address);
        bsc.traffic_assignment
            .send_channel_assignment(
                &mut bsc.mobiles,
                &bsc.access_tx,
                &params,
                &bsc.config.traffic_assignment,
                &address,
                0,
                10,
                Some((1, 1)),
                None,
                None,
            )
            .unwrap();
        assert_eq!(bsc.mobiles[0].last_access_activity, None);
        let mut access = AccessService::new();
        event.msg_seq = Some(2);
        assert!(matches!(
            access.handle_known_mobile_msg_seq(&mut bsc.mobiles[0], &event, now),
            access::AccessDuplicateDecision::NewSdu
        ));
        event.msg_seq = Some(0);
        assert!(matches!(
            access.handle_known_mobile_msg_seq(&mut bsc.mobiles[0], &event, now),
            access::AccessDuplicateDecision::NewSdu
        ));
        assert!(matches!(
            access.handle_known_mobile_msg_seq(&mut bsc.mobiles[0], &event, now),
            access::AccessDuplicateDecision::Duplicate { .. }
        ));
    }
}

#[test]
fn packet_imsi_uses_serving_cell_overhead_and_preserves_explicit_digits() {
    use cdma_common::paging::{imsi_11_12_from_digits, imsi_s_to_digits_checked, mcc_from_digits};

    let bsc = test_bsc_with_max_slot_cycle_index(2);
    let mut event = test_access_event();
    event.imsi_class = Some(0);
    event.imsi_m_s1 = Some(0x91989e);
    event.imsi_m_s2 = Some(0x326);
    let short =
        imsi_s_to_digits_checked(event.imsi_m_s1.unwrap(), event.imsi_m_s2.unwrap()).unwrap();

    for (cell, mcc, middle) in [
        (TEST_CELL, "310", "00"),
        (AccessCellId { cell: 2, sector: 1 }, "311", "02"),
    ] {
        let mut params = BtsCellParams::from_overhead(OverheadParameters::default());
        params.cell = cell;
        params.mcc = mcc_from_digits(mcc).unwrap();
        params.imsi_11_12 = imsi_11_12_from_digits(middle).unwrap();
        bsc.config.bts.enroll(params, None, None).unwrap();
        event.cell = Some(cell);
        event.imsi_mcc = None;
        event.imsi_11_12 = None;
        assert_eq!(
            bsc.derive_registration_imsi(&event),
            Some(format!("{mcc}{middle}{short}"))
        );

        event.imsi_mcc = mcc_from_digits("312");
        event.imsi_11_12 = imsi_11_12_from_digits("03");
        assert_eq!(
            bsc.derive_registration_imsi(&event),
            Some(format!("31203{short}"))
        );
    }
}

fn broadcast_test_bsc(
    base_ids: &[u16],
    msc: Arc<crate::bsc::test_utils::RecordingMscClient>,
) -> (Bsc, Vec<Arc<CapturingBtsClient>>) {
    let registry = BtsRegistry::new();
    let mut clients = Vec::new();
    for base_id in base_ids {
        let overhead = OverheadParameters {
            base_id: *base_id,
            ..OverheadParameters::default()
        };
        let entry = registry
            .enroll(BtsCellParams::from_overhead(overhead), None, None)
            .expect("distinct cells enroll");
        let client = Arc::new(CapturingBtsClient::default());
        entry.set_control(client.clone() as Arc<dyn BtsControlClient>);
        clients.push(client);
    }
    let bsc = Bsc::new(Config {
        bts: registry,
        traffic_assignment: TrafficAssignmentConfig::default(),
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: msc,
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-test".to_string(),
        msc_voice_bearer: None,
    });
    (bsc, clients)
}

fn broadcast_page(
    tag: u32,
    cells: Option<cdma_ios::CellIdentifierList>,
) -> (cdma_ios::AddsPageMessage, cdma_ios::BroadcastAddress) {
    let address = cdma_ios::BroadcastAddress {
        priority: 3,
        message_id: 5,
        zone_id: 0,
        service: cdma_common::sms_broadcast::service_category::CMAS_EXTREME,
        language: 1,
    };
    let page = cdma_ios::AddsPageMessage {
        mobile_identity: cdma_ios::MobileIdentity::BroadcastAddress(address),
        adds_user_part: cdma_ios::AddsUserPart {
            burst_type: cdma_common::consts::BURST_TYPE_SMS,
            data: vec![0x01, 0x01, 0x02, 0x10, 0x01],
        },
        tag: Some(cdma_ios::Tag(tag)),
        cell_identifier_list: cells,
        slot_cycle_index: None,
    };
    (page, address)
}

async fn settle_spawned_acks() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn broadcast_adds_page_reaches_every_cell_and_is_acknowledged() {
    let msc = Arc::new(crate::bsc::test_utils::RecordingMscClient::new());
    let (mut bsc, clients) = broadcast_test_bsc(&[11, 12], msc.clone());
    let (page, address) = broadcast_page(77, None);

    bsc.handle_broadcast_page(page, address);
    settle_spawned_acks().await;

    for client in &clients {
        let messages = client.pch_messages.lock();
        assert_eq!(messages.len(), 1);
        let pch = &messages[0];
        assert!(matches!(
            pch.mobile_identities.as_slice(),
            [cdma_abis::control::typed::MobileIdentity::BroadcastAddress(a)]
                if a.message_id == 5 && a.service == address.service
        ));
        assert!(pch.layer2_ack_request_results.is_none());
        let aim = pch.air_interface_message.as_ref().expect("air message");
        assert_eq!(
            Some(aim.message_type),
            MessageId::DataBurst.wire_type(WireChannel::ForwardCommon)
        );
    }
    let acks = msc.adds_page_acks();
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].tag, Some(cdma_ios::Tag(77)));
    assert_eq!(acks[0].cause, None);
    assert_eq!(
        acks[0].mobile_identity,
        cdma_ios::MobileIdentity::BroadcastAddress(address)
    );
}

#[tokio::test]
async fn broadcast_reaches_a_mobile_on_a_traffic_channel() {
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel(SERVICE_OPTION_QCELP13).await;
    while traffic_rx.try_recv().is_ok() {}
    let (page, address) = broadcast_page(82, None);
    let payload = page.adds_user_part.data.clone();

    bsc.handle_broadcast_page(page, address);

    let bursts: Vec<_> = std::iter::from_fn(|| traffic_rx.try_recv().ok())
        .filter(|event| event.walsh_code == walsh_code)
        .filter_map(|event| event.data_burst)
        .collect();
    assert_eq!(bursts.len(), 1);
    assert_eq!(bursts[0].burst_type, cdma_common::consts::BURST_TYPE_SMS);
    assert_eq!(bursts[0].fields, payload);
}

#[tokio::test]
async fn broadcast_cell_identifier_list_limits_the_cells() {
    let msc = Arc::new(crate::bsc::test_utils::RecordingMscClient::new());
    let (mut bsc, clients) = broadcast_test_bsc(&[11, 12], msc.clone());
    let list = cdma_ios::CellIdentifierList::Cells(vec![cdma_ios::CellId {
        cell: 12,
        sector: 1,
    }]);
    let (page, address) = broadcast_page(78, Some(list));

    bsc.handle_broadcast_page(page, address);
    settle_spawned_acks().await;

    assert!(clients[0].pch_messages.lock().is_empty());
    assert_eq!(clients[1].pch_messages.lock().len(), 1);
    assert_eq!(msc.adds_page_acks()[0].cause, None);
}

#[tokio::test]
async fn broadcast_retransmission_is_acknowledged_without_a_second_send() {
    let msc = Arc::new(crate::bsc::test_utils::RecordingMscClient::new());
    let (mut bsc, clients) = broadcast_test_bsc(&[11], msc.clone());

    let (page, address) = broadcast_page(79, None);
    bsc.handle_broadcast_page(page.clone(), address);
    bsc.handle_broadcast_page(page, address);
    settle_spawned_acks().await;

    assert_eq!(clients[0].pch_messages.lock().len(), 1);
    let acks = msc.adds_page_acks();
    assert_eq!(acks.len(), 2);
    assert!(acks.iter().all(|ack| ack.cause.is_none()));
}

#[tokio::test]
async fn broadcast_without_a_matching_cell_is_refused_with_a_cause() {
    let msc = Arc::new(crate::bsc::test_utils::RecordingMscClient::new());
    let (mut bsc, clients) = broadcast_test_bsc(&[11], msc.clone());
    let list = cdma_ios::CellIdentifierList::Cells(vec![cdma_ios::CellId {
        cell: 40,
        sector: 1,
    }]);
    let (page, address) = broadcast_page(80, Some(list));

    bsc.handle_broadcast_page(page, address);
    settle_spawned_acks().await;

    assert!(clients[0].pch_messages.lock().is_empty());
    let acks = msc.adds_page_acks();
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].cause, Some(cdma_ios::Cause(0x21)));
}

fn traffic_flash_event(walsh_code: u8, msg_seq: u8, keypad: &str) -> AccessChannelEvent {
    let mut event = test_access_event();
    event.message_id = MessageId::FlashWithInfo;
    event.msg_type_name = "Flash With Information Message".to_string();
    event.msg_seq = Some(msg_seq);
    event.ack_req = true;
    event.traffic_walsh_code = Some(walsh_code);
    event.order_code = None;
    let records = if keypad.is_empty() {
        Vec::new()
    } else {
        vec![cdma_common::access::AccessInfoRecord {
            record_type: cdma_common::lac::info_records::ReverseInfoRecordType::KeypadFacility
                as u8,
            data: keypad.as_bytes().to_vec(),
        }]
    };
    event.decoded_l3 = Some(AccessMessage::FlashWithInfo(
        cdma_common::access::FlashWithInfoMessage {
            header: AccessMessageHeader {
                pd: 1,
                message_id: MessageId::FlashWithInfo,
            },
            con_ref: None,
            records,
            remaining_bits: 0,
        },
    ));
    event
}

async fn no_a1_of_type(
    endpoint: &crate::a1_edge::InProcessMscEndpoint,
    message_type: cdma_ios::MessageType,
) -> bool {
    while let Ok(Some(message)) =
        tokio::time::timeout(Duration::from_millis(200), endpoint.recv_from_bsc()).await
    {
        if message.message_type() == message_type {
            return false;
        }
    }
    true
}

#[tokio::test]
async fn reverse_flash_is_relayed_once_to_the_msc() {
    const CALL_ID: u64 = 91;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0].serving_cell.unwrap();
    bsc.mobiles
        .update_tc(cell, walsh_code, |_, tc| tc.a1_call_id = Some(CALL_ID));
    while traffic_rx.try_recv().is_ok() {}

    bsc.inject_access_event(traffic_flash_event(walsh_code, 3, "5551234"))
        .await;
    let flash = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::FlashWithInformation).await;
    assert_eq!(flash.call_id(), Some(CALL_ID));
    let flash =
        cdma_ios::FlashWithInformationMessage::decode(&flash.decode().unwrap().payload).unwrap();
    let records = flash.ms_information_records.expect("records relayed");
    assert_eq!(records.records.len(), 1);
    assert_eq!(records.records[0].record_type, 0x03);
    assert_eq!(records.records[0].content, b"5551234");

    bsc.inject_access_event(traffic_flash_event(walsh_code, 3, "5551234"))
        .await;
    assert!(
        no_a1_of_type(&msc_endpoint, cdma_ios::MessageType::FlashWithInformation).await,
        "a duplicate MSG_SEQ is not relayed again"
    );

    bsc.inject_access_event(traffic_flash_event(walsh_code, 4, ""))
        .await;
    let bare = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::FlashWithInformation).await;
    let bare =
        cdma_ios::FlashWithInformationMessage::decode(&bare.decode().unwrap().payload).unwrap();
    assert_eq!(bare, cdma_ios::FlashWithInformationMessage::default());
}

fn call_waiting_flash(tag: Option<u32>) -> cdma_ios::FlashWithInformationMessage {
    cdma_ios::FlashWithInformationMessage {
        tag: tag.map(cdma_ios::Tag),
        ms_information_records: Some(cdma_ios::MsInformationRecords {
            records: vec![cdma_ios::MsInformationRecord {
                record_type: 0x05,
                content: vec![0x02, 0x40],
            }],
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn forward_flash_is_acknowledged_after_the_layer_2_ack() {
    const CALL_ID: u64 = 92;
    const TAG: u32 = 0x8000_0007;
    const MS_ACK_ORDER: u8 = 0b010000;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0].serving_cell.unwrap();
    bsc.mobiles
        .update_tc(cell, walsh_code, |_, tc| tc.a1_call_id = Some(CALL_ID));
    while traffic_rx.try_recv().is_ok() {}

    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::FlashWithInformation,
            call_waiting_flash(Some(TAG)).encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let fwim = traffic_rx.try_recv().expect("FWIM on F-TCH");
    assert_eq!(fwim.mcsb.message_id, MessageId::FlashWithInfo);
    assert!(fwim.mcsb.ack_req);
    assert_eq!(
        fwim.flash_with_info.as_ref().map(|m| m.records.len()),
        Some(1)
    );

    let mut ack = traffic_order_event(walsh_code, 1, MS_ACK_ORDER, vec![]);
    ack.valid_ack = true;
    ack.ack_seq = Some(fwim.mcsb.msg_seq);
    bsc.inject_access_event(ack).await;
    let reply = next_a1_from_bsc(
        &msc_endpoint,
        cdma_ios::MessageType::FlashWithInformationAck,
    )
    .await;
    let reply =
        cdma_ios::FlashWithInformationAckMessage::decode(&reply.decode().unwrap().payload).unwrap();
    assert_eq!(reply.tag, cdma_ios::Tag(TAG));
    assert!(bsc.pending_forward_flash.is_empty());
}

#[tokio::test]
async fn feature_notification_reaches_a_mobile_on_a_traffic_channel_as_a_flash() {
    const IMSI: &str = "310990071372140";
    const TAG: u32 = 0x56;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    bsc.mobiles[0].imsi = Some(IMSI.to_string());
    let cell = bsc.mobiles[0].serving_cell.unwrap();
    while traffic_rx.try_recv().is_ok() {}
    let waiting = cdma_common::lac::paging_messages::InformationRecord::message_waiting(
        cdma_common::lac::paging_messages::MessageWaitingRecord { msg_count: 4 },
    );
    let records = cdma_common::lac::InfoRecordList(vec![waiting.clone()]);

    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::FeatureNotification,
            cdma_ios::FeatureNotificationMessage {
                mobile_identity: cdma_ios::MobileIdentity::Imsi(IMSI.to_string()),
                tag: Some(cdma_ios::Tag(TAG)),
                cell_identifier_list: None,
                slot_cycle_index: None,
                ms_information_records: cdma_ios::info_records::ms_information_records(&records),
                is2000_mobile_capabilities: None,
                protocol_revision: None,
            }
            .encode()
            .unwrap(),
        ),
    ))
    .await;

    let flash = std::iter::from_fn(|| traffic_rx.try_recv().ok())
        .find_map(|event| event.flash_with_info)
        .expect("FWIM on F-TCH");
    assert_eq!(flash.records.0, vec![waiting]);
    let msg_seq = bsc.pending_forward_flash[&(cell, walsh_code)][0].msg_seq;

    bsc.complete_forward_flash(cell, walsh_code, msg_seq);
    let ack = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::FeatureNotificationAck).await;
    let ack =
        cdma_ios::FeatureNotificationAckMessage::decode(&ack.decode().unwrap().payload).unwrap();
    assert_eq!(ack.tag, cdma_ios::Tag(TAG));
    assert_eq!(
        ack.mobile_identity,
        cdma_ios::MobileIdentity::Imsi(IMSI.to_string())
    );
}

#[tokio::test]
async fn unacknowledged_forward_flash_is_retransmitted_then_dropped() {
    const CALL_ID: u64 = 93;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0].serving_cell.unwrap();
    bsc.mobiles
        .update_tc(cell, walsh_code, |_, tc| tc.a1_call_id = Some(CALL_ID));
    while traffic_rx.try_recv().is_ok() {}

    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::FlashWithInformation,
            call_waiting_flash(Some(5)).encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    traffic_rx.try_recv().expect("FWIM on F-TCH");
    let pending = &bsc.pending_forward_flash[&(cell, walsh_code)][0];
    let (msg_seq, first_deadline) = (pending.msg_seq, pending.deadline);

    let max_retries = bsc.config.traffic_retry.max_retries;
    let mut now = first_deadline;
    for attempt in 1..=max_retries {
        bsc.retransmit_forward_flashes(now);
        let entry = &bsc.pending_forward_flash[&(cell, walsh_code)][0];
        assert_eq!((entry.attempts, entry.msg_seq), (attempt, msg_seq));
        now = entry.deadline;
    }
    bsc.retransmit_forward_flashes(now);
    assert!(bsc.pending_forward_flash.is_empty());
    assert!(
        no_a1_of_type(
            &msc_endpoint,
            cdma_ios::MessageType::FlashWithInformationAck
        )
        .await
    );
}

#[tokio::test]
async fn teardown_drops_a_pending_forward_flash_without_an_ack() {
    const CALL_ID: u64 = 94;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0].serving_cell.unwrap();
    bsc.mobiles
        .update_tc(cell, walsh_code, |_, tc| tc.a1_call_id = Some(CALL_ID));
    while traffic_rx.try_recv().is_ok() {}
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::FlashWithInformation,
            call_waiting_flash(Some(6)).encode().unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    assert!(!bsc.pending_forward_flash.is_empty());
    bsc.teardown_traffic_channel(cell, walsh_code).await;
    assert!(bsc.pending_forward_flash.is_empty());
    assert!(
        no_a1_of_type(
            &msc_endpoint,
            cdma_ios::MessageType::FlashWithInformationAck
        )
        .await
    );
}

#[tokio::test]
async fn forward_telephone_events_become_one_send_burst_dtmf() {
    const CIRCUIT: u16 = 0x0123;
    let (msc_client, _msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0].serving_cell.unwrap();
    bsc.mobiles
        .update_tc(cell, walsh_code, |_, tc| tc.msc_circuit_id = Some(CIRCUIT));
    while traffic_rx.try_recv().is_ok() {}

    let event = |event: u8, duration_samples: u16, end: bool, start_of_event: bool| {
        cdma_ios::DtmfBearerEvent {
            circuit_id: CIRCUIT,
            event,
            volume: 10,
            duration_samples,
            end,
            start_of_event,
        }
    };
    for digit in [1u8, 2, 3] {
        bsc.handle_forward_bearer_dtmf(event(digit, 160, false, true));
        bsc.handle_forward_bearer_dtmf(event(digit, 800, true, false));
        bsc.handle_forward_bearer_dtmf(event(digit, 800, true, false));
    }
    let flush_at = bsc
        .next_forward_dtmf_deadline()
        .expect("a burst is pending");
    bsc.flush_forward_dtmf(flush_at);
    let burst = traffic_rx.try_recv().expect("BDTMFM on F-TCH");
    assert_eq!(burst.mcsb.message_id, MessageId::SendBurstDtmf);
    assert!(burst.mcsb.ack_req);
    assert_eq!(
        burst.send_burst_dtmf.as_ref().map(|m| m.digits.clone()),
        Some(vec![1, 2, 3])
    );
    assert!(traffic_rx.try_recv().is_err());
    assert!(bsc.next_forward_dtmf_deadline().is_none());
}

#[tokio::test]
async fn connected_caller_is_realerted_and_its_connect_order_is_relayed() {
    const CALL_ID: u64 = 95;
    const MS_CONNECT_ORDER: u8 = 0b011000;
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0].serving_cell.unwrap();
    bsc.mobiles.update_tc(cell, walsh_code, |_, tc| {
        tc.a1_call_id = Some(CALL_ID);
        tc.voice_leg_role = Some(VoiceLegRole::Caller);
        tc.mark_voice_connected(true);
    });
    while traffic_rx.try_recv().is_ok() {}

    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::AlertWithInformation,
            cdma_ios::AlertWithInformationMessage {
                ms_information_records: None,
            }
            .encode()
            .unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let alert = traffic_rx.try_recv().expect("AWIM on F-TCH");
    assert!(alert.alert_with_info.is_some());
    assert!(
        bsc.mobiles
            .get_traffic_channel(cell, walsh_code)
            .unwrap()
            .is_waiting_for_mt_connect_order()
    );

    bsc.inject_access_event(traffic_order_event(walsh_code, 1, MS_CONNECT_ORDER, vec![]))
        .await;
    let connect = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::Connect).await;
    assert_eq!(connect.call_id(), Some(CALL_ID));
    assert!(
        bsc.mobiles
            .get_traffic_channel(cell, walsh_code)
            .unwrap()
            .is_voice_connected()
    );
}

#[tokio::test]
async fn callee_alert_records_reach_the_mobile_unchanged() {
    use cdma_common::lac::paging_messages::{
        CallingPartyNumberRecord, InfoRecordType, InformationRecord, display_tag,
    };
    const CALL_ID: u64 = 96;
    let (msc_client, _msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(8);
    let (mut bsc, mut traffic_rx, walsh_code) =
        test_bsc_with_active_traffic_channel_and_msc_client(
            SERVICE_OPTION_QCELP13,
            Arc::new(msc_client),
        )
        .await;
    let cell = bsc.mobiles[0].serving_cell.unwrap();
    bsc.mobiles.update_tc(cell, walsh_code, |_, tc| {
        tc.a1_call_id = Some(CALL_ID);
        tc.voice_leg_role = Some(VoiceLegRole::Callee);
    });
    while traffic_rx.try_recv().is_ok() {}

    let calling = InformationRecord {
        record_type: InfoRecordType::CallingPartyNumber as u8,
        data: CallingPartyNumberRecord {
            number_type: 0,
            number_plan: 0,
            presentation_indicator: 0,
            screening_indicator: 3,
            digits: "5551212".to_string(),
        }
        .encode_content_bytes(),
    };
    let name =
        InformationRecord::extended_display_text(display_tag::CALLING_PARTY_NAME, "Ada").unwrap();
    let records = cdma_common::lac::InfoRecordList(vec![calling.clone(), name.clone()]);
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::AlertWithInformation,
            cdma_ios::AlertWithInformationMessage {
                ms_information_records: cdma_ios::info_records::ms_information_records(&records),
            }
            .encode()
            .unwrap(),
        ),
        Some(CALL_ID),
    ))
    .await;
    let alert = traffic_rx
        .try_recv()
        .expect("AWIM on F-TCH")
        .alert_with_info
        .expect("AWIM body");
    assert_eq!(alert.records.0.len(), 3);
    assert_eq!(alert.records.0[0].record_type, InfoRecordType::Signal as u8);
    assert_eq!(alert.records.0[1..], [calling, name]);
    assert_eq!(alert.display_text().as_deref(), Some("Ada"));
}

#[tokio::test]
async fn feature_notification_is_sent_on_the_paging_channel_and_acked_to_the_msc() {
    const IMSI: &str = "310005551230001";
    const TAG: u32 = 0x55;
    let bts_client = Arc::new(CapturingBtsClient::default());
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(4);
    let msc: Arc<dyn crate::a1_edge::MscClient> = Arc::new(msc_client);
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config
        .bts
        .resolve(None)
        .expect("one enrolled cell")
        .set_control(bts_client.clone() as Arc<dyn BtsControlClient>);
    bsc.config.msc_client = msc.clone();
    bsc.a1.msc_client = msc;

    let records = cdma_common::lac::InfoRecordList(vec![
        cdma_common::lac::paging_messages::InformationRecord::message_waiting(
            cdma_common::lac::paging_messages::MessageWaitingRecord { msg_count: 3 },
        ),
    ]);
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::FeatureNotification,
            cdma_ios::FeatureNotificationMessage {
                mobile_identity: cdma_ios::MobileIdentity::Imsi(IMSI.to_string()),
                tag: Some(cdma_ios::Tag(TAG)),
                cell_identifier_list: None,
                slot_cycle_index: None,
                ms_information_records: cdma_ios::info_records::ms_information_records(&records),
                is2000_mobile_capabilities: None,
                protocol_revision: None,
            }
            .encode()
            .unwrap(),
        ),
    ))
    .await;

    let correlation_id = {
        let messages = bts_client.pch_messages.lock();
        assert_eq!(messages.len(), 1);
        let aim = messages[0].air_interface_message.as_ref().unwrap();
        assert_eq!(
            MessageId::from_wire(
                cdma_common::lac::message_types::WireChannel::ForwardCommon,
                aim.message_type,
            ),
            Some(MessageId::FeatureNotification)
        );
        assert!(messages[0].layer2_ack_request_results.is_some());
        messages[0].correlation_id.unwrap().0
    };

    bsc.handle_pch_transfer_ack(PchTransferAckEvent {
        correlation_id: Some(correlation_id),
        cause: None,
        bts_l2_termination: None,
    })
    .await;
    assert!(
        bsc.pending_feature_notifications
            .contains_key(&correlation_id)
    );

    bsc.handle_pch_transfer_ack(PchTransferAckEvent {
        correlation_id: Some(correlation_id),
        cause: None,
        bts_l2_termination: Some(true),
    })
    .await;
    let ack = next_a1_from_bsc(&msc_endpoint, cdma_ios::MessageType::FeatureNotificationAck).await;
    let ack =
        cdma_ios::FeatureNotificationAckMessage::decode(&ack.decode().unwrap().payload).unwrap();
    assert_eq!(ack.tag, cdma_ios::Tag(TAG));
    assert_eq!(
        ack.mobile_identity,
        cdma_ios::MobileIdentity::Imsi(IMSI.to_string())
    );
    assert!(bsc.pending_feature_notifications.is_empty());
}

#[tokio::test]
async fn service_redirection_is_sent_on_the_paging_channel_and_the_mobile_leaves_on_ack() {
    const IMSI: &str = "311480000000001";
    let bts_client = Arc::new(CapturingBtsClient::default());
    let mut bsc = test_bsc_with_max_slot_cycle_index(2);
    bsc.config
        .bts
        .resolve(None)
        .expect("one enrolled cell")
        .set_control(bts_client.clone() as Arc<dyn BtsControlClient>);
    let addr = cdma_common::lac::paging_messages::MsAddress::Esn(0x8000_0001);
    bsc.mobiles.push(MobileStation::new_for_test(
        addr.clone(),
        Some(0x8000_0001),
        Some(IMSI.to_string()),
        6,
        MsState::Registered,
        2,
        None,
    ));
    let record = cdma_common::lac::paging_messages::ExtendedRedirectionRecord::Cdma {
        band_class: 1,
        expected_sid: 0,
        expected_nid: 65535,
        cdma_chans: vec![75],
        redirect_subclasses: None,
    };
    let (record_type, record_octets) = record.to_parts().unwrap();
    bsc.handle_incoming_a1_message(crate::a1_edge::EncodedA1Message::from_message(
        &cdma_ios::Message::new(
            cdma_ios::MessageType::ServiceRedirection,
            cdma_ios::ServiceRedirectionMessage {
                redirection_record: cdma_ios::Is2000RedirectionRecord {
                    record_type,
                    record: record_octets,
                },
                info: cdma_ios::ServiceRedirectionInfo {
                    return_if_fail: true,
                    ..Default::default()
                },
                mobile_identity: cdma_ios::MobileIdentity::Imsi(IMSI.to_string()),
                mobile_identity_esn: None,
                protocol_revision: None,
            }
            .encode()
            .unwrap(),
        ),
    ))
    .await;

    let correlation_id = {
        let messages = bts_client.pch_messages.lock();
        assert_eq!(messages.len(), 1);
        let aim = messages[0].air_interface_message.as_ref().unwrap();
        assert_eq!(
            MessageId::from_wire(
                cdma_common::lac::message_types::WireChannel::ForwardCommon,
                aim.message_type,
            ),
            Some(MessageId::ServiceRedirection)
        );
        messages[0].correlation_id.unwrap().0
    };
    assert_eq!(
        bsc.mobiles.get(&addr).unwrap().registration_status,
        super::mobiles::RegistrationStatus::Redirected
    );
    bsc.handle_pch_transfer_ack(PchTransferAckEvent {
        correlation_id: Some(correlation_id),
        cause: None,
        bts_l2_termination: Some(true),
    })
    .await;
    assert!(bsc.mobiles.get(&addr).is_none());
    assert!(bsc.pending_service_redirections.is_empty());
}

#[tokio::test]
async fn a_full_cell_sends_the_origination_to_the_overflow_carrier() {
    const CALL_ID: u64 = 7070;
    const VOICE_SO: u16 = 3;
    let bts_client = Arc::new(CapturingBtsClient::default());
    let (msc_client, msc_endpoint) = crate::a1_edge::InProcessMscClient::pair(4);
    let mut bsc = Bsc::new(Config {
        bts: test_registry(
            OverheadParameters::default(),
            Some(bts_client.clone() as Arc<dyn BtsControlClient>),
        ),
        traffic_assignment: TrafficAssignmentConfig {
            overflow_carrier: Some(crate::config::OverflowCarrierConfig {
                band_class: 1,
                channel: 75,
                pilot_pns: vec![12],
            }),
            ..TrafficAssignmentConfig::default()
        },
        access_event_rx: None,
        cell_detach_rx: None,
        access_event_broadcast: None,
        sms_request_rx: None,
        sms_request_tx: None,
        data_request_rx: None,
        data_request_tx: None,
        power_override_request_rx: None,
        power_override_request_tx: None,
        mobiles_tx: None,
        paging_broadcast: None,
        traffic_broadcast: None,
        hlr_repo: None,
        msc_client: Arc::new(msc_client),
        traffic_retry: TrafficRetryConfig::default(),
        voice_timeouts: Default::default(),
        pcf_client: None,
        mobile_idle_timeout_s: 0,
        bts_paging_state: None,
        node_id: "bsc-overflow-test".to_string(),
        msc_voice_bearer: None,
    });
    let addr = cdma_common::lac::paging_messages::MsAddress::Esn(0x8000_0002);
    bsc.mobiles.push(MobileStation::new_for_test(
        addr.clone(),
        Some(0x8000_0002),
        Some("310005000000002".to_string()),
        6,
        MsState::Registered,
        2,
        None,
    ));
    bsc.a1.push_pending_assignment(
        CALL_ID,
        super::a1::PendingA1Assignment {
            fwd_address: addr,
            ack_msg_seq: 0,
            requested_tx_time: None,
            tx_deadline: None,
            kind: PendingA1AssignmentKind::Voice {
                session_id: uuid::Uuid::new_v4(),
                leg_role: VoiceLegRole::Caller,
                renegotiate_from_so: None,
            },
            bind_existing_traffic: false,
        },
    );
    bsc.handle_incoming_a1_message(test_assignment_request_message(CALL_ID, 1, VOICE_SO))
        .await;

    {
        let messages = bts_client.pch_messages.lock();
        let aim = messages
            .iter()
            .filter_map(|m| m.air_interface_message.as_ref())
            .find(|aim| {
                MessageId::from_wire(
                    cdma_common::lac::message_types::WireChannel::ForwardCommon,
                    aim.message_type,
                ) == Some(MessageId::ExtChannelAssignment)
            })
            .expect("overflow ECAM on the paging channel");
        assert!(!aim.message.is_empty());
    }
    let failure = msc_endpoint
        .recv_from_bsc()
        .await
        .expect("Assignment Failure to the MSC");
    assert_eq!(failure.call_id(), Some(CALL_ID));
    let decoded = failure.decode().unwrap();
    assert_eq!(
        decoded.message_type,
        cdma_ios::MessageType::AssignmentFailure
    );
    let message = cdma_ios::AssignmentFailureMessage::decode(&decoded.payload).unwrap();
    assert_eq!(message.cause.0, 0x21);
}

#[tokio::test]
async fn sms_transport_acknowledgments_and_opaque_payloads_are_relayed_unchanged() {
    for payload in [
        cdma_common::sms::encode_sms_cause_code(7, 0),
        vec![0xff, 0, 1],
    ] {
        let (mut bsc, endpoint, _) = cold_meid_bsc();
        let decoded = bsc
            .decode_reverse_sms(&payload, "1000", None, "access")
            .unwrap();
        assert!(decoded.reply_seq.is_none());
        let mut event = registration_event();
        event.scm = None;
        event.mob_p_rev = None;
        event.message_id = MessageId::DataBurst;
        event.burst_type = Some(cdma_common::consts::BURST_TYPE_SMS);
        event.data_burst_fields = Some(payload.clone());
        bsc.inject_access_event(event.clone()).await;
        process_identity_wakeup(&mut bsc).await;
        bsc.inject_access_event(meid_access_response(&event)).await;
        process_identity_wakeup(&mut bsc).await;
        let encoded = tokio::time::timeout(Duration::from_secs(1), endpoint.recv_from_bsc())
            .await
            .unwrap()
            .unwrap();
        let decoded = encoded.decode().unwrap();
        assert_eq!(decoded.message_type, cdma_ios::MessageType::AddsTransfer);
        let transfer = cdma_ios::AddsTransferMessage::decode(&decoded.payload).unwrap();
        assert_eq!(transfer.adds_user_part.data, payload);
    }
}
