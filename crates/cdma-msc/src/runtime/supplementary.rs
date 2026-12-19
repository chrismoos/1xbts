//! Call waiting and three-way calling on the MSC runtime: offer, answer,
//! swap, third party calls, the conference bridge, releases and T62.

use std::time::{Duration, Instant};

use cdma_ios::{
    CallControlState, ConnectMessage, EncodedA1Message, FlashWithInformationAckMessage,
    FlashWithInformationMessage, MsInformationRecords, ProcedureMessage, Tag, VoiceBearerFrame,
};
use log::{debug, info, warn};

use crate::call_control::CallId;
use crate::circuit::M2mCall;
use crate::conference::{ConferenceBridge, Injection, InjectionKind, MediaEndpoint};
use crate::grpc::events_proto::v1 as events_proto;
use crate::media_gateway::{
    CallHandle, CreateCallRequest, MediaGatewayEvent, ReleaseCause, VocoderFrame,
};
use crate::media_gateway_service::{
    send_alert_with_information, send_forward_bearer_frame, send_progress_ringback,
    send_progress_tones_off,
};
use crate::supplementary::{
    Action, CwRefusal, FarEnd, FarEndInfo, FeatureState, FlashInput, InCallFeature, InboundSip,
    Outcome, Party, PartyTimer, PendingFlashAck, Recall, Reoffer, ToneSignal, attach_third_party,
    call_waiting_indicator_record, call_waiting_records, classify_flash, may_offer_call_waiting,
    offer_call_waiting, on_adding_on_timeout, on_cw_no_answer, on_far_end_released, on_flash,
    recall_far_end, single_record, third_party_failed, tone_record,
};

use super::{MscA1Endpoint, MscRuntime};

/// RFC 3261 21.4.18 Temporarily Unavailable, the no-answer treatment of a waiting SIP caller.
const SIP_STATUS_TEMPORARILY_UNAVAILABLE: u16 = 480;

#[derive(Debug, Default)]
pub(super) struct SubscriberFeatureDetail {
    pub other_party_number: Option<String>,
    pub forward_to: Option<String>,
    pub message_count: Option<u32>,
}

impl MscRuntime {
    fn circuit_for_call(&self, call_id: CallId) -> Option<u16> {
        self.circuits
            .circuits
            .iter()
            .find(|(_, session)| session.call_id == call_id)
            .map(|(circuit_id, _)| *circuit_id)
    }

    fn first_far_end(&self, call_id: CallId) -> Option<FarEnd> {
        if let Some(call) = self.circuits.m2m_calls.get(&call_id) {
            return Some(FarEnd::Mobile(call.peer(call_id)));
        }
        let circuit = self.circuit_for_call(call_id)?;
        let session = self.circuits.circuits.get(&circuit)?;
        cdma_voice::VoiceCodec::from_service_option(session.service_option)?;
        session
            .media_gateway_handle
            .or_else(|| {
                self.controller
                    .snapshot(call_id)
                    .and_then(|snapshot| snapshot.media_gateway_handle)
            })
            .map(FarEnd::Sip)
    }

    fn first_far_end_number(&self, call_id: CallId) -> Option<String> {
        self.mt_call
            .callers
            .get(&call_id)
            .and_then(|caller| caller.number.as_ref())
            .or_else(|| self.mo_call.mo_calling_numbers.get(&call_id))
            .cloned()
    }

    /// True when a mobile originator's identity is withheld from the party it
    /// calls (S.R0006-509).
    pub(super) async fn outbound_caller_privacy(&self, caller: CallId) -> bool {
        let profile = self.service_profile(caller).await;
        crate::caller_identity::resolve_presentation(
            profile.cnir_mode,
            self.mo_call.mo_presentation.get(&caller).copied(),
        ) == crate::caller_identity::Presentation::Restricted
    }

    pub(super) async fn outbound_caller_name(&self, caller: CallId) -> Option<String> {
        let subscriber_id = self.media_gw.subscriber_for_call(caller)?;
        if let Some(name) = self.service_profile(caller).await.caller_id_name {
            return Some(name);
        }
        match self
            .config
            .hlr_repo
            .get_subscriber_by_id(subscriber_id)
            .await
        {
            Ok(found) => found
                .map(|resolved| resolved.subscriber.display_name)
                .filter(|name| !name.trim().is_empty()),
            Err(error) => {
                warn!("MSC: subscriber lookup failed for {subscriber_id}: {error}");
                None
            }
        }
    }

    /// The alert records for a terminating mobile from its stored caller.
    pub(super) async fn alert_records_for(
        &self,
        callee: CallId,
    ) -> Option<cdma_ios::MsInformationRecords> {
        let profile = self.service_profile(callee).await;
        let records = crate::caller_identity::alert_records(
            self.mt_call.callers.get(&callee),
            &profile,
            &self.config.hlr_repo,
        )
        .await;
        if self.mt_call.recalls.contains(&callee) {
            Some(crate::supplementary::with_recall_alert(records))
        } else {
            records
        }
    }

    /// Creates the party of a call from its two-party state. A mobile-to-mobile
    /// link is replaced by the party until the party dissolves.
    fn ensure_party(&mut self, call_id: CallId) -> bool {
        if self.supplementary.parties.contains_key(&call_id) {
            return true;
        }
        let Some(first) = self.first_far_end(call_id) else {
            return false;
        };
        let mut party = Party::new(
            first,
            FarEndInfo::answered(self.first_far_end_number(call_id)),
            None,
        );
        if let FarEnd::Mobile(peer) = first {
            party.original_m2m = self.circuits.m2m_calls.remove(&call_id);
            self.circuits.m2m_calls.remove(&peer);
        }
        self.supplementary.set_owner(first, call_id);
        self.supplementary.parties.insert(call_id, party);
        self.reroute(call_id);
        info!(
            "MSC: supplementary party created call_id={} far_end={:?}",
            call_id.0, first
        );
        true
    }

    /// Drops a party that is back to two-way with one far end, restoring the
    /// mobile-to-mobile link when the far end is a mobile.
    fn dissolve_if_plain(&mut self, call_id: CallId) {
        let Some(party) = self.supplementary.parties.get(&call_id) else {
            return;
        };
        if !party.is_plain() || party.cw_cancelled_for_call {
            return;
        }
        let party = self
            .supplementary
            .parties
            .remove(&call_id)
            .expect("party exists");
        for far_end in party.far_ends.keys() {
            self.supplementary.clear_owner(*far_end);
        }
        if let Some(FarEnd::Mobile(peer)) = party.selected {
            let call = party
                .original_m2m
                .filter(|call| call.peer(call_id) == peer)
                .unwrap_or(M2mCall {
                    caller: peer,
                    callee: call_id,
                });
            self.circuits.m2m_calls.insert(call.caller, call);
            self.circuits.m2m_calls.insert(call.callee, call);
        }
        debug!("MSC: supplementary party dissolved call_id={}", call_id.0);
    }

    /// Installs the bearer routes of a party. The mobile hears only its
    /// selected far end, and this is the only writer of its peer circuit and
    /// gateway handle while the party exists.
    pub(super) fn reroute(&mut self, call_id: CallId) {
        let Some(selected) = self.supplementary.parties.get(&call_id).map(Party::routed) else {
            return;
        };
        let Some(own) = self.circuit_for_call(call_id) else {
            return;
        };
        if let Some(old_peer) = self
            .circuits
            .circuits
            .get_mut(&own)
            .and_then(|session| session.peer_circuit_id.take())
            && let Some(peer) = self.circuits.circuits.get_mut(&old_peer)
            && peer.peer_circuit_id == Some(own)
        {
            peer.peer_circuit_id = None;
        }
        let handle = match selected {
            Some(FarEnd::Mobile(peer_call)) => {
                if let Some(peer) = self.circuit_for_call(peer_call) {
                    if let Some(stale) = self
                        .circuits
                        .circuits
                        .get_mut(&peer)
                        .and_then(|session| session.peer_circuit_id.replace(own))
                        && stale != own
                        && let Some(session) = self.circuits.circuits.get_mut(&stale)
                    {
                        session.peer_circuit_id = None;
                    }
                    if let Some(session) = self.circuits.circuits.get_mut(&own) {
                        session.peer_circuit_id = Some(peer);
                    }
                }
                None
            }
            Some(FarEnd::Sip(handle)) => {
                self.media_gw.media_gateway_calls.insert(handle, call_id);
                Some(handle)
            }
            None => None,
        };
        if let Some(session) = self.circuits.circuits.get_mut(&own) {
            session.media_gateway_handle = handle;
        }
        if let Err(error) = self.controller.set_media_gateway_handle(call_id, handle) {
            debug!("MSC: no call to route for call_id={}: {}", call_id.0, error);
        }
        self.update_hold_sources(call_id);
    }

