//! BSC traffic-channel allocation, assignment, and power overrides.

use cdma_common::consts::{
    RC3_GATED_REV_PWR_CNTL_DELAY, SERVICE_OPTION_BASIC_VOICE, SERVICE_OPTION_SMS,
    reverse_fch_gating_supported,
};
use cdma_common::error::Error;
use cdma_common::events::AccessChannelEvent;
use cdma_common::lac::message_types::MessageId;
use cdma_common::lac::paging_messages::{
    CHANNEL_ASSIGN_MODE_EXTENDED_TRAFFIC, ChannelAssignmentGrantedMode, ChannelAssignmentMessage,
    ExtendedChannelAssignmentMessage, MsAddress, PagingChannelMessage, RLGAIN_ADJ_RANGE_DB,
    channel_default_config_for_rcs, extended_cam_supported, service_option_default_rc,
};
use cdma_common::overhead::OverheadParameters;
use cdma_common::phy::long_code::LongCodeGenerator;
use cdma_common::traffic::TrafficRxRequest;
use log::{info, warn};
use uuid::Uuid;

use crate::abis_edge::BtsTrafficChannelHandle;
use crate::addressing::{
    format_ms_address, is_packet_data_so, packet_data_service_option_for_origination,
    select_initial_traffic_rcs, select_initial_traffic_rcs_for_so,
};

use super::{
    Bsc, BtsCellParams, MobileRegistryService, MsState, ServiceNegotiationMode, TrafficChannelInfo,
    TrafficPowerOverrideAction, TrafficPowerOverrideRequest, VoiceLegRole, VoiceService,
    traffic_channel_power_snapshot,
};

#[derive(Default)]
pub(crate) struct TrafficAssignmentService;

fn should_use_ecam(mob_p_rev: u8, legacy_so1_assignment: bool, band_class: u8) -> bool {
    mob_p_rev >= 6 && (!legacy_so1_assignment || band_class != 0)
}

pub(super) fn reverse_fch_gating_enabled(
    configured: bool,
    mobile_requested: bool,
    rev_rc: u8,
) -> bool {
    configured && mobile_requested && reverse_fch_gating_supported(rev_rc)
}

fn rc12_rlgain_adj(configured_db: i8, rev_rc: u8) -> Option<i8> {
    matches!(rev_rc, 1 | 2)
        .then(|| configured_db.clamp(*RLGAIN_ADJ_RANGE_DB.start(), *RLGAIN_ADJ_RANGE_DB.end()))
}

/// BYPASS_ALERT_ANSWER is only applicable to the called mobile. An originating
/// mobile enters conversation on its own.
fn bypass_alert_answer_for(configured: bool, leg_role: Option<VoiceLegRole>) -> bool {
    configured && leg_role == Some(VoiceLegRole::Callee)
}

impl TrafficAssignmentService {
    pub(crate) fn assign_channel_to_mobile(
        &self,
        mobiles: &mut MobileRegistryService,
        voice: &mut VoiceService,
        overhead: &OverheadParameters,
        fwd_address: &MsAddress,
        handle: BtsTrafficChannelHandle,
        service_option: u16,
        origination_service_option: Option<u16>,
        service_ref_id: u8,
        service_negotiation_mode: ServiceNegotiationMode,
        active_set_pns: Vec<u16>,
        session_id: Option<Uuid>,
        leg_role: Option<VoiceLegRole>,
        a1_call_id: Option<u64>,
    ) -> (u8, (u8, u8)) {
        let walsh_code = handle.walsh_code;
        let assigned_rcs = (handle.for_rc, handle.rev_rc);
        let ccr = voice.allocate_call_connection_ref(overhead);
        mobiles.update(fwd_address, |ms| {
            ms.set_state(MsState::TrafficAssigning);
            ms.assign_traffic_channel(TrafficChannelInfo::new(
                ccr,
                handle,
                service_option,
                origination_service_option,
                service_ref_id,
                service_negotiation_mode,
                active_set_pns,
                session_id,
                leg_role,
                a1_call_id,
            ));
        });
        (walsh_code, assigned_rcs)
    }

    pub(crate) fn service_negotiation_mode(
        mob_p_rev: u8,
        assigned_rcs: (u8, u8),
        service_option: u16,
        band_class: u8,
    ) -> ServiceNegotiationMode {
        if band_class != 0 {
            // C.S0005-E requires service negotiation for every non-BC0 band.
            ServiceNegotiationMode::ServiceNegotiation
        } else if service_option == SERVICE_OPTION_BASIC_VOICE {
            ServiceNegotiationMode::ServiceOptionNegotiation
        } else if mob_p_rev >= 6 || assigned_rcs == (2, 2) {
            ServiceNegotiationMode::ServiceNegotiation
        } else {
            ServiceNegotiationMode::ServiceOptionNegotiation
        }
    }
}

