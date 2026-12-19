//! Feature code originations, call forwarding and voicemail routing.

use std::time::{Duration, Instant};

use log::{debug, info, warn};

use super::supplementary::SubscriberFeatureDetail;
use super::{MscA1Endpoint, MscRuntime};
use crate::call_control::CallId;
use crate::caller_identity::{CallerIdentity, Presentation};
use crate::feature_codes::{FeatureRequest, ForwardTarget};
use crate::forwarding::{
    CallerTreatment, ForwardDecision, ForwardReason, Hairpin, InboundLeg, decide_forward,
    no_answer_seconds,
};
use crate::grpc::events_proto::v1 as events_proto;
use crate::media_gateway::{CreateCallRequest, Diversion, MediaGatewayEvent, ReleaseCause};
use crate::supplementary::{ToneSignal, ping_ring_record, single_record, tone_record};
use cdma_hlr::model::{ForwardingCondition, OriginationRestriction};

/// Time a busy caller hears the busy tone before the network clears the call.
const BUSY_TREATMENT_MS: u64 = 10_000;
/// Time the confirmation or denial tone plays before a feature code call is
/// cleared.
const FEATURE_CODE_TREATMENT_MS: u64 = 2_000;

fn forwarding_feature(condition: ForwardingCondition) -> events_proto::SupplementaryFeature {
    match condition {
        ForwardingCondition::Unconditional => {
            events_proto::SupplementaryFeature::CallForwardingUnconditional
        }
        ForwardingCondition::Busy => events_proto::SupplementaryFeature::CallForwardingBusy,
        ForwardingCondition::NoAnswer => events_proto::SupplementaryFeature::CallForwardingNoAnswer,
    }
}

/// SIP status for a forward that could not be routed (RFC 3261 21.4.18).
const SIP_STATUS_TEMPORARILY_UNAVAILABLE: u16 = 480;

/// Where a forwarded call goes.
#[derive(Debug, Clone)]
pub(crate) enum ForwardRoute {
    Local {
        destination: Box<cdma_hlr::model::ResolvedSubscriber>,
        identity: CallerIdentity,
    },
    External {
        number: String,
        diversion: Diversion,
        identity: CallerIdentity,
    },
}

/// How a subscriber's restrictions treat an incoming call (X.S0004-550
/// TerminationRestrictionCode, S.R0006-507 1.4 for do not disturb).
enum TerminationScreen {
    Offer,
    Denied,
    DoNotDisturb,
}

/// SIP status for a call to a subscriber with termination denied.
const SIP_STATUS_FORBIDDEN: u16 = 403;

/// The caller of a terminating call that may be forwarded after paging.
enum UnansweredCaller {
    Mobile(CallId),
    Sip,
}

impl MscRuntime {
    async fn termination_screen(&self, subscriber_id: uuid::Uuid) -> TerminationScreen {
        let screen = self.lookup_termination_screen(subscriber_id).await;
        let feature = match screen {
            TerminationScreen::Offer => return screen,
            TerminationScreen::Denied => events_proto::SupplementaryFeature::CallRestriction,
            TerminationScreen::DoNotDisturb => events_proto::SupplementaryFeature::DoNotDisturb,
        };
        self.emit_subscriber_feature(
            subscriber_id,
            None,
            feature,
            events_proto::SupplementaryAction::Restricted,
            SubscriberFeatureDetail::default(),
        );
        screen
    }

    async fn lookup_termination_screen(&self, subscriber_id: uuid::Uuid) -> TerminationScreen {
        match self
            .config
            .hlr_repo
            .get_service_profile(subscriber_id)
            .await
        {
            Ok(profile) if profile.termination_denied => TerminationScreen::Denied,
            Ok(profile) if profile.do_not_disturb => TerminationScreen::DoNotDisturb,
            Ok(_) => TerminationScreen::Offer,
            Err(error) => {
                warn!("MSC: restriction lookup failed for {subscriber_id}: {error}");
                TerminationScreen::Offer
            }
        }
    }