    /// Plays the hold source to every answered mobile far end the party does
    /// not route to the controlling mobile, and stops it for the others.
    fn update_hold_sources(&mut self, owner: CallId) {
        let Some(party) = self.supplementary.parties.get(&owner) else {
            return;
        };
        let connected: Vec<FarEnd> = party
            .routed()
            .into_iter()
            .chain(party.conference_members().into_iter().flatten())
            .collect();
        let held: Vec<(FarEnd, bool)> = party
            .far_ends
            .iter()
            .map(|(far_end, info)| (*far_end, info.answered && !connected.contains(far_end)))
            .collect();
        let mut mobiles = Vec::new();
        for (far_end, held) in held {
            match far_end {
                FarEnd::Mobile(call_id) => mobiles.push((call_id, held)),
                FarEnd::Sip(handle) => self.set_sip_hold(handle, held),
            }
        }
        let source = self.config.supplementary.hold_source;
        for (call_id, held) in mobiles {
            let Some(circuit) = self.circuit_for_call(call_id) else {
                continue;
            };
            let injected = self
                .supplementary
                .injections
                .get(&circuit)
                .is_some_and(|injection| injection.kind == InjectionKind::Hold);
            if held && !injected {
                let Some(codec) = self.circuit_codec(circuit) else {
                    continue;
                };
                match Injection::hold(codec, source) {
                    Ok(injection) => {
                        debug!("MSC: hold source {source:?} on call_id={}", call_id.0);
                        self.supplementary.injections.insert(circuit, injection);
                    }
                    Err(error) => {
                        warn!("MSC: hold source for call_id={} failed: {error}", call_id.0)
                    }
                }
            } else if !held && injected {
                self.supplementary.injections.remove(&circuit);
            }
        }
    }

    fn set_sip_hold(&mut self, handle: CallHandle, hold: bool) {
        let changed = if hold {
            self.supplementary.sip_held.insert(handle)
        } else {
            self.supplementary.sip_held.remove(&handle)
        };
        if !changed {
            return;
        }
        let Some(gateway) = self.config.media_gateway.clone() else {
            return;
        };
        debug!("MSC: SIP hold={hold} handle={}", handle.0);
        tokio::spawn(async move {
            if let Err(error) = gateway.set_hold(handle, hold).await {
                warn!("MSC: SIP hold={hold} for {handle:?} failed: {error}");
            }
        });
    }

    /// The in-band call waiting burst over the controlling mobile's voice
    /// (S.R0006-507 Table 5, call waiting notification).
    fn play_call_waiting_tone(&mut self, owner: CallId) {
        let Some(circuit) = self.circuit_for_call(owner) else {
            return;
        };
        let Some(codec) = self.circuit_codec(circuit) else {
            return;
        };
        match Injection::call_waiting_tone(codec) {
            Ok(injection) => {
                self.supplementary.injections.insert(circuit, injection);
            }
            Err(error) => warn!(
                "MSC: call waiting tone for call_id={} failed: {error}",
                owner.0
            ),
        }
    }

    /// Runs every 20 ms while a conference or an injection exists.
    pub(super) async fn supplementary_media_tick(&mut self) {
        if !self.supplementary.conferences.is_empty() {
            self.mix_conferences().await;
        }
        let circuits = &self.circuits.circuits;
        self.supplementary
            .injections
            .retain(|circuit, _| circuits.contains_key(circuit));
        let mut frames = Vec::new();
        self.supplementary
            .injections
            .retain(|circuit, injection| match injection.next_frame() {
                Some(frame) => {
                    frames.push((*circuit, frame));
                    true
                }
                None => false,
            });
        for (circuit_id, frame) in frames {
            if !self
                .circuits
                .circuits
                .get(&circuit_id)
                .is_some_and(|session| session.bearer_remote_ready)
            {
                continue;
            }
            send_forward_bearer_frame(
                &VoiceBearerFrame {
                    circuit_id,
                    rate_bps: frame.rate_bps,
                    payload: frame.payload,
                },
                self.config.voice_bearer.as_ref(),
            )
            .await;
        }
    }

    /// S.R0006-507 1.1 conditions that do not depend on the waiting caller.
    async fn call_waiting_refusal(&mut self, target: CallId) -> Option<CwRefusal> {
        if !self.config.supplementary.call_waiting.enabled {
            return Some(CwRefusal::Disabled);
        }
        if self.controller.state(target) != Some(CallControlState::Connected)
            || self.pending_otapa_calls.contains_key(&target)
        {
            return Some(CwRefusal::NotInConversation);
        }
        let probe = match self.supplementary.parties.get(&target) {
            Some(party) => party.clone(),
            None => Party::new(
                self.first_far_end(target)?,
                FarEndInfo::answered(None),
                None,
            ),
        };
        let profile = self.service_profile(target).await;
        may_offer_call_waiting(&probe, &profile).err()
    }

    async fn service_profile(&self, call_id: CallId) -> cdma_hlr::model::ServiceProfile {
        match self.media_gw.subscriber_for_call(call_id) {
            Some(subscriber_id) => self
                .config
                .hlr_repo
                .get_service_profile(subscriber_id)
                .await
                .unwrap_or_else(|error| {
                    warn!("MSC: service profile lookup failed for {subscriber_id}: {error}");
                    cdma_hlr::model::ServiceProfile::default()
                }),
            None => cdma_hlr::model::ServiceProfile::default(),
        }
    }

    /// Notifies a busy mobile of a waiting call (S.R0006-507 Table 5).
    async fn commit_call_waiting_offer(
        &mut self,
        a1: &dyn MscA1Endpoint,
        target: CallId,
        far_end: FarEnd,
        info: FarEndInfo,
    ) {
        if !self.ensure_party(target) {
            return;
        }
        let mob_p_rev = match self.media_gw.subscriber_for_call(target) {
            Some(subscriber_id) => self
                .config
                .hlr_repo
                .get_registration_binding(subscriber_id)
                .await
                .ok()
                .flatten()
                .and_then(|binding| binding.mob_p_rev),
            None => None,
        };
        let number = info.number.clone();
        let party = self
            .supplementary
            .parties
            .get_mut(&target)
            .expect("party exists");
        party.mob_p_rev = mob_p_rev;
        offer_call_waiting(party, far_end, info, Instant::now());
        self.supplementary.set_owner(far_end, target);
        info!(
            "MSC: call waiting offered call_id={} waiting={:?} caller={:?}",
            target.0, far_end, number
        );
        self.send_call_waiting_notification(a1, target).await;
        self.emit_supplementary(
            target,
            events_proto::SupplementaryFeature::CallWaiting,
            events_proto::SupplementaryAction::Offered,
            number,
            None,
        );
    }

    async fn send_call_waiting_notification(&mut self, a1: &dyn MscA1Endpoint, target: CallId) {
        let Some(party) = self.supplementary.parties.get(&target) else {
            return;
        };
        let Some(waiting) = party.waiting else {
            return;
        };
        let cwi_allowed = party.cwi_allowed();
        if self.config.supplementary.call_waiting.inband_tone {
            self.play_call_waiting_tone(target);
        }
        let Some(party) = self.supplementary.parties.get(&target) else {
            return;
        };
        let caller = party.far_ends.get(&waiting).map(FarEndInfo::caller);
        let profile = self.service_profile(target).await;
        let calling_party =
            crate::caller_identity::alert_records(caller.as_ref(), &profile, &self.config.hlr_repo)
                .await;
        self.send_flash_to_mobile(
            a1,
            target,
            call_waiting_records(calling_party, cwi_allowed),
            true,
        )
        .await;
    }