impl Bsc {
    pub(crate) async fn try_assign_access_sms_traffic(
        &mut self,
        fwd_address: &MsAddress,
        event: &AccessChannelEvent,
        last_msg_seq: u8,
    ) -> bool {
        if event.service_option != Some(SERVICE_OPTION_SMS) {
            return false;
        }

        let cell_params = self.serving_params(fwd_address);
        let bts_client = self.serving_client(fwd_address);
        let ack_deadline = self.access_ack_deadline(event);

        let Some(ms) = self.mobiles.get(fwd_address) else {
            return false;
        };
        let esn = ms.esn.unwrap_or(0);
        let traffic_lc = LongCodeGenerator::new_traffic_channel(esn);

        if let Some(existing_tc) = ms.pending_traffic_assignment() {
            let walsh_code = existing_tc.walsh_code;
            let assigned_rcs = (existing_tc.for_rc, existing_tc.rev_rc);
            let rc_label = existing_tc.rc_label;
            info!(
                "BSC: reusing pending {} traffic channel walsh={} for {} (SO6 retry)",
                rc_label,
                walsh_code,
                format_ms_address(fwd_address)
            );

            match self.traffic_assignment.send_channel_assignment(
                &mut self.mobiles,
                &self.access_tx,
                &cell_params,
                &self.config.traffic_assignment,
                fwd_address,
                last_msg_seq,
                walsh_code,
                Some(assigned_rcs),
                super::access::access_response_tx_time(event),
                ack_deadline,
            ) {
                Ok(()) => {
                    self.mobiles.update(fwd_address, |ms| {
                        ms.mark_traffic_channel_assigned(walsh_code);
                    });
                }
                Err(e) => {
                    log::warn!(
                        "BSC: failed to resend Channel Assignment for {} on walsh={}: {}",
                        format_ms_address(fwd_address),
                        walsh_code,
                        e
                    );
                }
            }
            return true;
        }

        let Some(bts_client) = bts_client.as_ref() else {
            log::warn!("BSC: traffic channels not configured, falling back to BS Ack");
            return false;
        };

        let selected_rcs = {
            let ms = self.mobiles.get(fwd_address).expect("mobile exists");
            select_initial_traffic_rcs_for_so(
                &self.config.traffic_assignment,
                &ms.for_supported_rcs,
                &ms.rev_supported_rcs,
                ms.for_preferred_rc,
                ms.rev_preferred_rc,
                ms.mob_p_rev,
                cell_params.overhead.band_class.unwrap_or(0),
                event.service_option,
            )
        };
        let Some(selected_rcs) = selected_rcs else {
            let ms = self.mobiles.get(fwd_address).expect("mobile exists");
            log::warn!(
                "BSC: no configured traffic RC pair matches mobile {} capabilities for_rcs={:?} rev_rcs={:?} prefs=({:?},{:?}); falling back to BS Ack",
                format_ms_address(fwd_address),
                ms.for_supported_rcs,
                ms.rev_supported_rcs,
                ms.for_preferred_rc,
                ms.rev_preferred_rc,
            );
            return false;
        };

        // F-SCH is only for SO33 packet data.
        let alloc_result = match selected_rcs {
            (3, 3) => {
                bts_client
                    .allocate_rc3_traffic(
                        traffic_lc.clone(),
                        0,
                        12,
                        esn,
                        false,
                        event.service_option,
                    )
                    .await
            }
            (2, 2) => {
                bts_client
                    .allocate_rc2_traffic(traffic_lc.clone(), 0, esn, event.service_option)
                    .await
            }
            (1, 1) => {
                bts_client
                    .allocate_rc1_traffic(traffic_lc.clone(), 0, esn, event.service_option)
                    .await
            }
            other => {
                log::warn!(
                    "BSC: selected RC pair {:?} is not implemented; falling back to BS Ack",
                    other
                );
                return false;
            }
        };

        let Some(handle) = alloc_result else {
            log::warn!("BSC: no Walsh codes available for traffic channel, falling back to BS Ack");
            return false;
        };

        let walsh_code = handle.walsh_code;
        info!(
            "BSC: allocated {} traffic channel walsh={} for {} (SO6 SMS)",
            handle.rc_label,
            walsh_code,
            format_ms_address(fwd_address)
        );

        let old_walsh = self
            .mobiles
            .get(fwd_address)
            .and_then(|ms| Some((ms.serving_cell?, ms.current_traffic_walsh()?)));
        if let Some((old_cell, old_walsh)) = old_walsh {
            info!(
                "BSC: tearing down existing traffic channel walsh={} before SO6 assignment",
                old_walsh
            );
            self.teardown_traffic_channel(old_cell, old_walsh).await;
        }

        let (walsh_code, assigned_rcs) = self.assign_traffic_channel_to_mobile(
            fwd_address,
            handle,
            6,
            event.service_option,
            1,
            None,
            None,
            None,
        );

        let ms_gating_requested = self
            .mobiles
            .get(fwd_address)
            .map(|ms| ms.rev_fch_gating_req)
            .unwrap_or(false);
        bts_client
            .install_rx_request(TrafficRxRequest {
                long_code_privacy: None,
                walsh_code,
                esn,
                assigned_rev_rc: assigned_rcs.1,
                preamble_num_pcgs: None,
                rev_fch_gating_mode: reverse_fch_gating_enabled(
                    self.config.traffic_assignment.rev_fch_gating_mode,
                    ms_gating_requested,
                    assigned_rcs.1,
                ),
                join: None,
            })
            .await;
        info!("BSC: requested reverse traffic RX for walsh={}", walsh_code);

        let assignment = self.traffic_assignment.send_channel_assignment(
            &mut self.mobiles,
            &self.access_tx,
            &cell_params,
            &self.config.traffic_assignment,
            fwd_address,
            last_msg_seq,
            walsh_code,
            Some(assigned_rcs),
            super::access::access_response_tx_time(event),
            ack_deadline,
        );
        if let Err(e) = assignment {
            log::warn!(
                "BSC: failed to send Channel Assignment for {}: {}",
                format_ms_address(fwd_address),
                e
            );
            let bearer = self.config.msc_voice_bearer.clone();
            self.mobiles.update(fwd_address, |ms| {
                ms.set_state(MsState::Registered);
                ms.remove_traffic_channel_by_walsh(walsh_code, bearer.as_ref());
            });
            bts_client.deallocate_traffic(walsh_code).await;
            bts_client.drop_pending_rx_request(walsh_code).await;
            bts_client.request_rx_removal(walsh_code).await;
        }
        true
    }