    /// Whether calls are offered to the subscriber at all.
    pub(super) async fn terminations_offered(&self, subscriber_id: uuid::Uuid) -> bool {
        matches!(
            self.termination_screen(subscriber_id).await,
            TerminationScreen::Offer
        )
    }

    /// The origination restriction of the calling subscriber.
    pub(super) async fn origination_restriction(
        &self,
        subscriber_id: uuid::Uuid,
    ) -> OriginationRestriction {
        match self
            .config
            .hlr_repo
            .get_service_profile(subscriber_id)
            .await
        {
            Ok(profile) => profile.origination_restriction,
            Err(error) => {
                warn!("MSC: restriction lookup failed for {subscriber_id}: {error}");
                OriginationRestriction::Unrestricted
            }
        }
    }

    /// Applies termination denied and do not disturb to a call from a mobile.
    /// Returns true when the call was handled here.
    pub(super) async fn screen_mobile_termination(
        &mut self,
        a1: &dyn MscA1Endpoint,
        caller: CallId,
        destination: &cdma_hlr::model::ResolvedSubscriber,
    ) -> bool {
        match self
            .termination_screen(destination.subscriber.subscriber_id)
            .await
        {
            TerminationScreen::Offer => false,
            TerminationScreen::Denied => {
                info!(
                    "MSC: termination denied for {}, call_id={} gets reorder",
                    destination.subscriber.phone_number, caller.0
                );
                self.treat_mobile_caller(a1, caller, CallerTreatment::Reorder)
                    .await;
                true
            }
            TerminationScreen::DoNotDisturb => {
                if let Some(route) = self
                    .forward_route(
                        destination,
                        ForwardReason::NoAnswer,
                        self.mo_call.caller_identity(caller),
                    )
                    .await
                {
                    self.forward_mobile_caller(a1, caller, route).await;
                } else {
                    info!(
                        "MSC: {} has do not disturb set, call_id={} gets reorder",
                        destination.subscriber.phone_number, caller.0
                    );
                    self.treat_mobile_caller(a1, caller, CallerTreatment::Reorder)
                        .await;
                }
                true
            }
        }
    }

    /// Plays `treatment` to a mobile caller and clears it, now or once its
    /// traffic channel is assigned. A Clear Command sent before the mobile
    /// reaches its traffic channel leaves it without a Release Order.
    pub(super) async fn treat_mobile_caller(
        &mut self,
        a1: &dyn MscA1Endpoint,
        caller: CallId,
        treatment: CallerTreatment,
    ) {
        if self.m2m_leg_ready(caller) {
            self.play_caller_treatment(a1, caller, treatment).await;
        } else {
            self.forwarding.feature_treatments.insert(caller, treatment);
        }
    }

    /// Pings an idle handset whose call was diverted by unconditional
    /// forwarding (C.S0005-E Table 3.7.5.5-4, sent without a Tag).
    pub(super) async fn reminder_ring(
        &mut self,
        a1: &dyn MscA1Endpoint,
        destination: &cdma_hlr::model::ResolvedSubscriber,
    ) {
        let subscriber_id = destination.subscriber.subscriber_id;
        if !self.config.supplementary.forwarding.reminder_ring
            || self.media_gw.is_subscriber_busy(subscriber_id)
        {
            return;
        }
        let records = single_record(ping_ring_record());
        if self
            .send_feature_notification(a1, subscriber_id, records, None)
            .await
        {
            debug!("MSC: reminder ring sent to {subscriber_id}");
        }
    }