    /// Busy treatment for an inbound SIP call: returns true when the call is
    /// waiting at the busy mobile instead of being rejected.
    pub(super) async fn offer_inbound_sip_call_waiting(
        &mut self,
        a1: &dyn MscA1Endpoint,
        subscriber_id: uuid::Uuid,
        session_id: &str,
        caller: &crate::caller_identity::CallerIdentity,
        codec: &str,
    ) -> bool {
        let Some(target) = self.media_gw.active_call_for_subscriber(subscriber_id) else {
            return false;
        };
        if let Some(refusal) = self.call_waiting_refusal(target).await {
            info!(
                "MSC: call waiting refused call_id={} session={session_id}: {refusal:?}",
                target.0
            );
            return false;
        }
        let Some(gateway) = self.config.media_gateway.clone() else {
            return false;
        };
        let service_option = self
            .circuit_for_call(target)
            .and_then(|circuit| self.circuits.circuits.get(&circuit))
            .map(|session| session.service_option)
            .unwrap_or(self.config.default_voice_service_option);
        let handle = match gateway
            .register_inbound_session(session_id.to_string(), service_option)
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                warn!("MSC: failed to register waiting session={session_id}: {error}");
                return false;
            }
        };
        if let Err(error) = gateway.inbound_progress(session_id).await {
            warn!("MSC: inbound_progress failed for waiting session={session_id}: {error}");
        }
        let info = FarEndInfo {
            identity: Some(caller.clone()),
            number: caller.number.clone(),
            inbound_sip: Some(InboundSip {
                session_id: session_id.to_string(),
                codec: codec.to_string(),
            }),
            answered: false,
            outgoing: false,
        };
        self.commit_call_waiting_offer(a1, target, FarEnd::Sip(handle), info)
            .await;
        true
    }

    /// Busy treatment for a mobile caller: returns true when the caller is
    /// waiting at the busy mobile instead of being cleared.
    pub(super) async fn offer_mobile_call_waiting(
        &mut self,
        a1: &dyn MscA1Endpoint,
        subscriber_id: uuid::Uuid,
        caller: CallId,
        calling_number: Option<String>,
    ) -> bool {
        let Some(target) = self.media_gw.active_call_for_subscriber(subscriber_id) else {
            return false;
        };
        if target == caller {
            return false;
        }
        if let Some(refusal) = self.call_waiting_refusal(target).await {
            info!(
                "MSC: call waiting refused call_id={} caller_call_id={}: {refusal:?}",
                target.0, caller.0
            );
            return false;
        }
        let info = FarEndInfo {
            identity: self.mo_call.caller_identity(caller),
            number: calling_number,
            inbound_sip: None,
            answered: false,
            outgoing: false,
        };
        self.commit_call_waiting_offer(a1, target, FarEnd::Mobile(caller), info)
            .await;
        true
    }

    /// Assignment Complete of a mobile caller that waits at a busy mobile.
    /// Returns true when the call belongs to a party.
    pub(super) async fn complete_waiting_mobile_assignment(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
    ) -> bool {
        let Some(owner) = self.supplementary.mobile_owner.get(&call_id).copied() else {
            return false;
        };
        let Some(info) = self
            .supplementary
            .parties
            .get(&owner)
            .and_then(|party| party.far_ends.get(&FarEnd::Mobile(call_id)))
            .cloned()
        else {
            return false;
        };
        if info.outgoing {
            self.alert_third_party_mobile(a1, owner, call_id).await;
            return true;
        }
        if info.answered {
            self.connect_waiting_mobile(a1, call_id).await;
            self.reroute(owner);
            return true;
        }
        self.media.start_ringback_for_call(
            call_id,
            &self.controller,
            &self.circuits,
            self.config.voice_bearer.as_ref(),
            self.config.media_ringback_enabled,
            self.config.media_ringback_type,
            Some(&self.config.hlr_repo),
        );
        if self.config.send_tones_alert {
            send_progress_ringback(a1, call_id, &mut self.controller).await;
        }
        true
    }

    async fn connect_waiting_mobile(&mut self, a1: &dyn MscA1Endpoint, call_id: CallId) {
        if !matches!(
            self.controller.state(call_id),
            Some(CallControlState::Assigned | CallControlState::Alerting)
        ) {
            debug!(
                "MSC: waiting caller call_id={} answered before its assignment completed",
                call_id.0
            );
            return;
        }
        send_progress_tones_off(a1, call_id, &mut self.controller).await;
        if let Err(error) = self
            .controller
            .apply_from_bsc(call_id, &ProcedureMessage::Connect(ConnectMessage))
        {
            warn!(
                "MSC: failed to connect waiting caller call_id={}: {}",
                call_id.0, error
            );
        }
        self.media.stop_ringback_for_call(call_id, &self.circuits);
    }

    /// Sends A1 Flash with Information on a mobile's context (A.S0014-D 2.2.1.1).
    /// With `want_ack` a Tag is included and T62 runs until the Ack arrives.
    pub(super) async fn send_flash_to_mobile(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
        records: MsInformationRecords,
        want_ack: bool,
    ) -> Option<u32> {
        let tag = want_ack.then(|| {
            let tag = self.supplementary.allocate_tag();
            self.supplementary.pending_acks.insert(
                tag,
                PendingFlashAck {
                    call_id,
                    records: records.clone(),
                    attempts: 0,
                    deadline: Instant::now() + crate::supplementary::FLASH_ACK_TIMEOUT,
                },
            );
            Tag(tag)
        });
        let message = FlashWithInformationMessage {
            tag,
            ms_information_records: Some(records),
            ..Default::default()
        };
        if let Err(error) = self.controller.apply_from_msc(
            call_id,
            &ProcedureMessage::FlashWithInformation(message.clone()),
        ) {
            warn!(
                "MSC: Flash with Information not allowed on call_id={}: {}",
                call_id.0, error
            );
            if let Some(Tag(tag)) = tag {
                self.supplementary.pending_acks.remove(&tag);
            }
            return None;
        }
        let payload = match message.encode() {
            Ok(payload) => payload,
            Err(error) => {
                warn!("MSC: failed to encode Flash with Information: {error}");
                return None;
            }
        };
        info!(
            "MSC: A1 tx FlashWithInformation call_id={} tag={:?}",
            call_id.0,
            tag.map(|tag| tag.0)
        );
        if let Err(error) = a1
            .send(EncodedA1Message::from_message_for_call(
                &cdma_ios::Message::new(cdma_ios::MessageType::FlashWithInformation, payload),
                Some(call_id.0),
            ))
            .await
        {
            warn!(
                "MSC: failed to send Flash with Information call_id={}: {}",
                call_id.0, error
            );
        }
        tag.map(|tag| tag.0)
    }

    /// Returns the records of the acknowledged flash.
    pub(super) fn handle_flash_ack(
        &mut self,
        call_id: CallId,
        ack: &FlashWithInformationAckMessage,
    ) -> Option<MsInformationRecords> {
        match self.supplementary.pending_acks.remove(&ack.tag.0) {
            Some(pending) if pending.call_id == call_id => {
                debug!(
                    "MSC: Flash with Information acknowledged call_id={} tag={}",
                    call_id.0, ack.tag.0
                );
                return Some(pending.records);
            }
            Some(pending) => {
                self.supplementary.pending_acks.insert(ack.tag.0, pending);
                warn!(
                    "MSC: Flash with Information Ack tag={} on unexpected call_id={}",
                    ack.tag.0, call_id.0
                );
            }
            None => debug!(
                "MSC: Flash with Information Ack for unknown tag={} call_id={}",
                ack.tag.0, call_id.0
            ),
        }
        None
    }

    /// A flash from the mobile (A.S0014-D 2.2.1.1, C.S0005-E 2.7.2.3.2.3).
    pub(super) async fn handle_flash(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
        flash: FlashWithInformationMessage,
    ) {
        let input = classify_flash(
            &flash,
            super::decode_called_party_bcd_number(flash.called_party_bcd_number.as_ref()),
        );
        let digits = match &input {
            FlashInput::Bare => None,
            FlashInput::Digits(digits) | FlashInput::FeatureCode(digits) => Some(digits.clone()),
        };
        info!("MSC: flash from call_id={} input={:?}", call_id.0, input);
        self.emit_supplementary(
            call_id,
            events_proto::SupplementaryFeature::Flash,
            events_proto::SupplementaryAction::FlashReceived,
            None,
            digits.clone(),
        );
        if !self.ensure_party(call_id) {
            self.deny_flash(a1, call_id, digits).await;
            return;
        }
        let connected = self.controller.state(call_id) == Some(CallControlState::Connected);
        let three_way_config = &self.config.supplementary.three_way_calling;
        let three_way = (three_way_config.enabled
            && self
                .service_profile(call_id)
                .await
                .three_way_calling_authorized)
            .then_some(crate::supplementary::ADDING_ON_TIMEOUT);
        let party = self
            .supplementary
            .parties
            .get_mut(&call_id)
            .expect("party exists");
        let (outcome, actions) = on_flash(
            party,
            input,
            connected,
            &self.supplementary.features,
            three_way,
            Instant::now(),
        );
        self.execute_actions(a1, call_id, actions).await;
        self.reroute(call_id);
        let three_way_calling = events_proto::SupplementaryFeature::ThreeWayCalling;
        let (feature, action) = match outcome {
            Outcome::Answered => (
                events_proto::SupplementaryFeature::CallWaiting,
                events_proto::SupplementaryAction::Answered,
            ),
            Outcome::Swapped => (
                events_proto::SupplementaryFeature::CallWaiting,
                events_proto::SupplementaryAction::Swapped,
            ),
            Outcome::FeatureApplied => (
                events_proto::SupplementaryFeature::FeatureCode,
                events_proto::SupplementaryAction::Accepted,
            ),
            Outcome::Denied => (
                events_proto::SupplementaryFeature::Flash,
                events_proto::SupplementaryAction::Denied,
            ),
            Outcome::Held => (three_way_calling, events_proto::SupplementaryAction::Held),
            Outcome::Retrieved => (
                three_way_calling,
                events_proto::SupplementaryAction::Retrieved,
            ),
            Outcome::ThirdPartyCalled => (
                three_way_calling,
                events_proto::SupplementaryAction::ThirdPartyCalled,
            ),
            Outcome::Conferenced => (
                three_way_calling,
                events_proto::SupplementaryAction::Conferenced,
            ),
            Outcome::PartyDropped => (
                three_way_calling,
                events_proto::SupplementaryAction::PartyDropped,
            ),
        };
        let other = self.selected_number(call_id);
        self.emit_supplementary(call_id, feature, action, other, digits);
        self.dissolve_if_plain(call_id);
    }

    async fn deny_flash(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
        digits: Option<String>,
    ) {
        if self.controller.state(call_id) == Some(CallControlState::Connected) {
            self.send_flash_to_mobile(
                a1,
                call_id,
                single_record(tone_record(ToneSignal::AbbreviatedReorder)),
                false,
            )
            .await;
        }
        self.emit_supplementary(
            call_id,
            events_proto::SupplementaryFeature::Flash,
            events_proto::SupplementaryAction::Denied,
            None,
            digits,
        );
    }

    fn selected_number(&self, call_id: CallId) -> Option<String> {
        let party = self.supplementary.parties.get(&call_id)?;
        party
            .far_ends
            .get(&party.selected?)
            .and_then(|info| info.number.clone())
    }

    async fn execute_actions(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
        actions: Vec<Action>,
    ) {
        for action in actions {
            match action {
                Action::Answer(far_end) => self.answer_far_end(a1, call_id, far_end).await,
                Action::Tone(signal) => {
                    self.send_flash_to_mobile(
                        a1,
                        call_id,
                        single_record(tone_record(signal)),
                        false,
                    )
                    .await;
                }
                Action::ApplyFeature(InCallFeature::CancelCallWaiting) => {
                    if let Some(party) = self.supplementary.parties.get_mut(&call_id) {
                        party.cw_cancelled_for_call = true;
                    }
                    info!("MSC: call waiting cancelled for call_id={}", call_id.0);
                }
                Action::ClearCwIndicator => {
                    let allowed = self
                        .supplementary
                        .parties
                        .get(&call_id)
                        .is_some_and(Party::cwi_allowed);
                    if allowed {
                        self.send_flash_to_mobile(
                            a1,
                            call_id,
                            single_record(call_waiting_indicator_record(false)),
                            false,
                        )
                        .await;
                    }
                }
                Action::ReAlert => self.realert_for_waiting(a1, call_id).await,
                Action::Originate(digits) => self.originate_third_party(a1, call_id, digits).await,
                Action::StartConference => self.start_conference(call_id),
                Action::StopConference => {
                    if self.supplementary.conferences.remove(&call_id).is_some() {
                        info!("MSC: conference stopped call_id={}", call_id.0);
                    }
                }
                Action::Release(far_end) => self.release_far_end(a1, far_end).await,
            }
        }
    }

    async fn send_tone(&mut self, a1: &dyn MscA1Endpoint, call_id: CallId, signal: ToneSignal) {
        self.send_flash_to_mobile(a1, call_id, single_record(tone_record(signal)), false)
            .await;
    }

    /// Calls the third party of three-way calling (S.R0006-522 4A). A local
    /// subscriber is paged, any other number goes to the media gateway.
    async fn originate_third_party(
        &mut self,
        a1: &dyn MscA1Endpoint,
        owner: CallId,
        digits: String,
    ) {
        let number = super::normalize_mo_called_number_for_routing(&digits);
        let destination = self
            .mo_call
            .resolve_mo_destination(&number, self.config.hlr_repo.as_ref())
            .await;
        let calling_number = self.own_number(owner).await;
        let restricted = match self.media_gw.subscriber_for_call(owner) {
            Some(subscriber_id) => match self.origination_restriction(subscriber_id).await {
                cdma_hlr::model::OriginationRestriction::Unrestricted => false,
                cdma_hlr::model::OriginationRestriction::Denied => true,
                cdma_hlr::model::OriginationRestriction::SingleNumber(allowed) => allowed != number,
            },
            None => false,
        };
        let far_end = match destination {
            _ if restricted => {
                info!(
                    "MSC: three-way third party {number} is not allowed for call_id={}",
                    owner.0
                );
                None
            }
            Some(destination) => {
                let subscriber_id = destination.subscriber.subscriber_id;
                if self.media_gw.is_subscriber_busy(subscriber_id)
                    || self.media_gw.subscriber_for_call(owner) == Some(subscriber_id)
                    || !self.terminations_offered(subscriber_id).await
                {
                    info!(
                        "MSC: three-way third party {number} is busy for call_id={}",
                        owner.0
                    );
                    None
                } else {
                    let caller = self.mo_call.caller_identity(owner).or_else(|| {
                        Some(crate::caller_identity::CallerIdentity::number(
                            calling_number.clone(),
                        ))
                    });
                    match self.start_mt_call(a1, destination, caller, None).await {
                        Ok(callee) => Some(FarEnd::Mobile(callee)),
                        Err(error) => {
                            warn!(
                                "MSC: three-way page for {number} failed call_id={}: {error:?}",
                                owner.0
                            );
                            None
                        }
                    }
                }
            }
            None => {
                self.create_third_party_sip_leg(owner, &number, calling_number)
                    .await
            }
        };
        let Some(party) = self.supplementary.parties.get_mut(&owner) else {
            return;
        };
        match far_end {
            Some(far_end) => {
                attach_third_party(party, far_end, FarEndInfo::third_party(number.clone()));
                self.supplementary.set_owner(far_end, owner);
                info!(
                    "MSC: three-way third party {number} is {far_end:?} for call_id={}",
                    owner.0
                );
            }
            None => {
                let actions = third_party_failed(party);
                Box::pin(self.execute_actions(a1, owner, actions)).await;
            }
        }
    }

    async fn own_number(&self, call_id: CallId) -> Option<String> {
        let subscriber_id = self.media_gw.subscriber_for_call(call_id)?;
        self.config
            .hlr_repo
            .get_subscriber_by_id(subscriber_id)
            .await
            .ok()
            .flatten()
            .map(|resolved| resolved.subscriber.phone_number)
            .filter(|number| !number.is_empty())
    }

    async fn create_third_party_sip_leg(
        &mut self,
        owner: CallId,
        number: &str,
        calling_number: Option<String>,
    ) -> Option<FarEnd> {
        let gateway = self.config.media_gateway.clone()?;
        let service_option = self
            .circuit_for_call(owner)
            .and_then(|circuit| self.circuits.circuits.get(&circuit))
            .map(|session| session.service_option)?;
        match gateway
            .create_call(CreateCallRequest {
                call_id: owner.0,
                calling_party: calling_number,
                calling_name: self.outbound_caller_name(owner).await,
                called_party: Some(number.to_string()),
                service_option,
                caller_privacy: self.outbound_caller_privacy(owner).await,
                diversion: None,
            })
            .await
        {
            Ok(handle) => Some(FarEnd::Sip(handle)),
            Err(error) => {
                warn!(
                    "MSC: three-way SIP leg to {number} failed call_id={}: {error}",
                    owner.0
                );
                None
            }
        }
    }

    /// Assignment Complete of a paged third party: alert it and play ringback
    /// to the controlling mobile.
    async fn alert_third_party_mobile(
        &mut self,
        a1: &dyn MscA1Endpoint,
        owner: CallId,
        callee: CallId,
    ) {
        let records = self.alert_records_for(callee).await;
        send_alert_with_information(
            a1,
            callee,
            &mut self.controller,
            &mut self.media_gw.alert_sent,
            records,
        )
        .await;
        self.reroute(owner);
        if self.third_party_selected(owner, FarEnd::Mobile(callee)) {
            self.send_tone(a1, owner, ToneSignal::Ringback).await;
        }
    }

    fn third_party_selected(&self, owner: CallId, far_end: FarEnd) -> bool {
        self.supplementary
            .parties
            .get(&owner)
            .is_some_and(|party| party.added == Some(far_end) && party.selected == Some(far_end))
    }

    /// A third party answered (S.R0006-522 5N).
    async fn third_party_answered(
        &mut self,
        a1: &dyn MscA1Endpoint,
        owner: CallId,
        far_end: FarEnd,
    ) {
        let Some(info) = self
            .supplementary
            .parties
            .get_mut(&owner)
            .and_then(|party| party.far_ends.get_mut(&far_end))
        else {
            return;
        };
        info.answered = true;
        let number = info.number.clone();
        if self.third_party_selected(owner, far_end) {
            self.send_tone(a1, owner, ToneSignal::TonesOff).await;
        }
        self.reroute(owner);
        info!(
            "MSC: three-way third party answered call_id={} far_end={far_end:?}",
            owner.0
        );
        self.emit_supplementary(
            owner,
            events_proto::SupplementaryFeature::ThreeWayCalling,
            events_proto::SupplementaryAction::Answered,
            number,
            None,
        );
    }

    /// Connect from a paged third party, after the existing Connect handling.
    pub(super) async fn supplementary_mobile_connected(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
    ) {
        let Some(owner) = self.supplementary.mobile_owner.get(&call_id).copied() else {
            return;
        };
        self.third_party_answered(a1, owner, FarEnd::Mobile(call_id))
            .await;
    }

    fn endpoint_of(&self, far_end: FarEnd) -> Option<MediaEndpoint> {
        match far_end {
            FarEnd::Sip(handle) => Some(MediaEndpoint::Gateway(handle)),
            FarEnd::Mobile(call_id) => self.circuit_for_call(call_id).map(MediaEndpoint::Circuit),
        }
    }

    fn circuit_codec(&self, circuit: u16) -> Option<cdma_voice::VoiceCodec> {
        self.circuits
            .circuits
            .get(&circuit)
            .and_then(|session| cdma_voice::VoiceCodec::from_service_option(session.service_option))
    }

    /// Joins the controlling mobile and both far ends (S.R0006-522 5S). SIP
    /// legs run the controlling circuit's vocoder, because their media gateway
    /// leg is created or registered with that service option.
    fn start_conference(&mut self, owner: CallId) {
        let Some(members) = self
            .supplementary
            .parties
            .get(&owner)
            .and_then(Party::conference_members)
        else {
            return;
        };
        let Some(own) = self.circuit_for_call(owner) else {
            return;
        };
        let Some(own_codec) = self.circuit_codec(own) else {
            return;
        };
        let mut endpoints = vec![(MediaEndpoint::Circuit(own), own_codec)];
        for far_end in members {
            let Some(endpoint) = self.endpoint_of(far_end) else {
                warn!(
                    "MSC: conference member {far_end:?} has no media for call_id={}",
                    owner.0
                );
                continue;
            };
            let codec = match endpoint {
                MediaEndpoint::Circuit(circuit) => self.circuit_codec(circuit),
                MediaEndpoint::Gateway(_) => Some(own_codec),
            };
            if let Some(codec) = codec {
                endpoints.push((endpoint, codec));
            }
            if let FarEnd::Mobile(peer) = far_end
                && let Some(circuit) = self.circuit_for_call(peer)
                && let Some(session) = self.circuits.circuits.get_mut(&circuit)
            {
                session.peer_circuit_id = None;
            }
        }
        match ConferenceBridge::new(&endpoints) {
            Ok(bridge) => {
                info!(
                    "MSC: conference started call_id={} members={bridge:?}",
                    owner.0
                );
                self.supplementary.conferences.insert(owner, bridge);
            }
            Err(error) => warn!("MSC: conference for call_id={} failed: {error}", owner.0),
        }
    }

    /// Takes a reverse bearer frame of a conference member. Returns true when
    /// consumed.
    pub(super) fn conference_circuit_frame(&mut self, frame: &VoiceBearerFrame) -> bool {
        let endpoint = MediaEndpoint::Circuit(frame.circuit_id);
        let Some(bridge) = self
            .supplementary
            .conferences
            .values_mut()
            .find(|bridge| bridge.contains(endpoint))
        else {
            return false;
        };
        if let Err(error) = bridge.push(endpoint, frame.rate_bps, &frame.payload) {
            debug!("MSC: conference input from {endpoint:?} dropped: {error}");
        }
        true
    }

    fn conference_gateway_frame(&mut self, handle: CallHandle, frame: &VocoderFrame) -> bool {
        let endpoint = MediaEndpoint::Gateway(handle);
        let Some(bridge) = self
            .supplementary
            .conferences
            .values_mut()
            .find(|bridge| bridge.contains(endpoint))
        else {
            return false;
        };
        let packed = bridge.codec(endpoint).and_then(|codec| {
            let rate = codec.rate_from_bps(frame.rate_bps)?;
            let bits = codec.primary_traffic_bits(rate);
            (frame.payload.len() == bits).then(|| cdma_voice::pack_voice_bits(&frame.payload, bits))
        });
        match packed {
            Some(packed) => {
                if let Err(error) = bridge.push(endpoint, frame.rate_bps, &packed) {
                    debug!("MSC: conference input from {endpoint:?} dropped: {error}");
                }
            }
            None => {
                debug!("MSC: conference input from {endpoint:?} has an unexpected rate or length")
            }
        }
        true
    }

    /// Mixes every conference once and sends each member its frame. Runs
    /// every 20 ms while a conference exists.
    pub(super) async fn mix_conferences(&mut self) {
        let started = std::time::Instant::now();
        let mut outputs = Vec::new();
        for (owner, bridge) in self.supplementary.conferences.iter_mut() {
            for (endpoint, frame) in bridge.mix() {
                match frame {
                    Ok(frame) => outputs.push((endpoint, frame, bridge.codec(endpoint))),
                    Err(error) => {
                        debug!(
                            "MSC: conference mix for call_id={} failed: {error}",
                            owner.0
                        )
                    }
                }
            }
        }
        for (endpoint, frame, codec) in outputs {
            match endpoint {
                MediaEndpoint::Circuit(circuit_id) => {
                    if !self
                        .circuits
                        .circuits
                        .get(&circuit_id)
                        .is_some_and(|session| session.bearer_remote_ready)
                    {
                        continue;
                    }
                    send_forward_bearer_frame(
                        &VoiceBearerFrame {
                            circuit_id,
                            rate_bps: frame.rate_bps,
                            payload: frame.payload,
                        },
                        self.config.voice_bearer.as_ref(),
                    )
                    .await;
                }
                MediaEndpoint::Gateway(handle) => {
                    let (Some(gateway), Some(codec)) = (self.config.media_gateway.as_ref(), codec)
                    else {
                        continue;
                    };
                    let Some(rate) = codec.rate_from_bps(frame.rate_bps) else {
                        continue;
                    };
                    let payload = cdma_voice::unpack_voice_bits(
                        &frame.payload,
                        codec.primary_traffic_bits(rate),
                    );
                    if let Err(error) = gateway
                        .forward_payload(
                            handle,
                            VocoderFrame {
                                payload,
                                rate_bps: frame.rate_bps,
                            },
                        )
                        .await
                    {
                        debug!("MSC: conference output to {handle:?} failed: {error}");
                    }
                }
            }
        }
        debug!(
            "MSC: conference tick {} us for {} conferences",
            started.elapsed().as_micros(),
            self.supplementary.conferences.len()
        );
    }

    async fn release_far_end(&mut self, a1: &dyn MscA1Endpoint, far_end: FarEnd) {
        self.supplementary.clear_owner(far_end);
        match far_end {
            FarEnd::Sip(handle) => {
                self.media_gw.media_gateway_calls.remove(&handle);
                if let Some(gateway) = self.config.media_gateway.clone()
                    && let Err(error) = gateway
                        .release_call(handle, ReleaseCause::Administrative)
                        .await
                {
                    warn!("MSC: failed to release {handle:?}: {error}");
                }
            }
            FarEnd::Mobile(call_id) => self.clear_mobile_far_end(a1, call_id).await,
        }
    }

    async fn answer_far_end(&mut self, a1: &dyn MscA1Endpoint, owner: CallId, far_end: FarEnd) {
        let inbound = self
            .supplementary
            .parties
            .get(&owner)
            .and_then(|party| party.far_ends.get(&far_end))
            .and_then(|info| info.inbound_sip.clone());
        match far_end {
            FarEnd::Sip(handle) => {
                if let (Some(sip), Some(gateway)) = (inbound, self.config.media_gateway.clone()) {
                    if let Err(error) = gateway.inbound_answer(&sip.session_id, &sip.codec).await {
                        warn!(
                            "MSC: inbound_answer failed for waiting session={}: {error}",
                            sip.session_id
                        );
                    }
                }
                self.media_gw.media_gateway_calls.insert(handle, owner);
            }
            FarEnd::Mobile(caller) => self.connect_waiting_mobile(a1, caller).await,
        }
        info!(
            "MSC: waiting call answered call_id={} far_end={:?}",
            owner.0, far_end
        );
    }

    /// Returns false when the subscriber has no no-answer forwarding.
    async fn forward_unanswered_waiting(
        &mut self,
        a1: &dyn MscA1Endpoint,
        owner: CallId,
        far_end: FarEnd,
        info: &FarEndInfo,
    ) -> bool {
        let Some(subscriber_id) = self.media_gw.subscriber_for_call(owner) else {
            return false;
        };
        let Ok(Some(resolved)) = self
            .config
            .hlr_repo
            .get_subscriber_by_id(subscriber_id)
            .await
        else {
            return false;
        };
        let Some(route) = self
            .forward_route(
                &resolved,
                crate::forwarding::ForwardReason::NoAnswer,
                Some(info.caller()),
            )
            .await
        else {
            return false;
        };
        info!(
            "MSC: waiting caller of call_id={} not answered, forwarding",
            owner.0
        );
        match far_end {
            FarEnd::Sip(handle) => {
                let Some(sip) = info.inbound_sip.clone() else {
                    return false;
                };
                self.media_gw.media_gateway_calls.remove(&handle);
                let leg = crate::forwarding::InboundLeg {
                    session_id: sip.session_id,
                    codec: sip.codec,
                    handle: Some(handle),
                };
                self.forward_inbound_sip(a1, leg, route).await;
            }
            FarEnd::Mobile(caller) => self.forward_mobile_caller(a1, caller, route).await,
        }
        true
    }

    async fn reject_unanswered(
        &mut self,
        a1: &dyn MscA1Endpoint,
        far_end: FarEnd,
        info: &FarEndInfo,
    ) {
        match far_end {
            FarEnd::Sip(_) if info.inbound_sip.is_none() => {
                self.release_far_end(a1, far_end).await;
            }
            FarEnd::Sip(handle) => {
                self.media_gw.media_gateway_calls.remove(&handle);
                if let (Some(sip), Some(gateway)) =
                    (info.inbound_sip.as_ref(), self.config.media_gateway.clone())
                    && let Err(error) = gateway
                        .inbound_reject(&sip.session_id, SIP_STATUS_TEMPORARILY_UNAVAILABLE)
                        .await
                {
                    warn!(
                        "MSC: inbound_reject failed for waiting session={}: {error}",
                        sip.session_id
                    );
                }
            }
            FarEnd::Mobile(caller) => self.clear_mobile_far_end(a1, caller).await,
        }
    }

    pub(super) async fn clear_mobile_far_end(&mut self, a1: &dyn MscA1Endpoint, call_id: CallId) {
        self.supplementary.mobile_owner.remove(&call_id);
        self.send_clear_command_for_leg(a1, call_id).await;
        self.mt_page_retry.cancel(call_id);
        self.mt_call.mt_plans.remove(&(call_id.0 as u32));
        self.controller.remove_call(call_id);
        self.stop_media_for_call(call_id);
        a1.release_call(call_id);
    }

    /// Gateway events for a far end of a party. Returns true when consumed.
    pub(super) async fn supplementary_gateway_event(
        &mut self,
        a1: &dyn MscA1Endpoint,
        event: &MediaGatewayEvent,
    ) -> bool {
        match event {
            MediaGatewayEvent::Released { handle, .. }
            | MediaGatewayEvent::Failed { handle, .. } => {
                let Some(owner) = self.supplementary.handle_owner.get(handle).copied() else {
                    return false;
                };
                self.far_end_released(a1, owner, FarEnd::Sip(*handle)).await
            }
            MediaGatewayEvent::MediaFrame {
                handle, payload, ..
            } => {
                if self.conference_gateway_frame(*handle, payload) {
                    return true;
                }
                let Some(owner) = self.supplementary.handle_owner.get(handle) else {
                    return false;
                };
                if self
                    .circuit_for_call(*owner)
                    .is_some_and(|circuit| self.supplementary.injections.contains_key(&circuit))
                {
                    return true;
                }
                self.supplementary
                    .parties
                    .get(owner)
                    .is_some_and(|party| party.routed() != Some(FarEnd::Sip(*handle)))
            }
            MediaGatewayEvent::Ringing { handle, .. }
            | MediaGatewayEvent::Answered { handle, .. } => {
                let Some(owner) = self.supplementary.handle_owner.get(handle).copied() else {
                    return false;
                };
                let far_end = FarEnd::Sip(*handle);
                let outgoing = self
                    .supplementary
                    .parties
                    .get(&owner)
                    .and_then(|party| party.far_ends.get(&far_end))
                    .is_some_and(|info| info.outgoing);
                if !outgoing {
                    return false;
                }
                if matches!(event, MediaGatewayEvent::Answered { .. }) {
                    self.third_party_answered(a1, owner, far_end).await;
                } else if self.third_party_selected(owner, far_end)
                    && !self.config.sip_ringback_disable
                {
                    self.send_tone(a1, owner, ToneSignal::Ringback).await;
                }
                true
            }
            _ => false,
        }
    }

    /// An inbound SIP CANCEL for a waiting call. Returns true when consumed.
    pub(super) async fn supplementary_inbound_cancel(
        &mut self,
        a1: &dyn MscA1Endpoint,
        session_id: &str,
    ) -> bool {
        let Some((owner, far_end)) = self.supplementary.waiting_inbound_session(session_id) else {
            return false;
        };
        info!(
            "MSC: waiting caller abandoned session={session_id} call_id={}",
            owner.0
        );
        self.far_end_released(a1, owner, far_end).await;
        self.emit_supplementary(
            owner,
            events_proto::SupplementaryFeature::CallWaiting,
            events_proto::SupplementaryAction::Abandoned,
            None,
            None,
        );
        true
    }

    /// A far end left the party. Returns false when the party had no feature
    /// state, so the existing two-party release must run.
    async fn far_end_released(
        &mut self,
        a1: &dyn MscA1Endpoint,
        owner: CallId,
        far_end: FarEnd,
    ) -> bool {
        self.supplementary.clear_owner(far_end);
        let Some(party) = self.supplementary.parties.get_mut(&owner) else {
            return false;
        };
        let feature = match party.state {
            FeatureState::AddingOn | FeatureState::HoldingTwoWay | FeatureState::ThreeWay => {
                events_proto::SupplementaryFeature::ThreeWayCalling
            }
            _ => events_proto::SupplementaryFeature::CallWaiting,
        };
        let Some(actions) = on_far_end_released(party, far_end) else {
            self.restore_plain_link(owner, far_end);
            return false;
        };
        if let FarEnd::Sip(handle) = far_end {
            self.media_gw.media_gateway_calls.remove(&handle);
        }
        info!(
            "MSC: far end {:?} left call_id={} state={:?}",
            far_end, owner.0, party.state
        );
        self.execute_actions(a1, owner, actions).await;
        self.reroute(owner);
        self.emit_supplementary(
            owner,
            feature,
            events_proto::SupplementaryAction::PartyLeft,
            None,
            None,
        );
        self.dissolve_if_plain(owner);
        true
    }

    /// The only far end of a plain party left. The party goes away and the
    /// two-party link is put back so the existing release clears both sides.
    fn restore_plain_link(&mut self, owner: CallId, far_end: FarEnd) {
        let Some(party) = self.supplementary.parties.remove(&owner) else {
            return;
        };
        if let FarEnd::Mobile(peer) = far_end {
            let call = party.original_m2m.unwrap_or(M2mCall {
                caller: peer,
                callee: owner,
            });
            self.circuits.m2m_calls.insert(call.caller, call);
            self.circuits.m2m_calls.insert(call.callee, call);
        }
    }

    /// Alerts the controlling mobile on its existing context for the waiting
    /// caller after the selected far end left (A.S0013-D 3.6.2, 7D).
    async fn realert_for_waiting(&mut self, a1: &dyn MscA1Endpoint, owner: CallId) {
        let recall_timeout = crate::supplementary::CALL_WAITING_RECALL_TIMEOUT;
        let Some(party) = self.supplementary.parties.get_mut(&owner) else {
            return;
        };
        party.deadline = Some((Instant::now() + recall_timeout, PartyTimer::CwNoAnswer));
        let caller = party
            .waiting
            .and_then(|waiting| party.far_ends.get(&waiting))
            .map(FarEndInfo::caller);
        let profile = self.service_profile(owner).await;
        let records =
            crate::caller_identity::alert_records(caller.as_ref(), &profile, &self.config.hlr_repo)
                .await;
        info!(
            "MSC: re-alerting call_id={} for the waiting caller",
            owner.0
        );
        self.media_gw.alert_sent.remove(&owner);
        send_alert_with_information(
            a1,
            owner,
            &mut self.controller,
            &mut self.media_gw.alert_sent,
            records,
        )
        .await;
    }

    /// A Connect from a controlling mobile re-alerted for its waiting caller.
    /// Returns true when consumed.
    pub(super) async fn supplementary_realert_answered(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
    ) -> bool {
        let Some(party) = self.supplementary.parties.get_mut(&call_id) else {
            return false;
        };
        if !party.realerting {
            return false;
        }
        party.realerting = false;
        let Some(waiting) = party.waiting.take() else {
            return false;
        };
        party.selected = Some(waiting);
        party.deadline = None;
        party.cw_offered_at = None;
        party.state = FeatureState::TwoWay;
        if let Err(error) = self
            .controller
            .apply_from_bsc(call_id, &ProcedureMessage::Connect(ConnectMessage))
        {
            warn!(
                "MSC: re-alert Connect state error call_id={}: {error}",
                call_id.0
            );
        }
        info!(
            "MSC: re-alerted call_id={} answered the waiting caller",
            call_id.0
        );
        self.execute_actions(a1, call_id, vec![Action::Answer(waiting)])
            .await;
        self.reroute(call_id);
        self.dissolve_if_plain(call_id);
        true
    }

    /// A Connect from a recall call stops the hold treatment of its far end.
    pub(super) fn supplementary_recall_answered(&mut self, call_id: CallId) {
        let Some(recall) = self.supplementary.recalls.remove(&call_id) else {
            return;
        };
        info!(
            "MSC: recall call_id={} answered for {:?}",
            call_id.0, recall.far_end
        );
        match recall.far_end {
            FarEnd::Sip(handle) if recall.info.answered => {
                if let Some(gateway) = self.config.media_gateway.clone() {
                    tokio::spawn(async move {
                        if let Err(error) = gateway.set_hold(handle, false).await {
                            warn!("MSC: SIP resume for {handle:?} failed: {error}");
                        }
                    });
                }
            }
            FarEnd::Sip(_) => {}
            FarEnd::Mobile(peer) => {
                if let Some(circuit) = self.circuit_for_call(peer) {
                    self.supplementary.injections.remove(&circuit);
                }
            }
        }
    }

    /// Offers kept far ends to their subscriber once the old context is gone,
    /// and releases recalls nobody answered.
    async fn run_recalls(&mut self, a1: &dyn MscA1Endpoint, now: Instant) {
        for reoffer in std::mem::take(&mut self.supplementary.reoffers) {
            if !self.far_end_alive(reoffer.far_end) {
                continue;
            }
            if reoffer.deadline <= now {
                info!(
                    "MSC: recall for {:?} timed out before paging",
                    reoffer.far_end
                );
                self.release_kept_far_end(a1, reoffer.far_end, &reoffer.info)
                    .await;
                continue;
            }
            if self.controller.state(reoffer.owner).is_some()
                || self.media_gw.is_subscriber_busy(reoffer.subscriber_id)
            {
                self.supplementary.reoffers.push(reoffer);
                continue;
            }
            self.start_recall(a1, reoffer, now).await;
        }

        let due: Vec<CallId> = self
            .supplementary
            .recalls
            .iter()
            .filter(|(call_id, recall)| {
                recall.deadline <= now || self.controller.state(**call_id).is_none()
            })
            .map(|(call_id, _)| *call_id)
            .collect();
        for call_id in due {
            let Some(recall) = self.supplementary.recalls.remove(&call_id) else {
                continue;
            };
            if self.controller.state(call_id).is_some() {
                info!("MSC: recall call_id={} not answered", call_id.0);
                self.send_clear_command(a1, call_id).await;
                self.controller.remove_call(call_id);
                self.stop_media_for_call(call_id);
                a1.release_call(call_id);
            }
            if self.far_end_alive(recall.far_end) {
                self.release_kept_far_end(a1, recall.far_end, &recall.info)
                    .await;
            }
        }
    }

    fn far_end_alive(&self, far_end: FarEnd) -> bool {
        match far_end {
            FarEnd::Sip(handle) => {
                self.media_gw.media_gateway_calls.contains_key(&handle)
                    || self.supplementary.kept_handles.contains(&handle)
            }
            FarEnd::Mobile(call_id) => self.controller.state(call_id).is_some(),
        }
    }

    async fn release_kept_far_end(
        &mut self,
        a1: &dyn MscA1Endpoint,
        far_end: FarEnd,
        info: &FarEndInfo,
    ) {
        if let FarEnd::Sip(handle) = far_end {
            self.supplementary.kept_handles.remove(&handle);
        }
        if info.answered {
            self.release_far_end(a1, far_end).await;
        } else {
            self.reject_unanswered(a1, far_end, info).await;
        }
    }

    async fn start_recall(&mut self, a1: &dyn MscA1Endpoint, reoffer: Reoffer, now: Instant) {
        let resolved = match self
            .config
            .hlr_repo
            .get_subscriber_by_id(reoffer.subscriber_id)
            .await
        {
            Ok(Some(resolved)) => resolved,
            _ => {
                self.release_kept_far_end(a1, reoffer.far_end, &reoffer.info)
                    .await;
                return;
            }
        };
        let call_id = match self
            .start_mt_call(a1, resolved, Some(reoffer.info.caller()), None)
            .await
        {
            Ok(call_id) => call_id,
            Err(error) => {
                warn!(
                    "MSC: recall page for {:?} failed: {error:?}",
                    reoffer.far_end
                );
                self.release_kept_far_end(a1, reoffer.far_end, &reoffer.info)
                    .await;
                return;
            }
        };
        self.mt_call.recalls.insert(call_id);
        info!(
            "MSC: recalling subscriber {} on call_id={} for {:?}",
            reoffer.subscriber_id, call_id.0, reoffer.far_end
        );
        match reoffer.far_end {
            FarEnd::Sip(handle) => {
                self.supplementary.kept_handles.remove(&handle);
                self.media_gw.media_gateway_calls.insert(handle, call_id);
                if let Err(error) = self.controller.attach_media_gateway_handle(call_id, handle) {
                    warn!(
                        "MSC: recall handle attach failed call_id={}: {error}",
                        call_id.0
                    );
                }
                if let Some(sip) = &reoffer.info.inbound_sip {
                    self.media_gw.register_inbound_session(
                        sip.session_id.clone(),
                        call_id,
                        sip.codec.clone(),
                    );
                }
            }
            FarEnd::Mobile(peer) => {
                let call = M2mCall {
                    caller: peer,
                    callee: call_id,
                };
                self.circuits.m2m_calls.insert(peer, call);
                self.circuits.m2m_calls.insert(call_id, call);
            }
        }
        let recall_timeout = crate::supplementary::CALL_WAITING_RECALL_TIMEOUT;
        self.supplementary.recalls.insert(
            call_id,
            Recall {
                far_end: reoffer.far_end,
                info: reoffer.info,
                deadline: now + recall_timeout,
            },
        );
    }

    /// Runs before the existing release of a Clear Request or Clear Complete.
    pub(super) async fn supplementary_mobile_released(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
    ) {
        if let Some(owner) = self.supplementary.mobile_owner.get(&call_id).copied() {
            self.far_end_released(a1, owner, FarEnd::Mobile(call_id))
                .await;
            return;
        }
        self.supplementary.conferences.remove(&call_id);
        if let Some(recall) = self.supplementary.recalls.remove(&call_id) {
            info!(
                "MSC: recall call_id={} released before an answer",
                call_id.0
            );
            if self.far_end_alive(recall.far_end) {
                self.release_kept_far_end(a1, recall.far_end, &recall.info)
                    .await;
            }
        }
        let Some(party) = self.supplementary.parties.remove(&call_id) else {
            return;
        };
        let kept = recall_far_end(&party);
        let subscriber_id = self.media_gw.subscriber_for_call(call_id);
        info!(
            "MSC: controlling mobile released call_id={} state={:?}, keeping {:?} for recall",
            call_id.0, party.state, kept
        );
        let recall_timeout = crate::supplementary::CALL_WAITING_RECALL_TIMEOUT;
        for (far_end, info) in &party.far_ends {
            self.supplementary.clear_owner(*far_end);
            if Some(*far_end) == kept
                && let Some(subscriber_id) = subscriber_id
            {
                if let FarEnd::Sip(handle) = far_end {
                    self.media_gw.media_gateway_calls.remove(handle);
                    self.supplementary.kept_handles.insert(*handle);
                    if self
                        .controller
                        .snapshot(call_id)
                        .and_then(|snapshot| snapshot.media_gateway_handle)
                        == Some(*handle)
                    {
                        let _ = self.controller.set_media_gateway_handle(call_id, None);
                    }
                }
                self.supplementary.reoffers.push(Reoffer {
                    owner: call_id,
                    subscriber_id,
                    far_end: *far_end,
                    info: info.clone(),
                    deadline: Instant::now() + recall_timeout,
                });
                continue;
            }
            match far_end {
                FarEnd::Sip(_) if !info.answered => {
                    self.reject_unanswered(a1, *far_end, info).await
                }
                FarEnd::Sip(_) => {}
                FarEnd::Mobile(peer) => self.clear_mobile_far_end(a1, *peer).await,
            }
        }
    }

    pub(super) async fn tick_supplementary(&mut self, a1: &dyn MscA1Endpoint, now: Instant) {
        self.run_recalls(a1, now).await;
        for (owner, far_end) in std::mem::take(&mut self.supplementary.orphaned) {
            let FarEnd::Mobile(call_id) = far_end else {
                continue;
            };
            if self.supplementary.mobile_owner.get(&call_id) == Some(&owner) {
                info!(
                    "MSC: far end call_id={} of call_id={} ended without a release",
                    call_id.0, owner.0
                );
                self.far_end_released(a1, owner, far_end).await;
            }
        }
        let expired: Vec<u32> = self
            .supplementary
            .pending_acks
            .iter()
            .filter_map(|(tag, pending)| (pending.deadline <= now).then_some(*tag))
            .collect();
        for tag in expired {
            let Some(pending) = self.supplementary.pending_acks.remove(&tag) else {
                continue;
            };
            if pending.attempts >= crate::supplementary::FLASH_RESEND_LIMIT {
                warn!(
                    "MSC: Flash with Information tag={tag} on call_id={} not acknowledged, giving up",
                    pending.call_id.0
                );
                continue;
            }
            info!(
                "MSC: T62 expired for tag={tag} call_id={}, resending",
                pending.call_id.0
            );
            if let Some(resent) = self
                .send_flash_to_mobile(a1, pending.call_id, pending.records, true)
                .await
                && let Some(entry) = self.supplementary.pending_acks.get_mut(&resent)
            {
                entry.attempts = pending.attempts + 1;
            }
        }

        let due: Vec<(CallId, PartyTimer)> = self
            .supplementary
            .parties
            .iter()
            .filter_map(|(call_id, party)| {
                party
                    .deadline
                    .filter(|(deadline, _)| *deadline <= now)
                    .map(|(_, timer)| (*call_id, timer))
            })
            .collect();
        for (call_id, timer) in due {
            match timer {
                PartyTimer::CwRepeat => self.repeat_call_waiting(a1, call_id).await,
                PartyTimer::CwNoAnswer => self.call_waiting_no_answer(a1, call_id).await,
                PartyTimer::AddingOn => {
                    let Some(party) = self.supplementary.parties.get_mut(&call_id) else {
                        continue;
                    };
                    let actions = on_adding_on_timeout(party);
                    info!("MSC: adding-on timer expired call_id={}", call_id.0);
                    self.execute_actions(a1, call_id, actions).await;
                    self.reroute(call_id);
                    self.dissolve_if_plain(call_id);
                }
            }
        }
    }

    async fn repeat_call_waiting(&mut self, a1: &dyn MscA1Endpoint, call_id: CallId) {
        let no_answer =
            Duration::from_millis(self.config.supplementary.call_waiting.no_answer_timeout_ms);
        let Some(party) = self.supplementary.parties.get_mut(&call_id) else {
            return;
        };
        let offered = party.cw_offered_at.unwrap_or_else(Instant::now);
        party.deadline = Some((offered + no_answer, PartyTimer::CwNoAnswer));
        info!(
            "MSC: repeating call waiting notification call_id={}",
            call_id.0
        );
        self.send_call_waiting_notification(a1, call_id).await;
    }

    async fn call_waiting_no_answer(&mut self, a1: &dyn MscA1Endpoint, call_id: CallId) {
        let Some(party) = self.supplementary.parties.get_mut(&call_id) else {
            return;
        };
        if party.realerting {
            info!(
                "MSC: re-alert for the waiting caller not answered call_id={}",
                call_id.0
            );
            self.send_clear_command_for_leg(a1, call_id).await;
            return;
        }
        let info = party
            .waiting
            .and_then(|waiting| party.far_ends.get(&waiting).cloned());
        let Some(waiting) = on_cw_no_answer(party) else {
            return;
        };
        info!(
            "MSC: call waiting not answered call_id={} waiting={:?}",
            call_id.0, waiting
        );
        self.supplementary.clear_owner(waiting);
        if let Some(info) = &info
            && !self
                .forward_unanswered_waiting(a1, call_id, waiting, info)
                .await
        {
            self.reject_unanswered(a1, waiting, info).await;
        }
        self.execute_actions(a1, call_id, vec![Action::ClearCwIndicator])
            .await;
        self.emit_supplementary(
            call_id,
            events_proto::SupplementaryFeature::CallWaiting,
            events_proto::SupplementaryAction::NoAnswer,
            info.and_then(|info| info.number),
            None,
        );
        self.dissolve_if_plain(call_id);
    }

    pub(super) fn call_list_entries(&self) -> Vec<crate::management::CallListEntry> {
        self.controller
            .all_snapshots()
            .into_iter()
            .map(|snapshot| {
                let call_id = snapshot.id;
                let supplementary = self.supplementary.parties.get(&call_id).map(|party| {
                    let describe = |far_end: Option<FarEnd>| {
                        let far_end = far_end?;
                        Some(
                            party
                                .far_ends
                                .get(&far_end)
                                .and_then(|info| info.number.clone())
                                .unwrap_or_else(|| match far_end {
                                    FarEnd::Sip(handle) => format!("SIP leg {}", handle.0),
                                    FarEnd::Mobile(call) => format!("call {}", call.0),
                                }),
                        )
                    };
                    crate::management::SupplementaryView {
                        state: supplementary_call_state(party.state),
                        selected_party: describe(party.selected),
                        held_party: describe(party.held),
                        waiting_party: describe(party.waiting),
                    }
                });
                crate::management::CallListEntry {
                    subscriber_id: self.media_gw.subscriber_for_call(call_id),
                    snapshot,
                    supplementary,
                }
            })
            .collect()
    }

    fn emit_supplementary(
        &self,
        call_id: CallId,
        feature: events_proto::SupplementaryFeature,
        action: events_proto::SupplementaryAction,
        other_party_number: Option<String>,
        dialed_digits: Option<String>,
    ) {
        let state = self
            .supplementary
            .parties
            .get(&call_id)
            .map_or(FeatureState::TwoWay, |party| party.state);
        let event = events_proto::SupplementaryServiceEvent {
            at: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
            call_id: call_id.0,
            subscriber_id: self
                .media_gw
                .subscriber_for_call(call_id)
                .map(|id| id.to_string()),
            feature: feature as i32,
            action: action as i32,
            state: supplementary_call_state(state) as i32,
            other_party_number,
            dialed_digits,
            forward_to: None,
            message_count: None,
        };
        let _ = self.otasp_event_tx.send(events_proto::MscNetworkEvent {
            event: Some(events_proto::msc_network_event::Event::SupplementaryService(event)),
        });
    }

    /// Publishes a subscriber feature change or use that is not a flash.
    pub(super) fn emit_subscriber_feature(
        &self,
        subscriber_id: uuid::Uuid,
        call_id: Option<CallId>,
        feature: events_proto::SupplementaryFeature,
        action: events_proto::SupplementaryAction,
        detail: SubscriberFeatureDetail,
    ) {
        let event = events_proto::SupplementaryServiceEvent {
            at: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
            call_id: call_id.map_or(0, |call_id| call_id.0),
            subscriber_id: Some(subscriber_id.to_string()),
            feature: feature as i32,
            action: action as i32,
            state: events_proto::SupplementaryCallState::Unspecified as i32,
            other_party_number: detail.other_party_number,
            dialed_digits: None,
            forward_to: detail.forward_to,
            message_count: detail.message_count,
        };
        let _ = self.otasp_event_tx.send(events_proto::MscNetworkEvent {
            event: Some(events_proto::msc_network_event::Event::SupplementaryService(event)),
        });
    }
}

pub(crate) fn supplementary_call_state(
    state: FeatureState,
) -> events_proto::SupplementaryCallState {
    match state {
        FeatureState::TwoWay => events_proto::SupplementaryCallState::TwoWay,
        FeatureState::CwNotification => events_proto::SupplementaryCallState::CwNotification,
        FeatureState::CwHeld => events_proto::SupplementaryCallState::CwHeld,
        FeatureState::AddingOn => events_proto::SupplementaryCallState::AddingOn,
        FeatureState::HoldingTwoWay => events_proto::SupplementaryCallState::HoldingTwoWay,
        FeatureState::ThreeWay => events_proto::SupplementaryCallState::ThreeWay,
    }
}