    /// Set up an SO6 traffic channel so the BSC can re-deliver an oversized
    /// SMS on F-DSCH instead of giving up. Returns `true` when escalation
    /// took over the outstanding ack; `false` means the caller's generic
    /// failure path should run.
    pub(crate) async fn try_escalate_oversized_sms_to_so6(&mut self, correlation_id: u32) -> bool {
        use super::sms::SmsAckKey;
        let key = SmsAckKey::PchCorrelation(correlation_id);
        let pos = match self
            .sms
            .pending_acks
            .iter()
            .position(|p| p.key == key && p.escalation.is_some())
        {
            Some(p) => p,
            None => {
                log::debug!(
                    "BSC: oversize escalation: no escalatable pending SMS for correlation_id={}",
                    correlation_id
                );
                return false;
            }
        };
        let fwd_address = self.sms.pending_acks[pos].addr.clone();

        let Some(ms) = self.mobiles.get(&fwd_address) else {
            log::warn!(
                "BSC: oversize escalation: mobile {} no longer registered",
                format_ms_address(&fwd_address)
            );
            return false;
        };
        if !matches!(
            ms.state,
            MsState::PageResponseReceived | MsState::Registered | MsState::Paged
        ) {
            log::warn!(
                "BSC: oversize escalation: mobile {} not in a state ready for traffic assignment (state={:?})",
                format_ms_address(&fwd_address),
                ms.state
            );
            return false;
        }

        let cell_params = self.serving_params(&fwd_address);
        let cell = cell_params.cell;
        let Some(bts_client) = self.serving_client(&fwd_address) else {
            log::warn!("BSC: oversize escalation: no in-service cell for the mobile");
            return false;
        };
        let esn = ms.esn.unwrap_or(0);
        let traffic_lc = LongCodeGenerator::new_traffic_channel(esn);

        // Pick the best RC pair the MS and config agree on (Page Response
        // already populated the MS capability fields). RC3/RC3 when the
        // negotiator prefers it; otherwise fall back to RC1/RC1.
        let Some(selected_rcs) = select_initial_traffic_rcs(
            &self.config.traffic_assignment,
            &ms.for_supported_rcs,
            &ms.rev_supported_rcs,
            ms.for_preferred_rc,
            ms.rev_preferred_rc,
            ms.mob_p_rev,
        ) else {
            log::warn!(
                "BSC: oversize escalation: no traffic RC pair matches mobile {} capabilities",
                format_ms_address(&fwd_address)
            );
            return false;
        };
        let use_rc3 = selected_rcs == (3, 3);

        let alloc_result = if use_rc3 {
            bts_client
                .allocate_rc3_traffic(
                    traffic_lc.clone(),
                    0,
                    12,
                    esn,
                    false,
                    Some(SERVICE_OPTION_SMS),
                )
                .await
        } else {
            bts_client
                .allocate_rc1_traffic(traffic_lc.clone(), 0, esn, Some(SERVICE_OPTION_SMS))
                .await
        };
        let Some(handle) = alloc_result else {
            log::warn!(
                "BSC: oversize escalation: no walsh codes available for SO6 traffic, falling through to fail"
            );
            return false;
        };
        let walsh_code = handle.walsh_code;
        info!(
            "BSC: oversize escalation: allocated {} traffic walsh={} for {} (SO6 SMS re-delivery)",
            if use_rc3 { "RC3" } else { "RC1" },
            walsh_code,
            format_ms_address(&fwd_address)
        );

        let (walsh_code, assigned_rcs) = self.assign_traffic_channel_to_mobile(
            &fwd_address,
            handle,
            SERVICE_OPTION_SMS,
            Some(SERVICE_OPTION_SMS),
            1,
            None,
            None,
            None,
        );

        let ms_gating_requested = self
            .mobiles
            .get(&fwd_address)
            .map(|ms| ms.rev_fch_gating_req)
            .unwrap_or(false);
        bts_client
            .install_rx_request(cdma_common::traffic::TrafficRxRequest {
                long_code_privacy: None,
                walsh_code,
                esn,
                assigned_rev_rc: assigned_rcs.1,
                preamble_num_pcgs: None,
                rev_fch_gating_mode: reverse_fch_gating_enabled(
                    self.config.traffic_assignment.rev_fch_gating_mode,
                    ms_gating_requested,
                    assigned_rcs.1,
                ),
                join: None,
            })
            .await;

        // ack_msg_seq is just for logging; BTS stamps real ARQ values per
        // address. We don't have an access event in this MT path, so pass 0.
        let assignment = self.traffic_assignment.send_channel_assignment(
            &mut self.mobiles,
            &self.access_tx,
            &cell_params,
            &self.config.traffic_assignment,
            &fwd_address,
            0,
            walsh_code,
            Some(assigned_rcs),
            None,
            None,
        );
        if let Err(e) = assignment {
            log::warn!(
                "BSC: oversize escalation: failed to send Channel Assignment for {}: {}",
                format_ms_address(&fwd_address),
                e
            );
            let bearer = self.config.msc_voice_bearer.clone();
            self.mobiles.update(&fwd_address, |ms| {
                ms.set_state(MsState::Registered);
                ms.remove_traffic_channel_by_walsh(walsh_code, bearer.as_ref());
            });
            bts_client.deallocate_traffic(walsh_code).await;
            bts_client.drop_pending_rx_request(walsh_code).await;
            bts_client.request_rx_removal(walsh_code).await;
            return false;
        }

        // Move pending ack from PchCorrelation keying to walsh-keyed escalation
        // queue. On Service Connect Completion the BSC pops it and re-sends
        // the bytes on F-DSCH; `track_pending_traffic_ack` then re-installs
        // the F-TCH ack tracker with the real msg_seq.
        let pending = self.sms.pending_acks.remove(pos);
        let sms_id = pending.sms_id;
        self.pending_sms_escalations
            .insert((cell, walsh_code), pending);
        log::info!(
            "BSC: oversize escalation: SMS {:?} parked on walsh={} pending Service Connect Completion",
            sms_id,
            walsh_code
        );
        true
    }