    /// The route for a call to `destination` forwarded for `reason`, or `None`
    /// when the call is not forwarded.
    pub(super) async fn forward_route(
        &self,
        destination: &cdma_hlr::model::ResolvedSubscriber,
        reason: ForwardReason,
        identity: Option<CallerIdentity>,
    ) -> Option<ForwardRoute> {
        let subscriber_id = destination.subscriber.subscriber_id;
        let profile = match self
            .config
            .hlr_repo
            .get_service_profile(subscriber_id)
            .await
        {
            Ok(profile) => profile,
            Err(error) => {
                warn!("MSC: forwarding profile lookup failed for {subscriber_id}: {error}");
                return None;
            }
        };
        let identity = identity.unwrap_or_default();
        let prior_hops = identity.redirecting.as_ref().map_or(0, |r| r.hops);
        let supplementary = &self.config.supplementary;
        let decision = decide_forward(
            &supplementary.forwarding,
            &supplementary.voicemail,
            &destination.subscriber.phone_number,
            &profile,
            reason,
            prior_hops,
        )?;
        info!(
            "MSC: forwarding call for {} to {} ({:?})",
            destination.subscriber.phone_number, decision.target, reason
        );
        self.emit_subscriber_feature(
            subscriber_id,
            None,
            if decision.to_voicemail {
                events_proto::SupplementaryFeature::Voicemail
            } else {
                forwarding_feature(reason.condition())
            },
            events_proto::SupplementaryAction::Forwarded,
            SubscriberFeatureDetail {
                other_party_number: identity.number.clone(),
                forward_to: Some(decision.target.clone()),
                ..Default::default()
            },
        );
        self.route_for_decision(decision, identity).await
    }

    async fn route_for_decision(
        &self,
        decision: ForwardDecision,
        identity: CallerIdentity,
    ) -> Option<ForwardRoute> {
        let identity = CallerIdentity {
            redirecting: Some(decision.redirecting.clone()),
            ..identity
        };
        if !decision.to_voicemail
            && let Some(local) = self
                .mo_call
                .resolve_mo_destination(&decision.target, self.config.hlr_repo.as_ref())
                .await
        {
            return Some(ForwardRoute::Local {
                destination: Box::new(local),
                identity,
            });
        }
        if self.config.media_gateway.is_none() {
            warn!(
                "MSC: forward to {} not taken, no media gateway is configured",
                decision.target
            );
            return None;
        }
        Some(ForwardRoute::External {
            diversion: decision.diversion(),
            number: decision.target,
            identity,
        })
    }

    /// Sends a mobile caller to its forward-to target.
    pub(super) async fn forward_mobile_caller(
        &mut self,
        a1: &dyn MscA1Endpoint,
        caller: CallId,
        route: ForwardRoute,
    ) {
        match route {
            ForwardRoute::Local {
                destination,
                identity,
            } => {
                if let Some(redirecting) = identity.redirecting {
                    self.mo_call.mo_redirecting.insert(caller, redirecting);
                }
                let calling_number = self.mo_call.mo_calling_numbers.get(&caller).cloned();
                Box::pin(self.start_m2m_callee(a1, caller, *destination, calling_number)).await;
            }
            ForwardRoute::External {
                number,
                diversion,
                identity,
            } => {
                if let Some(redirecting) = identity.redirecting {
                    self.mo_call.mo_redirecting.insert(caller, redirecting);
                }
                let service_option = self
                    .circuit_service_option(caller)
                    .unwrap_or(self.config.default_voice_service_option);
                self.mo_call.pending_sip_routes.insert(
                    caller,
                    crate::mo_call::PendingSipRoute {
                        called_number: number,
                        calling_number: self.mo_call.mo_calling_numbers.get(&caller).cloned(),
                        service_option,
                        diversion: Some(diversion),
                    },
                );
                if self.m2m_leg_ready(caller) {
                    self.fire_deferred_sip_invite(a1, caller).await;
                }
            }
        }
    }

    fn circuit_service_option(&self, call_id: CallId) -> Option<u16> {
        self.circuits
            .circuits
            .values()
            .find(|session| session.call_id == call_id)
            .map(|session| session.service_option)
    }