    pub(crate) async fn try_assign_access_packet_data_traffic(
        &mut self,
        fwd_address: &MsAddress,
        event: &AccessChannelEvent,
        last_msg_seq: u8,
        a1_call_id: Option<u64>,
    ) -> bool {
        let digits = self
            .decoded_origination(event)
            .map(|msg| self.format_origination_digits(msg))
            .unwrap_or_default();
        let packet_sr_id = self
            .decoded_origination(event)
            .and_then(|msg| msg.sr_id)
            .unwrap_or(1);
        let mob_p_rev = self
            .mobiles
            .get(fwd_address)
            .map(|ms| ms.mob_p_rev)
            .unwrap_or_default();
        let so =
            packet_data_service_option_for_origination(&digits, event.service_option, mob_p_rev);
        if digits == "#777" || digits == "777" {
            info!("BSC: packet-data dialing selected SO{}", so);
        }
        if !is_packet_data_so(so) {
            return false;
        }

        let cell_params = self.serving_params(fwd_address);
        let cell = cell_params.cell;
        let bts_client = self.serving_client(fwd_address);
        let ack_deadline = self.access_ack_deadline(event);

        let Some(ms) = self.mobiles.get(fwd_address) else {
            return false;
        };
        let esn = ms.esn.unwrap_or(0);
        let traffic_lc = LongCodeGenerator::new_traffic_channel(esn);

        let stale_pending_packet = ms
            .pending_packet_traffic_assignment()
            .map(|tc| (tc.walsh_code, tc.rc_label));
        if let Some((walsh_code, rc_label)) = stale_pending_packet {
            info!(
                "BSC: tearing down stale pending {} packet-data channel walsh={} for {} before retry",
                rc_label,
                walsh_code,
                format_ms_address(fwd_address)
            );
            self.teardown_traffic_channel(cell, walsh_code).await;
        }

        let Some(bts_client) = bts_client.as_ref() else {
            log::warn!("BSC: traffic channels not configured, falling back to BS Ack");
            return false;
        };

        let selected_rcs = {
            let ms = self.mobiles.get(fwd_address).expect("mobile exists");
            select_initial_traffic_rcs_for_so(
                &self.config.traffic_assignment,
                &ms.for_supported_rcs,
                &ms.rev_supported_rcs,
                ms.for_preferred_rc,
                ms.rev_preferred_rc,
                ms.mob_p_rev,
                cell_params.overhead.band_class.unwrap_or(0),
                Some(so),
            )
        };
        let Some(selected_rcs) = selected_rcs else {
            let ms = self.mobiles.get(fwd_address).expect("mobile exists");
            log::warn!(
                "BSC: no configured traffic RC pair matches mobile {} capabilities for packet data for_rcs={:?} rev_rcs={:?} prefs=({:?},{:?}); falling back to BS Ack",
                format_ms_address(fwd_address),
                ms.for_supported_rcs,
                ms.rev_supported_rcs,
                ms.for_preferred_rc,
                ms.rev_preferred_rc,
            );
            return false;
        };
        // Keep traffic setup FCH-only. F-SCH is allocated separately through the
        // rate-aware Abis Burst Request path after the packet service is up.
        let include_sch = false;
        let alloc_result = match selected_rcs {
            (3, 3) => {
                bts_client
                    .allocate_rc3_traffic(
                        traffic_lc.clone(),
                        0,
                        12,
                        esn,
                        include_sch,
                        event.service_option,
                    )
                    .await
            }
            (2, 2) => {
                bts_client
                    .allocate_rc2_traffic(traffic_lc.clone(), 0, esn, event.service_option)
                    .await
            }
            (1, 1) => {
                bts_client
                    .allocate_rc1_traffic(traffic_lc.clone(), 0, esn, event.service_option)
                    .await
            }
            other => {
                log::warn!(
                    "BSC: selected RC pair {:?} is not implemented for packet data; falling back to BS Ack",
                    other
                );
                return false;
            }
        };

        let Some(handle) = alloc_result else {
            log::warn!(
                "BSC: no Walsh codes available for packet-data traffic channel, falling back to BS Ack"
            );
            return false;
        };

        let walsh_code = handle.walsh_code;
        if let Some(sch_code) = handle.sch_walsh_code {
            info!(
                "BSC: allocated setup-time F-SCH code {} alongside walsh={} for {} (SO{} packet data)",
                sch_code,
                walsh_code,
                format_ms_address(fwd_address),
                so
            );
        }
        info!(
            "BSC: allocated {} traffic channel walsh={} for {} (SO{} packet data)",
            handle.rc_label,
            walsh_code,
            format_ms_address(fwd_address),
            so
        );

        let old_walsh = self
            .mobiles
            .get(fwd_address)
            .and_then(|ms| Some((ms.serving_cell?, ms.current_traffic_walsh()?)));
        if let Some((old_cell, old_walsh)) = old_walsh {
            info!(
                "BSC: tearing down existing traffic channel walsh={} before packet data assignment",
                old_walsh
            );
            self.teardown_traffic_channel(old_cell, old_walsh).await;
        }

        let (walsh_code, assigned_rcs) = self.assign_traffic_channel_to_mobile(
            fwd_address,
            handle,
            so,
            event.service_option,
            packet_sr_id,
            None,
            None,
            a1_call_id,
        );

        let ms_gating_requested = self
            .mobiles
            .get(fwd_address)
            .map(|ms| ms.rev_fch_gating_req)
            .unwrap_or(false);
        bts_client
            .install_rx_request(TrafficRxRequest {
                long_code_privacy: None,
                walsh_code,
                esn,
                assigned_rev_rc: assigned_rcs.1,
                preamble_num_pcgs: None,
                rev_fch_gating_mode: reverse_fch_gating_enabled(
                    self.config.traffic_assignment.rev_fch_gating_mode,
                    ms_gating_requested,
                    assigned_rcs.1,
                ),
                join: None,
            })
            .await;
        info!(
            "BSC: requested reverse traffic RX for packet-data walsh={}",
            walsh_code
        );

        let assignment = self.traffic_assignment.send_channel_assignment(
            &mut self.mobiles,
            &self.access_tx,
            &cell_params,
            &self.config.traffic_assignment,
            fwd_address,
            last_msg_seq,
            walsh_code,
            Some(assigned_rcs),
            super::access::access_response_tx_time(event),
            ack_deadline,
        );
        if let Err(e) = assignment {
            log::warn!(
                "BSC: failed to send packet-data Channel Assignment for {}: {}",
                format_ms_address(fwd_address),
                e
            );
            let bearer = self.config.msc_voice_bearer.clone();
            self.mobiles.update(fwd_address, |ms| {
                ms.set_state(MsState::Registered);
                ms.remove_traffic_channel_by_walsh(walsh_code, bearer.as_ref());
            });
            bts_client.deallocate_traffic(walsh_code).await;
            bts_client.drop_pending_rx_request(walsh_code).await;
            bts_client.request_rx_removal(walsh_code).await;
        }
        true
    }

    /// Allocate a forward traffic channel (RC1 or RC3 per the mobile's
    /// supported RC sets), install the matching reverse-traffic RX request,
    /// send the Channel Assignment / Extended Channel Assignment, and roll
    /// back the resources on failure.
    /// Answers an origination or page response that found the serving cell
    /// full. The mobile is sent to the overflow carrier when one is
    /// configured, and the MSC is told the assignment failed.
    pub(crate) fn reject_for_capacity(&mut self, call_id: u64, fwd_address: &MsAddress) {
        if let Some(carrier) = self.config.traffic_assignment.overflow_carrier.clone() {
            let assignment = cdma_common::lac::paging_messages::EcamPagingChannelAssignment {
                respond: true,
                band_class_and_freq: Some((carrier.band_class, carrier.channel)),
                pilot_pns: carrier.pilot_pns,
            };
            match ExtendedChannelAssignmentMessage::new_paging_channel_assignment(&assignment) {
                Ok(ecam) => {
                    let message = PagingChannelMessage::ExtendedChannelAssignment(ecam);
                    let sdu = message.to_sdu();
                    let cell = self.serving_cell(fwd_address);
                    // The mobile leaves this paging channel, so no Layer 2
                    // ack is requested.
                    match self.access_tx.send_directed_fpch(
                        cell,
                        fwd_address,
                        MessageId::ExtChannelAssignment,
                        message,
                        sdu,
                        false,
                    ) {
                        Ok(_) => info!(
                            "BSC: cell full, sent {} to overflow carrier band class {} channel {}",
                            format_ms_address(fwd_address),
                            carrier.band_class,
                            carrier.channel
                        ),
                        Err(error) => warn!(
                            "BSC: failed to send overflow ECAM to {}: {error}",
                            format_ms_address(fwd_address)
                        ),
                    }
                }
                Err(error) => warn!("BSC: overflow ECAM could not be built: {error}"),
            }
        } else {
            warn!(
                "BSC: no free traffic channel for {}",
                format_ms_address(fwd_address)
            );
        }
        self.a1
            .send_assignment_failure(call_id, CAUSE_NO_RADIO_RESOURCE_AVAILABLE);
    }

    pub(crate) async fn allocate_voice_channel_for_mobile(
        &mut self,
        fwd_address: &MsAddress,
        service_option: u16,
        origination_service_option: Option<u16>,
        service_ref_id: u8,
        ack_msg_seq: u8,
        requested_tx_time: Option<cdma_common::time::CdmaSystemTime>,
        tx_deadline: Option<cdma_common::time::CdmaSystemTime>,
        session_id: Option<Uuid>,
        leg_role: Option<VoiceLegRole>,
        a1_call_id: Option<u64>,
    ) -> Result<(), Error> {
        let cell_params = self.serving_params(fwd_address);
        let bts_client = self.serving_client(fwd_address);
        let Some(esn) = self.mobiles.get(fwd_address).map(|ms| ms.esn.unwrap_or(0)) else {
            return Err("mobile no longer registered".into());
        };
        let mut traffic_lc = LongCodeGenerator::new_traffic_channel(esn);
        if let Some(parameters) = a1_call_id.and_then(|id| self.a1.privacy_assignments.get(&id)) {
            let privacy =
                std::sync::Arc::new(cdma_common::phy::long_code_privacy::LongCodePrivacy::new(
                    traffic_lc.mask(),
                    parameters.mask,
                ));
            traffic_lc = traffic_lc.with_privacy(Some(privacy));
        }

        let old_walsh_and_voice = self.mobiles.get(fwd_address).and_then(|ms| {
            Some((
                ms.serving_cell?,
                ms.current_traffic_walsh()?,
                ms.traffic_voice_context(),
            ))
        });
        if let Some((old_cell, old_walsh, voice_ctx)) = old_walsh_and_voice {
            info!(
                "BSC: tearing down existing traffic channel walsh={} before new voice allocation",
                old_walsh
            );
            let (old_session, old_leg) = voice_ctx.unwrap_or((None, None));
            self.teardown_traffic_channel(old_cell, old_walsh).await;
            self.on_voice_leg_released(old_session, old_leg);
        }

        let Some(bts_client) = bts_client.as_ref() else {
            return Err("bts_client not configured".into());
        };
        let selected_rcs = {
            let ms = self
                .mobiles
                .get(fwd_address)
                .ok_or_else(|| "mobile no longer registered".to_string())?;
            select_initial_traffic_rcs_for_so(
                &self.config.traffic_assignment,
                &ms.for_supported_rcs,
                &ms.rev_supported_rcs,
                ms.for_preferred_rc,
                ms.rev_preferred_rc,
                ms.mob_p_rev,
                cell_params.overhead.band_class.unwrap_or(0),
                Some(service_option),
            )
        }
        .ok_or_else(|| "no configured traffic RC pair matches mobile capabilities".to_string())?;
        let requested_service_option = Some(origination_service_option.unwrap_or(service_option));
        // F-SCH is only for SO33 packet data.
        let alloc_result = match selected_rcs {
            (3, 3) => {
                bts_client
                    .allocate_rc3_traffic(
                        traffic_lc.clone(),
                        0,
                        12,
                        esn,
                        false,
                        requested_service_option,
                    )
                    .await
            }
            (2, 2) => {
                bts_client
                    .allocate_rc2_traffic(traffic_lc.clone(), 0, esn, requested_service_option)
                    .await
            }
            (1, 1) => {
                bts_client
                    .allocate_rc1_traffic(traffic_lc.clone(), 0, esn, requested_service_option)
                    .await
            }
            other => {
                return Err(format!(
                    "selected RC pair {:?} is not implemented for voice traffic",
                    other
                )
                .into());
            }
        };
        let handle = alloc_result.ok_or(NoTrafficChannelAvailable)?;
        let (walsh_code, assigned_rcs) = self.assign_traffic_channel_to_mobile(
            fwd_address,
            handle,
            service_option,
            origination_service_option,
            service_ref_id,
            session_id,
            leg_role,
            a1_call_id,
        );

        self.mobiles.update(fwd_address, |ms| {
            if let Some(tc) = ms.traffic_channel.as_mut() {
                tc.long_code_privacy = traffic_lc.privacy();
            }
        });

        let ms_gating_requested = self
            .mobiles
            .get(fwd_address)
            .map(|ms| ms.rev_fch_gating_req)
            .unwrap_or(false);
        bts_client
            .install_rx_request(TrafficRxRequest {
                long_code_privacy: traffic_lc.privacy(),
                walsh_code,
                esn,
                assigned_rev_rc: assigned_rcs.1,
                preamble_num_pcgs: None,
                rev_fch_gating_mode: reverse_fch_gating_enabled(
                    self.config.traffic_assignment.rev_fch_gating_mode,
                    ms_gating_requested,
                    assigned_rcs.1,
                ),
                join: None,
            })
            .await;

        let assignment = self.traffic_assignment.send_channel_assignment(
            &mut self.mobiles,
            &self.access_tx,
            &cell_params,
            &self.config.traffic_assignment,
            fwd_address,
            ack_msg_seq,
            walsh_code,
            Some(assigned_rcs),
            requested_tx_time,
            tx_deadline,
        );
        if let Err(e) = assignment {
            let bearer = self.config.msc_voice_bearer.clone();
            self.mobiles.update(fwd_address, |ms| {
                ms.set_state(MsState::Registered);
                ms.remove_traffic_channel_by_walsh(walsh_code, bearer.as_ref());
            });
            bts_client.deallocate_traffic(walsh_code).await;
            bts_client.drop_pending_rx_request(walsh_code).await;
            bts_client.request_rx_removal(walsh_code).await;
            return Err(e);
        }

        if let Some(session_id) = session_id {
            if let Some(session) = self.voice.session_mut(session_id) {
                let party = if leg_role == Some(VoiceLegRole::Caller) {
                    session.caller.as_mut()
                } else {
                    session.callee.as_mut()
                };
                if let Some(party) = party {
                    party.walsh_code = Some(walsh_code);
                }
            }
        }

        Ok(())
    }
}