    /// Routes an inbound SIP call to a subscriber, applying unconditional,
    /// busy and not-reachable forwarding.
    pub(super) async fn terminate_inbound_sip(
        &mut self,
        a1: &dyn MscA1Endpoint,
        leg: InboundLeg,
        resolved: cdma_hlr::model::ResolvedSubscriber,
        caller: CallerIdentity,
    ) {
        let Some(gateway) = self.config.media_gateway.clone() else {
            return;
        };
        match self
            .termination_screen(resolved.subscriber.subscriber_id)
            .await
        {
            TerminationScreen::Offer => {}
            TerminationScreen::Denied => {
                info!(
                    "MSC: termination denied for {}, rejecting session={} {SIP_STATUS_FORBIDDEN}",
                    resolved.subscriber.phone_number, leg.session_id
                );
                self.reject_inbound_leg(&leg, SIP_STATUS_FORBIDDEN).await;
                return;
            }
            TerminationScreen::DoNotDisturb => {
                if let Some(route) = self
                    .forward_route(&resolved, ForwardReason::NoAnswer, Some(caller))
                    .await
                {
                    self.forward_inbound_sip(a1, leg, route).await;
                } else {
                    info!(
                        "MSC: {} has do not disturb set, rejecting session={} {SIP_STATUS_TEMPORARILY_UNAVAILABLE}",
                        resolved.subscriber.phone_number, leg.session_id
                    );
                    self.reject_inbound_leg(&leg, SIP_STATUS_TEMPORARILY_UNAVAILABLE)
                        .await;
                }
                return;
            }
        }
        if let Some(route) = self
            .forward_route(
                &resolved,
                ForwardReason::Unconditional,
                Some(caller.clone()),
            )
            .await
        {
            self.reminder_ring(a1, &resolved).await;
            self.forward_inbound_sip(a1, leg, route).await;
            return;
        }
        let subscriber_id = resolved.subscriber.subscriber_id;
        if self.media_gw.is_subscriber_busy(subscriber_id) {
            if leg.handle.is_none()
                && self
                    .offer_inbound_sip_call_waiting(
                        a1,
                        subscriber_id,
                        &leg.session_id,
                        &caller,
                        &leg.codec,
                    )
                    .await
            {
                return;
            }
            if let Some(route) = self
                .forward_route(&resolved, ForwardReason::Busy, Some(caller.clone()))
                .await
            {
                self.forward_inbound_sip(a1, leg, route).await;
                return;
            }
            info!(
                "MSC: inbound SIP call session={} subscriber {subscriber_id} busy, rejecting 486",
                leg.session_id
            );
            self.reject_inbound_leg(&leg, 486).await;
            return;
        }
        let call_id = match self
            .start_mt_call(a1, resolved.clone(), Some(caller.clone()), None)
            .await
        {
            Ok(call_id) => call_id,
            Err(error) => {
                if matches!(
                    error,
                    super::MtSetupError::NotRegistered(_)
                        | super::MtSetupError::Inactive(..)
                        | super::MtSetupError::NotPageable(..)
                        | super::MtSetupError::ServingNodeUnavailable(..)
                ) && let Some(route) = self
                    .forward_route(&resolved, ForwardReason::NotReachable, Some(caller))
                    .await
                {
                    self.forward_inbound_sip(a1, leg, route).await;
                    return;
                }
                let sip_status = error.to_sip_status();
                warn!(
                    "MSC: inbound SIP call session={} setup failed: {error:?}, rejecting {sip_status}",
                    leg.session_id
                );
                self.reject_inbound_leg(&leg, sip_status).await;
                return;
            }
        };
        info!(
            "MSC: inbound SIP call session={} routed to MT call_id={} subscriber={subscriber_id}",
            leg.session_id, call_id.0
        );
        let service_option = self.config.default_voice_service_option;
        let handle = match leg.handle {
            Some(handle) => Ok(handle),
            None => {
                gateway
                    .register_inbound_session(leg.session_id.clone(), service_option)
                    .await
            }
        };
        match handle {
            Ok(handle) => {
                self.media_gw.media_gateway_calls.insert(handle, call_id);
                if let Err(error) = self.controller.attach_media_gateway_handle(call_id, handle) {
                    warn!(
                        "MSC: failed to attach gateway handle to inbound call_id={}: {}",
                        call_id.0, error
                    );
                }
                if self.config.inbound_sip_msc_ringback {
                    self.media.start_inbound_ringback(
                        call_id,
                        handle,
                        gateway.clone(),
                        service_option,
                        Some(self.config.hlr_repo.clone()),
                        Some(resolved.subscriber.phone_number.clone()),
                    );
                }
            }
            Err(error) => {
                warn!(
                    "MSC: failed to register inbound gateway handle for call_id={}: {}",
                    call_id.0, error
                );
            }
        }
        self.media_gw
            .register_inbound_session(leg.session_id, call_id, leg.codec);
        self.arm_no_answer(call_id).await;
    }