impl TrafficAssignmentService {
    /// Build and send a Channel Assignment Message (legacy mobiles) or
    /// Extended Channel Assignment Message (IS-2000 mobiles, mob_p_rev >= 6)
    /// on the F-PCH.
    pub(crate) fn send_channel_assignment(
        &self,
        mobiles: &mut MobileRegistryService,
        access_tx: &super::AccessTx,
        cell_params: &BtsCellParams,
        traffic_config: &crate::config::TrafficAssignmentConfig,
        addr: &MsAddress,
        ack_msg_seq: u8,
        walsh_code: u8,
        assigned_rcs: Option<(u8, u8)>,
        _requested_tx_time: Option<cdma_common::time::CdmaSystemTime>,
        _tx_deadline: Option<cdma_common::time::CdmaSystemTime>,
    ) -> Result<(), Error> {
        let pilot_offset = cell_params.pilot_offset;
        let overhead = &cell_params.overhead;
        let (
            mob_p_rev,
            for_rcs,
            rev_rcs,
            for_pref,
            rev_pref,
            ms_gating_req,
            needs_service_negotiation,
            legacy_so1_assignment,
            requested_service_option,
            leg_role,
        ) = mobiles
            .get(addr)
            .map(|ms| {
                let needs_service_negotiation = ms
                    .find_traffic_channel_by_walsh(walsh_code)
                    .is_some_and(|tc| {
                        tc.origination_service_option
                            .is_some_and(|orig_so| orig_so != tc.service_option)
                    });
                (
                    ms.mob_p_rev,
                    ms.for_supported_rcs.clone(),
                    ms.rev_supported_rcs.clone(),
                    ms.for_preferred_rc,
                    ms.rev_preferred_rc,
                    ms.rev_fch_gating_req,
                    needs_service_negotiation,
                    ms.find_traffic_channel_by_walsh(walsh_code)
                        .is_some_and(|tc| tc.service_option == SERVICE_OPTION_BASIC_VOICE),
                    ms.find_traffic_channel_by_walsh(walsh_code)
                        .map(|tc| tc.origination_service_option.unwrap_or(tc.service_option)),
                    ms.find_traffic_channel_by_walsh(walsh_code)
                        .and_then(|tc| tc.voice_leg_role),
                )
            })
            .unwrap_or((
                1,
                Vec::new(),
                Vec::new(),
                None,
                None,
                false,
                false,
                false,
                None,
                None,
            ));
        let bypass_alert_answer =
            bypass_alert_answer_for(traffic_config.bypass_alert_answer, leg_role);

        let serving_band_class = overhead.band_class.unwrap_or(0);
        let is_bc0 = serving_band_class == 0;
        let (message, msg_id, assign_mode, code_chan, bypass_signaled) = if should_use_ecam(
            mob_p_rev,
            legacy_so1_assignment,
            serving_band_class,
        ) {
            let (for_rc, rev_rc) = match assigned_rcs.or_else(|| {
                select_initial_traffic_rcs(
                    traffic_config,
                    &for_rcs,
                    &rev_rcs,
                    for_pref,
                    rev_pref,
                    mob_p_rev,
                )
            }) {
                Some(pair) => pair,
                None => {
                    return Err(format!(
                        "no configured traffic RC pair matches mobile capabilities for_rcs={:?} rev_rcs={:?} prefs=({:?},{:?})",
                        for_rcs, rev_rcs, for_pref, rev_pref
                    )
                    .into());
                }
            };
            let early_rl = false;
            info!(
                "BSC: IS-2000 mobile (mob_p_rev={}), using ECAM for_rc={} rev_rc={} early_rl={} serv_neg={} (for_rcs={:?}, rev_rcs={:?})",
                mob_p_rev,
                for_rc,
                rev_rc,
                early_rl as u8,
                ServiceNegotiationMode::ServiceNegotiation.label(),
                for_rcs,
                rev_rcs
            );
            let mut ecam = ExtendedChannelAssignmentMessage::new_f_fch_r_fch_assignment(
                pilot_offset as u16,
                walsh_code,
                0,
                for_rc,
                rev_rc,
                early_rl,
            );
            // The configured capability decides, and the mobile's request only
            // narrows it. Letting the request decide puts capable handsets on
            // the gated FPC cadence against a receiver that is not gating.
            ecam.rev_fch_gating_mode = reverse_fch_gating_enabled(
                traffic_config.rev_fch_gating_mode,
                ms_gating_req,
                rev_rc,
            );
            // C.S0005-E requires the assignment to carry REV_PWR_CNTL_DELAY
            // when reverse FCH gating is enabled and overhead does not supply
            // it. The BTS uses the same value to select valid FPC slots.
            ecam.rev_pwr_cntl_delay = ecam
                .rev_fch_gating_mode
                .then_some(RC3_GATED_REV_PWR_CNTL_DELAY);
            if let Some(rlgain_adj) = rc12_rlgain_adj(traffic_config.rc12_rlgain_adj_db, rev_rc) {
                ecam.rlgain_adj = rlgain_adj;
            }
            ecam.freq_incl = true;
            ecam.band_class = overhead.band_class;
            ecam.cdma_freq = overhead.cdma_freq;
            ecam.bypass_alert_answer = bypass_alert_answer;
            info!(
                "BSC: ECAM detail walsh={} {} sdu_hex={}",
                walsh_code,
                ecam.describe(),
                ecam.encoded_sdu_hex()
            );
            (
                PagingChannelMessage::ExtendedChannelAssignment(ecam),
                MessageId::ExtChannelAssignment,
                CHANNEL_ASSIGN_MODE_EXTENDED_TRAFFIC,
                walsh_code,
                bypass_alert_answer,
            )
        } else {
            let (for_rc, rev_rc) = assigned_rcs
                .or_else(|| {
                    select_initial_traffic_rcs(
                        traffic_config,
                        &for_rcs,
                        &rev_rcs,
                        for_pref,
                        rev_pref,
                        mob_p_rev,
                    )
                })
                .ok_or_else(|| {
                    "no configured RC pair available for legacy CAM assignment".to_string()
                })?;
            if !matches!((for_rc, rev_rc), (1, 1) | (2, 2)) {
                return Err(format!(
                    "legacy CAM cannot represent selected RC{}/{}",
                    for_rc, rev_rc
                )
                .into());
            }
            let extended_cam = extended_cam_supported(serving_band_class, mob_p_rev);
            let cam = if (for_rc, rev_rc) == (1, 1) && (is_bc0 || !extended_cam) {
                ChannelAssignmentMessage::new_traffic_assignment(walsh_code, 0)
            } else if extended_cam {
                let default_config = channel_default_config_for_rcs(for_rc, rev_rc)
                    .ok_or_else(|| format!("legacy CAM cannot represent RC{for_rc}/{rev_rc}"))?;
                // Under GRANTED_MODE '10' the mobile starts on the default
                // multiplex option of its requested service option (C.S0005-A
                // §2.6.4.1), so that mode is granted only when that default is
                // the assigned RC pair. DEFAULT_CONFIG (C.S0005-A Table
                // 3.7.2.3.2.8-3) still names the assigned RCs. A BTS without
                // the BTS Setup Service Option (A.S0003-A §6.2.5) reads it.
                let so_default_matches = for_rc == rev_rc
                    && requested_service_option.and_then(service_option_default_rc) == Some(for_rc);
                let granted_mode = if so_default_matches && !needs_service_negotiation {
                    ChannelAssignmentGrantedMode::RequestedService
                } else {
                    ChannelAssignmentGrantedMode::DefaultConfiguration
                };
                ChannelAssignmentMessage::new_extended_traffic_assignment(
                    walsh_code,
                    0,
                    default_config,
                    granted_mode,
                    bypass_alert_answer,
                )
            } else {
                return Err(format!(
                    "RC{for_rc}/{rev_rc} CAM needs ASSIGN_MODE 100, which MOB_P_REV {mob_p_rev} does not support in band class {serving_band_class}"
                )
                .into());
            };
            let assign_mode = cam.assign_mode;
            let bypass_signaled = cam.bypass_alert_answer.unwrap_or(false);
            (
                PagingChannelMessage::ChannelAssignment(cam),
                MessageId::ChannelAssignment,
                assign_mode,
                walsh_code,
                bypass_signaled,
            )
        };
        mobiles.update(addr, |ms| {
            if let Some(tc) = ms.find_traffic_channel_by_walsh_mut(walsh_code) {
                tc.bypass_alert_answer = bypass_signaled;
            }
        });

        let sdu = message.to_sdu();

        // The BSC learns the assignment arrived when the mobile appears on the
        // reverse traffic channel, so neither message requests a Layer 2 ack.
        access_tx.send_directed_fpch(Some(cell_params.cell), addr, msg_id, message, sdu, false)?;
        // C.S0005-E 3.6.3.3 and 3.6.3.5 mark common-channel reception inactive on assignment.
        mobiles.update(addr, |mobile| mobile.last_access_activity = None);

        info!(
            "BSC: sending {} (assign_mode=0b{:03b}, walsh={}, ack_seq={})",
            if msg_id == MessageId::ExtChannelAssignment {
                "Extended Channel Assignment Message"
            } else {
                "Channel Assignment Message"
            },
            assign_mode,
            code_chan,
            ack_msg_seq,
        );
        Ok(())
    }
}

#[cfg(test)]
mod band_class_tests {
    use super::*;

    #[test]
    fn bc1_never_forces_modern_so1_mobile_onto_bc0_legacy_cam() {
        assert!(should_use_ecam(6, true, 1));
        assert!(!should_use_ecam(6, true, 0));
    }

    #[test]
    fn bc1_always_uses_service_negotiation() {
        assert_eq!(
            TrafficAssignmentService::service_negotiation_mode(
                3,
                (1, 1),
                SERVICE_OPTION_BASIC_VOICE,
                1,
            ),
            ServiceNegotiationMode::ServiceNegotiation
        );
    }

    #[test]
    fn reverse_fch_gating_requires_bts_config_mobile_request_and_supported_rc() {
        assert!(reverse_fch_gating_enabled(true, true, 3));
        assert!(!reverse_fch_gating_enabled(false, true, 3));
        assert!(!reverse_fch_gating_enabled(true, false, 3));
        assert!(!reverse_fch_gating_enabled(true, true, 2));
    }

    #[test]
    fn rlgain_adj_setting_applies_to_rc1_and_rc2_within_the_field_range() {
        assert_eq!(rc12_rlgain_adj(-4, 1), Some(-4));
        assert_eq!(rc12_rlgain_adj(-4, 2), Some(-4));
        assert_eq!(rc12_rlgain_adj(-12, 2), Some(-8));
        assert_eq!(rc12_rlgain_adj(9, 1), Some(7));
        assert_eq!(rc12_rlgain_adj(-4, 3), None);
    }