    pub(super) async fn forward_inbound_sip(
        &mut self,
        a1: &dyn MscA1Endpoint,
        leg: InboundLeg,
        route: ForwardRoute,
    ) {
        match route {
            ForwardRoute::Local {
                destination,
                identity,
            } => Box::pin(self.terminate_inbound_sip(a1, leg, *destination, identity)).await,
            ForwardRoute::External {
                number,
                diversion,
                identity,
            } => self.start_hairpin(leg, number, diversion, identity).await,
        }
    }

    async fn reject_inbound_leg(&self, leg: &InboundLeg, sip_status: u16) {
        if let Some(gateway) = self.config.media_gateway.clone()
            && let Err(error) = gateway.inbound_reject(&leg.session_id, sip_status).await
        {
            warn!(
                "MSC: inbound_reject failed for session={}: {error}",
                leg.session_id
            );
        }
    }

    /// Places the external leg of a forwarded inbound SIP call.
    async fn start_hairpin(
        &mut self,
        leg: InboundLeg,
        number: String,
        diversion: Diversion,
        identity: CallerIdentity,
    ) {
        let Some(gateway) = self.config.media_gateway.clone() else {
            return;
        };
        let service_option = self.config.default_voice_service_option;
        let inbound = match leg.handle {
            Some(handle) => handle,
            None => match gateway
                .register_inbound_session(leg.session_id.clone(), service_option)
                .await
            {
                Ok(handle) => handle,
                Err(error) => {
                    warn!(
                        "MSC: forwarded session={} not registered: {error}",
                        leg.session_id
                    );
                    self.reject_inbound_leg(&leg, SIP_STATUS_TEMPORARILY_UNAVAILABLE)
                        .await;
                    return;
                }
            },
        };
        let outbound = match gateway
            .create_call(CreateCallRequest {
                call_id: 0,
                calling_party: identity.number.clone(),
                calling_name: identity.name.clone(),
                called_party: Some(number.clone()),
                service_option,
                caller_privacy: identity.presentation == Some(Presentation::Restricted),
                diversion: Some(diversion),
            })
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                warn!(
                    "MSC: forwarded leg to {number} for session={} failed: {error}",
                    leg.session_id
                );
                self.reject_inbound_leg(&leg, SIP_STATUS_TEMPORARILY_UNAVAILABLE)
                    .await;
                return;
            }
        };
        info!(
            "MSC: inbound session={} forwarded to {number} (inbound handle={} outbound handle={})",
            leg.session_id, inbound.0, outbound.0
        );
        self.forwarding.hairpins.push(Hairpin {
            session_id: leg.session_id,
            codec: leg.codec,
            inbound,
            outbound,
            progress_sent: false,
            answered: false,
        });
    }

    /// Gateway events of a forwarded SIP call. Returns true when consumed.
    pub(super) async fn hairpin_gateway_event(&mut self, event: &MediaGatewayEvent) -> bool {
        let handle = match event {
            MediaGatewayEvent::MediaFrame { handle, .. }
            | MediaGatewayEvent::Ringing { handle, .. }
            | MediaGatewayEvent::Answered { handle, .. }
            | MediaGatewayEvent::Failed { handle, .. }
            | MediaGatewayEvent::Released { handle, .. }
            | MediaGatewayEvent::RemoteHold { handle, .. } => *handle,
            _ => return false,
        };
        let Some(index) = self.forwarding.hairpin_index(handle) else {
            return false;
        };
        let Some(gateway) = self.config.media_gateway.clone() else {
            return true;
        };
        let hairpin = self.forwarding.hairpins[index].clone();
        let from_outbound = handle == hairpin.outbound;
        match event {
            MediaGatewayEvent::MediaFrame { payload, .. } => {
                let peer = if from_outbound {
                    hairpin.inbound
                } else {
                    hairpin.outbound
                };
                if hairpin.answered
                    && let Err(error) = gateway.forward_payload(peer, payload.clone()).await
                {
                    debug!(
                        "MSC: forwarded call frame to handle={} dropped: {error}",
                        peer.0
                    );
                }
            }
            MediaGatewayEvent::Ringing { .. } if from_outbound && !hairpin.progress_sent => {
                self.forwarding.hairpins[index].progress_sent = true;
                if let Err(error) = gateway.inbound_progress(&hairpin.session_id).await {
                    warn!(
                        "MSC: inbound_progress failed for forwarded session={}: {error}",
                        hairpin.session_id
                    );
                }
            }
            MediaGatewayEvent::Answered { .. } if from_outbound => {
                self.forwarding.hairpins[index].answered = true;
                if let Err(error) = gateway
                    .inbound_answer(&hairpin.session_id, &hairpin.codec)
                    .await
                {
                    warn!(
                        "MSC: inbound_answer failed for forwarded session={}: {error}",
                        hairpin.session_id
                    );
                }
                info!("MSC: forwarded session={} answered", hairpin.session_id);
            }
            MediaGatewayEvent::Failed { sip_status, .. } if from_outbound => {
                self.forwarding.hairpins.remove(index);
                if hairpin.answered {
                    let _ = gateway
                        .release_call(hairpin.inbound, ReleaseCause::RemoteReleased)
                        .await;
                } else {
                    let status = sip_status
                        .and_then(|status| u16::try_from(status).ok())
                        .unwrap_or(SIP_STATUS_TEMPORARILY_UNAVAILABLE);
                    let _ = gateway.inbound_reject(&hairpin.session_id, status).await;
                }
            }
            MediaGatewayEvent::Released { .. } | MediaGatewayEvent::Failed { .. } => {
                self.forwarding.hairpins.remove(index);
                info!(
                    "MSC: forwarded session={} released by the {} leg",
                    hairpin.session_id,
                    if from_outbound {
                        "forward-to"
                    } else {
                        "calling"
                    }
                );
                if from_outbound {
                    if hairpin.answered {
                        let _ = gateway
                            .release_call(hairpin.inbound, ReleaseCause::RemoteReleased)
                            .await;
                    } else {
                        let _ = gateway
                            .inbound_reject(&hairpin.session_id, SIP_STATUS_TEMPORARILY_UNAVAILABLE)
                            .await;
                    }
                } else {
                    let _ = gateway
                        .release_call(hairpin.outbound, ReleaseCause::RemoteReleased)
                        .await;
                }
            }
            _ => {}
        }
        true
    }

    /// A CANCEL for a forwarded SIP call. Returns true when consumed.
    pub(super) async fn hairpin_inbound_cancel(&mut self, session_id: &str) -> bool {
        let Some(index) = self
            .forwarding
            .hairpins
            .iter()
            .position(|hairpin| hairpin.session_id == session_id)
        else {
            return false;
        };
        let hairpin = self.forwarding.hairpins.remove(index);
        info!("MSC: forwarded session={session_id} cancelled by the caller");
        if let Some(gateway) = self.config.media_gateway.clone() {
            let _ = gateway
                .release_call(hairpin.outbound, ReleaseCause::RemoteReleased)
                .await;
        }
        true
    }

    /// The timer runs from the page. Arming an armed call keeps its deadline.
    pub(super) async fn arm_no_answer(&mut self, callee: CallId) {
        if self.forwarding.no_answer.contains_key(&callee)
            || self.unanswered_caller(callee).is_none()
        {
            return;
        }
        let Some(subscriber_id) = self.media_gw.subscriber_for_call(callee) else {
            return;
        };
        let Ok(profile) = self
            .config
            .hlr_repo
            .get_service_profile(subscriber_id)
            .await
        else {
            return;
        };
        let supplementary = &self.config.supplementary;
        if let Some(seconds) = no_answer_seconds(
            &supplementary.forwarding,
            &supplementary.voicemail,
            &profile,
        ) {
            debug!(
                "MSC: no-answer forwarding armed for call_id={} after {seconds} s",
                callee.0
            );
            self.forwarding.no_answer.insert(
                callee,
                Instant::now() + Duration::from_secs(u64::from(seconds)),
            );
        }
    }

    fn unanswered_caller(&self, callee: CallId) -> Option<UnansweredCaller> {
        if let Some(call) = self.circuits.m2m_calls.get(&callee)
            && call.callee == callee
        {
            return Some(UnansweredCaller::Mobile(call.caller));
        }
        self.media_gw
            .inbound_by_call
            .contains_key(&callee)
            .then_some(UnansweredCaller::Sip)
    }

    /// Clears an unanswered or unreachable callee and forwards its caller.
    /// Returns false when the call is not forwarded.
    pub(super) async fn forward_unanswered(
        &mut self,
        a1: &dyn MscA1Endpoint,
        callee: CallId,
        reason: ForwardReason,
    ) -> bool {
        let Some(caller) = self.unanswered_caller(callee) else {
            return false;
        };
        let Some(subscriber_id) = self.media_gw.subscriber_for_call(callee) else {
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
        let identity = match caller {
            UnansweredCaller::Mobile(caller) => self.mo_call.caller_identity(caller),
            UnansweredCaller::Sip => self.mt_call.callers.get(&callee).cloned(),
        };
        let Some(route) = self.forward_route(&resolved, reason, identity).await else {
            return false;
        };
        self.forwarding.no_answer.remove(&callee);
        match caller {
            UnansweredCaller::Mobile(caller) => {
                self.circuits.m2m_calls.remove(&caller);
                self.circuits.m2m_calls.remove(&callee);
                self.clear_mobile_far_end(a1, callee).await;
                self.forward_mobile_caller(a1, caller, route).await;
            }
            UnansweredCaller::Sip => {
                let Some(meta) = self.media_gw.take_inbound_session(callee) else {
                    return false;
                };
                let handle = self
                    .media_gw
                    .media_gateway_calls
                    .iter()
                    .find_map(|(handle, call_id)| (*call_id == callee).then_some(*handle));
                if let Some(handle) = handle {
                    self.media_gw.media_gateway_calls.remove(&handle);
                }
                self.clear_mobile_far_end(a1, callee).await;
                let leg = InboundLeg {
                    session_id: meta.session_id,
                    codec: meta.codec,
                    handle,
                };
                self.forward_inbound_sip(a1, leg, route).await;
            }
        }
        true
    }

    pub(super) async fn tick_forwarding(&mut self, a1: &dyn MscA1Endpoint, now: Instant) {
        let due: Vec<CallId> = self
            .forwarding
            .no_answer
            .iter()
            .filter_map(|(call_id, deadline)| (*deadline <= now).then_some(*call_id))
            .collect();
        for callee in due {
            self.forwarding.no_answer.remove(&callee);
            let reason = match self.controller.state(callee) {
                Some(
                    cdma_ios::CallControlState::Assigned | cdma_ios::CallControlState::Alerting,
                ) => ForwardReason::NoAnswer,
                _ => ForwardReason::NotReachable,
            };
            info!(
                "MSC: call_id={} not answered, forwarding ({reason:?})",
                callee.0
            );
            self.forward_unanswered(a1, callee, reason).await;
        }
    }

    /// Applies a forwarding change dialed as a feature code. Returns whether
    /// the request was accepted.
    pub(super) async fn execute_feature_request(
        &mut self,
        subscriber_id: uuid::Uuid,
        own_number: Option<&str>,
        request: &FeatureRequest,
    ) -> bool {
        let supplementary = &self.config.supplementary;
        if !supplementary.forwarding.enabled {
            return false;
        }
        let deposit = supplementary.voicemail.deposit_number().is_some();
        let hlr = self.config.hlr_repo.clone();
        let mut profile = match hlr.get_service_profile(subscriber_id).await {
            Ok(profile) => profile,
            Err(error) => {
                warn!("MSC: feature request profile lookup failed for {subscriber_id}: {error}");
                return false;
            }
        };
        let condition = match request {
            FeatureRequest::Register { condition, .. }
            | FeatureRequest::Activate { condition }
            | FeatureRequest::Deactivate { condition } => *condition,
        };
        let mut row = profile.forwarding_for(condition);
        if !row.authorized {
            return false;
        }
        match request {
            FeatureRequest::Register { target, .. } => match target {
                ForwardTarget::Number(number) if Some(number.as_str()) != own_number => {
                    row.forward_to = Some(number.clone());
                    row.to_voicemail = false;
                    row.active = true;
                }
                ForwardTarget::Voicemail if deposit => {
                    row.to_voicemail = true;
                    row.active = true;
                }
                _ => return false,
            },
            FeatureRequest::Activate { .. } => {
                let routable = if row.to_voicemail {
                    deposit
                } else {
                    row.forward_to.as_deref().is_some_and(|n| !n.is_empty())
                };
                if !routable {
                    return false;
                }
                row.active = true;
            }
            FeatureRequest::Deactivate { .. } => row.active = false,
        }
        profile
            .forwarding
            .retain(|entry| entry.condition != condition);
        profile.forwarding.push(row);
        match hlr.set_service_profile(subscriber_id, &profile).await {
            Ok(()) => {
                info!("MSC: {subscriber_id} applied {request:?}");
                let action = match request {
                    FeatureRequest::Register { .. } => {
                        events_proto::SupplementaryAction::Registered
                    }
                    FeatureRequest::Activate { .. } => events_proto::SupplementaryAction::Activated,
                    FeatureRequest::Deactivate { .. } => {
                        events_proto::SupplementaryAction::Deactivated
                    }
                };
                let forward_to = profile
                    .forwarding_for(condition)
                    .forward_to
                    .filter(|_| !matches!(request, FeatureRequest::Deactivate { .. }));
                self.emit_subscriber_feature(
                    subscriber_id,
                    None,
                    forwarding_feature(condition),
                    action,
                    SubscriberFeatureDetail {
                        forward_to,
                        ..Default::default()
                    },
                );
                true
            }
            Err(error) => {
                warn!("MSC: failed to store {request:?} for {subscriber_id}: {error}");
                false
            }
        }
    }

    /// Plays the confirmation or denial tone of a feature code origination
    /// and clears it (A.S0013-D 2.6.1). The tone is a Signal record in
    /// Progress (A.S0014-D 3.1.6).
    pub(super) async fn play_caller_treatment(
        &mut self,
        a1: &dyn MscA1Endpoint,
        call_id: CallId,
        treatment: CallerTreatment,
    ) {
        let (signal, duration) = match treatment {
            CallerTreatment::Confirm => (ToneSignal::Confirm, FEATURE_CODE_TREATMENT_MS),
            CallerTreatment::Reorder => (ToneSignal::AbbreviatedReorder, FEATURE_CODE_TREATMENT_MS),
            CallerTreatment::Busy => (ToneSignal::Busy, BUSY_TREATMENT_MS),
        };
        let progress = cdma_ios::ProgressMessage {
            signal: None,
            ms_information_records: Some(single_record(tone_record(signal))),
        };
        if let Err(error) = self.controller.apply_from_msc(
            call_id,
            &cdma_ios::ProcedureMessage::Progress(progress.clone()),
        ) {
            debug!(
                "MSC: feature treatment Progress state skipped call_id={}: {error}",
                call_id.0
            );
        }
        match progress.encode() {
            Ok(payload) => {
                if let Err(error) = a1
                    .send(cdma_ios::EncodedA1Message::from_message_for_call(
                        &cdma_ios::Message::new(cdma_ios::MessageType::Progress, payload),
                        Some(call_id.0),
                    ))
                    .await
                {
                    warn!(
                        "MSC: failed to send feature treatment call_id={}: {error}",
                        call_id.0
                    );
                }
            }
            Err(error) => warn!("MSC: failed to encode feature treatment Progress: {error}"),
        }
        info!("MSC: call_id={} gets {treatment:?} treatment", call_id.0);
        self.media_gw.schedule_clear(
            call_id,
            tokio::time::Instant::now() + Duration::from_millis(duration),
            crate::media_gateway_service::gateway_clear_cause(ReleaseCause::Administrative, None),
        );
    }

    pub(super) fn forget_forwarding(&mut self, call_id: CallId) {
        self.forwarding.no_answer.remove(&call_id);
        self.forwarding.feature_treatments.remove(&call_id);
    }
}