    #[test]
    fn bypass_alert_answer_applies_only_to_the_called_mobile() {
        assert!(bypass_alert_answer_for(true, Some(VoiceLegRole::Callee)));
        assert!(!bypass_alert_answer_for(true, Some(VoiceLegRole::Caller)));
        assert!(!bypass_alert_answer_for(true, None));
        assert!(!bypass_alert_answer_for(false, Some(VoiceLegRole::Callee)));
    }
}

impl Bsc {
    pub(super) fn assign_traffic_channel_to_mobile(
        &mut self,
        fwd_address: &MsAddress,
        handle: BtsTrafficChannelHandle,
        service_option: u16,
        origination_service_option: Option<u16>,
        service_ref_id: u8,
        session_id: Option<Uuid>,
        leg_role: Option<VoiceLegRole>,
        a1_call_id: Option<u64>,
    ) -> (u8, (u8, u8)) {
        let assigned_rcs = (handle.for_rc, handle.rev_rc);
        let cell_params = self.serving_params(fwd_address);
        let service_negotiation_mode = self
            .mobiles
            .get(fwd_address)
            .map(|ms| {
                TrafficAssignmentService::service_negotiation_mode(
                    ms.mob_p_rev,
                    assigned_rcs,
                    service_option,
                    cell_params.overhead.band_class.unwrap_or(0),
                )
            })
            .unwrap_or(ServiceNegotiationMode::ServiceOptionNegotiation);
        self.traffic_assignment.assign_channel_to_mobile(
            &mut self.mobiles,
            &mut self.voice,
            &cell_params.overhead,
            fwd_address,
            handle,
            service_option,
            origination_service_option,
            service_ref_id,
            service_negotiation_mode,
            vec![cell_params.pilot_offset as u16],
            session_id,
            leg_role,
            a1_call_id,
        )
    }

    /// Apply an operator-issued reverse-power target override (or
    /// clear) to the traffic channel matching `walsh_code` and reply on
    /// the request's response channel.
    pub(crate) fn handle_traffic_power_override_request(
        &mut self,
        req: TrafficPowerOverrideRequest,
    ) {
        let TrafficPowerOverrideRequest {
            cell,
            walsh_code,
            action,
            response_tx,
        } = req;
        let mut response = Err(format!(
            "active traffic channel walsh={} not found",
            walsh_code
        ));
        let mut should_publish = false;

        if let Some(snapshot) = self.mobiles.update_tc(cell, walsh_code, |_, tc| {
            match action {
                TrafficPowerOverrideAction::SetTargetEbNtDb(requested_db) => {
                    let applied_db = tc.power_control.set_manual_target_override_db(requested_db);
                    info!(
                        "BSC: set reverse power target override walsh={} SO={} requested={:.2} dB applied={:.2} dB auto_target={:.2} dB",
                        walsh_code,
                        tc.service_option,
                        requested_db,
                        applied_db,
                        tc.power_control.target_eb_nt_db,
                    );
                }
                TrafficPowerOverrideAction::Clear => {
                    let cleared = tc.power_control.clear_manual_target_override_db();
                    info!(
                        "BSC: cleared reverse power target override walsh={} SO={} resumed_auto_target={:.2} dB had_override={}",
                        walsh_code,
                        tc.service_option,
                        tc.power_control.target_eb_nt_db,
                        cleared.is_some(),
                    );
                }
            }
            traffic_channel_power_snapshot(tc)
        }) {
            response = Ok(snapshot);
            should_publish = true;
        }

        if should_publish {
            self.publish_mobiles();
        }

        let _ = response_tx.send(response);
    }
}

/// IOS cause 21H (A.S0014 Cause element).
const CAUSE_NO_RADIO_RESOURCE_AVAILABLE: u8 = 0x21;

/// The serving cell has no free Walsh code or traffic channel.
#[derive(Debug)]
pub(crate) struct NoTrafficChannelAvailable;

impl std::fmt::Display for NoTrafficChannelAvailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no Walsh codes available for voice traffic channel")
    }
}

impl std::error::Error for NoTrafficChannelAvailable {}
