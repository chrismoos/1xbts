use super::*;
use crate::feature_codes::{FeatureRequest, ForwardTarget};
use crate::media_gateway::{Diversion, DiversionReason, ReleaseCause};
use cdma_hlr::model::{CallForwarding, ForwardingCondition};
use cdma_hlr::repository::HlrRepository;
use std::time::Instant;

const INBOUND_HANDLE: CallHandle = CallHandle(100);
const OUTBOUND_HANDLE: CallHandle = CallHandle(200);
const FORWARD_TO: &str = "5550100";
const SUBSCRIBER_NUMBER: &str = "5559876543";

#[derive(Default)]
struct ForwardingGateway {
    created: std::sync::Mutex<Vec<CreateCallRequest>>,
    answered: std::sync::Mutex<Vec<(String, String)>>,
    rejected: std::sync::Mutex<Vec<(String, u16)>>,
    released: std::sync::Mutex<Vec<CallHandle>>,
    forwarded: std::sync::Mutex<Vec<CallHandle>>,
}

#[async_trait::async_trait]
impl MediaGatewayClient for ForwardingGateway {
    async fn create_call(
        &self,
        request: CreateCallRequest,
    ) -> Result<CallHandle, crate::media_gateway::MgwError> {
        self.created.lock().unwrap().push(request);
        Ok(OUTBOUND_HANDLE)
    }
    async fn answer_call(&self, _: CallHandle) -> Result<(), crate::media_gateway::MgwError> {
        Ok(())
    }
    async fn release_call(
        &self,
        handle: CallHandle,
        _: ReleaseCause,
    ) -> Result<(), crate::media_gateway::MgwError> {
        self.released.lock().unwrap().push(handle);
        Ok(())
    }
    async fn forward_payload(
        &self,
        handle: CallHandle,
        _: VocoderFrame,
    ) -> Result<(), crate::media_gateway::MgwError> {
        self.forwarded.lock().unwrap().push(handle);
        Ok(())
    }
    async fn recv_event(&self) -> Option<MediaGatewayEvent> {
        std::future::pending().await
    }
    async fn register_inbound_session(
        &self,
        _: String,
        _: u16,
    ) -> Result<CallHandle, crate::media_gateway::MgwError> {
        Ok(INBOUND_HANDLE)
    }
    async fn inbound_answer(
        &self,
        session_id: &str,
        codec: &str,
    ) -> Result<(), crate::media_gateway::MgwError> {
        self.answered
            .lock()
            .unwrap()
            .push((session_id.to_string(), codec.to_string()));
        Ok(())
    }
    async fn inbound_reject(
        &self,
        session_id: &str,
        sip_status: u16,
    ) -> Result<(), crate::media_gateway::MgwError> {
        self.rejected
            .lock()
            .unwrap()
            .push((session_id.to_string(), sip_status));
        Ok(())
    }
}

fn forward_row(condition: ForwardingCondition) -> CallForwarding {
    CallForwarding {
        condition,
        authorized: true,
        active: true,
        forward_to: Some(FORWARD_TO.to_string()),
        to_voicemail: false,
        no_answer_seconds: None,
    }
}

fn runtime_with_gateway(hlr: Arc<M2mHlrRepo>) -> (MscRuntime, Arc<ForwardingGateway>) {
    let gateway = Arc::new(ForwardingGateway::default());
    let mut runtime = m2m_runtime(hlr);
    runtime.config.media_gateway = Some(gateway.clone());
    (runtime, gateway)
}

fn frame(handle: CallHandle) -> MediaGatewayEvent {
    MediaGatewayEvent::MediaFrame {
        handle,
        payload: VocoderFrame {
            payload: vec![0; 22],
            rate_bps: 8_550,
        },
        sequence: 1,
        service_option: 3,
    }
}

#[tokio::test]
async fn inbound_sip_call_with_unconditional_forwarding_is_relayed_to_the_target() {
    let (_client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = M2mHlrRepo::new();
    hlr.profile
        .lock()
        .unwrap()
        .forwarding
        .push(forward_row(ForwardingCondition::Unconditional));
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(hlr));

    runtime
        .handle_inbound_sip_invite_from(
            &endpoint,
            "s1".into(),
            SUBSCRIBER_NUMBER.into(),
            crate::caller_identity::CallerIdentity::number(Some("5551212".into())),
            vec!["PCMU".into()],
        )
        .await;
    let created = gateway.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].called_party.as_deref(), Some(FORWARD_TO));
    assert_eq!(created[0].calling_party.as_deref(), Some("5551212"));
    assert_eq!(
        created[0].diversion,
        Some(Diversion {
            number: SUBSCRIBER_NUMBER.into(),
            reason: DiversionReason::Unconditional,
            counter: 1,
        })
    );
    assert!(runtime.controller.snapshot(CallId(1)).is_none());

    assert!(runtime.hairpin_gateway_event(&frame(INBOUND_HANDLE)).await);
    assert!(gateway.forwarded.lock().unwrap().is_empty());
    runtime
        .hairpin_gateway_event(&MediaGatewayEvent::Answered {
            handle: OUTBOUND_HANDLE,
            sip_status: 200,
            codec: "PCMU".into(),
        })
        .await;
    assert_eq!(
        *gateway.answered.lock().unwrap(),
        vec![("s1".to_string(), "PCMU".to_string())]
    );
    runtime.hairpin_gateway_event(&frame(INBOUND_HANDLE)).await;
    runtime.hairpin_gateway_event(&frame(OUTBOUND_HANDLE)).await;
    assert_eq!(
        *gateway.forwarded.lock().unwrap(),
        vec![OUTBOUND_HANDLE, INBOUND_HANDLE]
    );
    runtime
        .hairpin_gateway_event(&MediaGatewayEvent::Released {
            handle: INBOUND_HANDLE,
            cause: ReleaseCause::RemoteReleased,
        })
        .await;
    assert_eq!(*gateway.released.lock().unwrap(), vec![OUTBOUND_HANDLE]);
    assert!(runtime.forwarding.hairpins.is_empty());
}

#[tokio::test]
async fn failed_forward_leg_rejects_the_caller_with_its_status() {
    let (_client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = M2mHlrRepo::new();
    hlr.profile
        .lock()
        .unwrap()
        .forwarding
        .push(forward_row(ForwardingCondition::Unconditional));
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(hlr));
    runtime
        .handle_inbound_sip_invite_from(
            &endpoint,
            "s2".into(),
            SUBSCRIBER_NUMBER.into(),
            crate::caller_identity::CallerIdentity::default(),
            vec!["PCMU".into()],
        )
        .await;
    runtime
        .hairpin_gateway_event(&MediaGatewayEvent::Failed {
            handle: OUTBOUND_HANDLE,
            sip_status: Some(486),
            cause: ReleaseCause::SipFailure,
            reason: "busy".into(),
        })
        .await;
    assert_eq!(
        *gateway.rejected.lock().unwrap(),
        vec![("s2".to_string(), 486)]
    );
    assert!(runtime.forwarding.hairpins.is_empty());
}

#[tokio::test]
async fn mobile_caller_to_a_forwarded_subscriber_gets_a_sip_route_with_diversion() {
    let hlr = M2mHlrRepo::new();
    hlr.profile
        .lock()
        .unwrap()
        .forwarding
        .push(forward_row(ForwardingCondition::Unconditional));
    let hlr = Arc::new(hlr);
    let (mut runtime, _gateway) = runtime_with_gateway(hlr.clone());
    let (_client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let caller = CallId(77);
    runtime
        .mo_call
        .mo_calling_numbers
        .insert(caller, "5551212".into());
    let destination = hlr
        .get_subscriber_by_phone_number(SUBSCRIBER_NUMBER)
        .await
        .unwrap()
        .unwrap();
    runtime
        .start_m2m_callee(&endpoint, caller, destination, Some("5551212".into()))
        .await;
    let route = runtime.mo_call.pending_sip_routes.get(&caller).unwrap();
    assert_eq!(route.called_number, FORWARD_TO);
    assert_eq!(
        route.diversion.as_ref().map(|d| d.number.as_str()),
        Some(SUBSCRIBER_NUMBER)
    );
    assert!(runtime.circuits.m2m_calls.is_empty());
    assert_eq!(
        runtime
            .mo_call
            .caller_identity(caller)
            .and_then(|identity| identity.redirecting)
            .map(|redirecting| redirecting.number),
        Some(SUBSCRIBER_NUMBER.to_string())
    );
}

#[tokio::test]
async fn forwarding_feature_requests_update_the_profile() {
    let hlr = Arc::new(M2mHlrRepo::new());
    let mut runtime = m2m_runtime(hlr.clone());
    let subscriber = hlr.subscriber_id;
    let register = FeatureRequest::Register {
        condition: ForwardingCondition::Busy,
        target: ForwardTarget::Number(FORWARD_TO.into()),
    };
    assert!(
        runtime
            .execute_feature_request(subscriber, Some(SUBSCRIBER_NUMBER), &register)
            .await
    );
    let row = hlr
        .profile
        .lock()
        .unwrap()
        .forwarding_for(ForwardingCondition::Busy);
    assert!(row.active);
    assert_eq!(row.forward_to.as_deref(), Some(FORWARD_TO));

    let deactivate = FeatureRequest::Deactivate {
        condition: ForwardingCondition::Busy,
    };
    assert!(
        runtime
            .execute_feature_request(subscriber, None, &deactivate)
            .await
    );
    assert!(
        !hlr.profile
            .lock()
            .unwrap()
            .forwarding_for(ForwardingCondition::Busy)
            .active
    );
    let activate = FeatureRequest::Activate {
        condition: ForwardingCondition::Busy,
    };
    assert!(
        runtime
            .execute_feature_request(subscriber, None, &activate)
            .await
    );
    let own = FeatureRequest::Register {
        condition: ForwardingCondition::Unconditional,
        target: ForwardTarget::Number(SUBSCRIBER_NUMBER.into()),
    };
    assert!(
        !runtime
            .execute_feature_request(subscriber, Some(SUBSCRIBER_NUMBER), &own)
            .await
    );
    let voicemail = FeatureRequest::Register {
        condition: ForwardingCondition::NoAnswer,
        target: ForwardTarget::Voicemail,
    };
    assert!(
        !runtime
            .execute_feature_request(subscriber, None, &voicemail)
            .await
    );
}

#[tokio::test]
async fn feature_treatment_plays_a_confirmation_tone_then_clears() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let mut runtime = m2m_runtime(Arc::new(M2mHlrRepo::new()));
    let call_id = CallId(9);
    runtime
        .play_caller_treatment(
            &endpoint,
            call_id,
            crate::forwarding::CallerTreatment::Confirm,
        )
        .await;
    let message = timeout(Duration::from_secs(1), client.poll_a1())
        .await
        .unwrap()
        .unwrap();
    let decoded = message.decode().unwrap();
    assert_eq!(decoded.message_type, cdma_ios::MessageType::Progress);
    let progress = cdma_ios::ProgressMessage::decode(&decoded.payload).unwrap();
    let records =
        cdma_ios::info_records::info_record_list(progress.ms_information_records.as_ref().unwrap());
    let signal = records.0[0].signal_info().unwrap().unwrap();
    assert_eq!(
        signal.signal,
        crate::supplementary::ToneSignal::Confirm as u8
    );
    assert!(runtime.media_gw.next_pending_clear_deadline().is_some());
}

#[tokio::test]
async fn busy_treatment_plays_the_busy_tone_then_clears() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let mut runtime = m2m_runtime(Arc::new(M2mHlrRepo::new()));
    runtime
        .play_caller_treatment(
            &endpoint,
            CallId(9),
            crate::forwarding::CallerTreatment::Busy,
        )
        .await;
    let decoded = receive(&client).await.decode().unwrap();
    assert_eq!(decoded.message_type, cdma_ios::MessageType::Progress);
    let progress = cdma_ios::ProgressMessage::decode(&decoded.payload).unwrap();
    let records =
        cdma_ios::info_records::info_record_list(progress.ms_information_records.as_ref().unwrap());
    let signal = records.0[0].signal_info().unwrap().unwrap();
    assert_eq!(signal.signal, crate::supplementary::ToneSignal::Busy as u8);
    assert!(runtime.media_gw.next_pending_clear_deadline().is_some());
}

#[test]
fn inbound_diversion_becomes_the_redirecting_number() {
    let identity = inbound_caller_identity(
        "5551212".into(),
        String::new(),
        false,
        Some(&Diversion {
            number: "5554000".into(),
            reason: DiversionReason::Busy,
            counter: 2,
        }),
    );
    let redirecting = identity.redirecting.unwrap();
    assert_eq!(redirecting.number, "5554000");
    assert_eq!(redirecting.hops, 2);
}

#[tokio::test]
async fn unanswered_page_is_forwarded_after_the_no_answer_time() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = M2mHlrRepo::new();
    hlr.profile.lock().unwrap().forwarding.push(CallForwarding {
        no_answer_seconds: Some(5),
        ..forward_row(ForwardingCondition::NoAnswer)
    });
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(hlr));
    runtime
        .handle_inbound_sip_invite_from(
            &endpoint,
            "s3".into(),
            SUBSCRIBER_NUMBER.into(),
            crate::caller_identity::CallerIdentity::number(Some("5551212".into())),
            vec!["PCMU".into()],
        )
        .await;
    let callee = *runtime.media_gw.inbound_by_call.keys().next().unwrap();
    while client.inbound_rx.lock().await.try_recv().is_ok() {}
    assert!(
        runtime.forwarding.no_answer.contains_key(&callee),
        "the no-answer timer starts with the page"
    );
    assert!(gateway.created.lock().unwrap().is_empty());

    runtime
        .tick_forwarding(&endpoint, Instant::now() + Duration::from_secs(6))
        .await;
    let created = gateway.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    assert_eq!(
        created[0].diversion.as_ref().map(|d| d.reason),
        Some(DiversionReason::Unavailable)
    );
    let hairpin = &runtime.forwarding.hairpins[0];
    assert_eq!(
        (hairpin.inbound, hairpin.outbound),
        (INBOUND_HANDLE, OUTBOUND_HANDLE)
    );
    assert!(gateway.rejected.lock().unwrap().is_empty());
    assert!(runtime.media_gw.inbound_by_call.is_empty());
    let cleared = timeout(Duration::from_secs(1), client.poll_a1())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleared.message_type(), cdma_ios::MessageType::ClearCommand);
}

#[tokio::test]
async fn declined_inbound_sip_call_follows_no_answer_forwarding() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = M2mHlrRepo::new();
    hlr.profile
        .lock()
        .unwrap()
        .forwarding
        .push(forward_row(ForwardingCondition::NoAnswer));
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(hlr));
    runtime
        .handle_inbound_sip_invite_from(
            &endpoint,
            "s4".into(),
            SUBSCRIBER_NUMBER.into(),
            crate::caller_identity::CallerIdentity::number(Some("5551212".into())),
            vec!["PCMU".into()],
        )
        .await;
    let callee = *runtime.media_gw.inbound_by_call.keys().next().unwrap();
    while client.inbound_rx.lock().await.try_recv().is_ok() {}
    runtime.arm_no_answer(callee).await;

    runtime
        .handle_bsc_a1_message(
            &endpoint,
            &test_node(),
            EncodedA1Message::from_message_for_call(
                &cdma_ios::Message::new(
                    cdma_ios::MessageType::ClearRequest,
                    cdma_ios::ClearRequestMessage {
                        cause: cdma_ios::Cause(0x16),
                        cause_layer3: None,
                    }
                    .encode()
                    .unwrap(),
                ),
                Some(callee.0),
            ),
        )
        .await;

    let created = gateway.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    assert_eq!(
        created[0].diversion.as_ref().map(|d| d.reason),
        Some(DiversionReason::NoAnswer)
    );
    assert!(gateway.rejected.lock().unwrap().is_empty());
    assert!(!runtime.forwarding.no_answer.contains_key(&callee));
    let cleared = receive(&client).await;
    assert_eq!(cleared.message_type(), cdma_ios::MessageType::ClearCommand);
}

#[tokio::test]
async fn silent_mobile_is_not_paged_and_forwards_at_once() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let mut hlr = M2mHlrRepo::new();
    hlr.last_heard_ago = chrono::Duration::seconds(600);
    hlr.profile
        .lock()
        .unwrap()
        .forwarding
        .push(forward_row(ForwardingCondition::NoAnswer));
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(hlr));
    runtime.config.vlr.inactive_after_secs = 120;
    runtime
        .handle_inbound_sip_invite_from(
            &endpoint,
            "s5".into(),
            SUBSCRIBER_NUMBER.into(),
            crate::caller_identity::CallerIdentity::number(Some("5551212".into())),
            vec!["PCMU".into()],
        )
        .await;

    while let Ok(message) = client.inbound_rx.lock().await.try_recv() {
        assert_ne!(message.message_type(), cdma_ios::MessageType::PagingRequest);
    }
    let created = gateway.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    assert_eq!(
        created[0].diversion.as_ref().map(|d| d.reason),
        Some(DiversionReason::Unavailable)
    );
    assert!(gateway.rejected.lock().unwrap().is_empty());
}

async fn receive(client: &cdma_bsc_a1_edge_compat::InProcessMscClient) -> EncodedA1Message {
    timeout(Duration::from_secs(1), client.poll_a1())
        .await
        .expect("MSC A1 message")
        .expect("A1 transport remains open")
}

fn origination(dialed: &str) -> cdma_ios::CompleteLayer3InformationMessage {
    let mut cli3 = cm_service_request_cli3(None);
    let mut request = cli3.layer3_information.decode_cm_service_request().unwrap();
    request.mobile_identity_imsi = MobileIdentity::Imsi(M2mHlrRepo::new().imsi.into());
    request.mobile_identity_esn = Some(MobileIdentity::Esn(0x8000_0001));
    request.called_party_ascii_number = Some(cdma_ios::CallingPartyAsciiNumber(
        dialed.as_bytes().to_vec(),
    ));
    cli3.layer3_information =
        cdma_ios::Layer3Information::from_cm_service_request(&request).unwrap();
    cli3
}

/// Originates `dialed`, completes the assignment and returns the tone
/// signal of the treatment Progress, or `None` when the call was routed.
async fn originate_for_treatment(
    runtime: &mut MscRuntime,
    client: &cdma_bsc_a1_edge_compat::InProcessMscClient,
    endpoint: &dyn MscA1Endpoint,
    dialed: &str,
) -> Option<u8> {
    let caller = CallId(4242);
    runtime
        .handle_bsc_a1_message(
            endpoint,
            &test_node(),
            EncodedA1Message::from_message_for_call(
                &cdma_ios::Message::new(
                    cdma_ios::MessageType::CompleteLayer3Information,
                    origination(dialed).encode().unwrap(),
                ),
                Some(caller.0),
            ),
        )
        .await;
    assert_eq!(
        receive(client).await.message_type(),
        cdma_ios::MessageType::AssignmentRequest
    );
    runtime
        .handle_bsc_a1_message(endpoint, &test_node(), m2m_assignment_complete(caller))
        .await;
    let message = timeout(Duration::from_millis(200), client.poll_a1())
        .await
        .ok()
        .flatten()?;
    let decoded = message.decode().unwrap();
    if decoded.message_type != cdma_ios::MessageType::Progress {
        return None;
    }
    let progress = cdma_ios::ProgressMessage::decode(&decoded.payload).unwrap();
    let records =
        cdma_ios::info_records::info_record_list(progress.ms_information_records.as_ref()?);
    Some(records.0[0].signal_info().unwrap()?.signal)
}

#[tokio::test]
async fn forwarding_feature_code_origination_registers_and_confirms() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = Arc::new(M2mHlrRepo::new());
    let (mut runtime, gateway) = runtime_with_gateway(hlr.clone());
    let signal = originate_for_treatment(
        &mut runtime,
        &client,
        &endpoint,
        &format!("*72{FORWARD_TO}"),
    )
    .await;
    assert_eq!(
        signal,
        Some(crate::supplementary::ToneSignal::Confirm as u8)
    );
    let row = hlr
        .profile
        .lock()
        .unwrap()
        .forwarding_for(ForwardingCondition::Unconditional);
    assert!(row.active);
    assert_eq!(row.forward_to.as_deref(), Some(FORWARD_TO));
    assert!(gateway.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_feature_code_origination_gets_reorder() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(M2mHlrRepo::new()));
    let signal = originate_for_treatment(&mut runtime, &client, &endpoint, "*55").await;
    assert_eq!(
        signal,
        Some(crate::supplementary::ToneSignal::AbbreviatedReorder as u8)
    );
    assert!(gateway.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn denied_origination_gets_reorder_and_no_sip_call() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = M2mHlrRepo::new();
    hlr.profile.lock().unwrap().origination_restriction =
        cdma_hlr::model::OriginationRestriction::Denied;
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(hlr));
    let signal = originate_for_treatment(&mut runtime, &client, &endpoint, "5550123").await;
    assert_eq!(
        signal,
        Some(crate::supplementary::ToneSignal::AbbreviatedReorder as u8)
    );
    assert!(gateway.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn single_number_origination_calls_the_allowed_number() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = M2mHlrRepo::new();
    hlr.profile.lock().unwrap().origination_restriction =
        cdma_hlr::model::OriginationRestriction::SingleNumber("5550199".into());
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(hlr));
    let signal = originate_for_treatment(&mut runtime, &client, &endpoint, "5550123").await;
    assert_eq!(signal, None);
    let created = gateway.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].called_party.as_deref(), Some("5550199"));
}

async fn invite(runtime: &mut MscRuntime, endpoint: &dyn MscA1Endpoint, session: &str) {
    runtime
        .handle_inbound_sip_invite_from(
            endpoint,
            session.into(),
            SUBSCRIBER_NUMBER.into(),
            crate::caller_identity::CallerIdentity::number(Some("5551212".into())),
            vec!["PCMU".into()],
        )
        .await;
}

#[tokio::test]
async fn termination_denied_rejects_inbound_calls() {
    let (_client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = M2mHlrRepo::new();
    {
        let mut profile = hlr.profile.lock().unwrap();
        profile.termination_denied = true;
        profile
            .forwarding
            .push(forward_row(ForwardingCondition::Unconditional));
    }
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(hlr));
    invite(&mut runtime, &endpoint, "s4").await;
    assert_eq!(
        *gateway.rejected.lock().unwrap(),
        vec![("s4".to_string(), 403)]
    );
    assert!(gateway.created.lock().unwrap().is_empty());
    assert!(runtime.mt_call.mt_plans.is_empty());
}

#[tokio::test]
async fn do_not_disturb_rejects_or_follows_no_answer_forwarding() {
    let (_client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = Arc::new(M2mHlrRepo::new());
    hlr.profile.lock().unwrap().do_not_disturb = true;
    let (mut runtime, gateway) = runtime_with_gateway(hlr.clone());
    invite(&mut runtime, &endpoint, "s5").await;
    assert_eq!(
        *gateway.rejected.lock().unwrap(),
        vec![("s5".to_string(), 480)]
    );
    assert!(runtime.mt_call.mt_plans.is_empty());

    hlr.profile
        .lock()
        .unwrap()
        .forwarding
        .push(forward_row(ForwardingCondition::NoAnswer));
    invite(&mut runtime, &endpoint, "s6").await;
    let created = gateway.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    assert_eq!(
        created[0].diversion.as_ref().map(|d| d.reason),
        Some(DiversionReason::NoAnswer)
    );
    assert!(runtime.mt_call.mt_plans.is_empty());
}

#[tokio::test]
async fn mobile_caller_to_a_barred_subscriber_gets_reorder_after_assignment() {
    let hlr = M2mHlrRepo::new();
    hlr.profile.lock().unwrap().termination_denied = true;
    let hlr = Arc::new(hlr);
    let (mut runtime, _gateway) = runtime_with_gateway(hlr.clone());
    let (_client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let caller = CallId(78);
    let destination = hlr
        .get_subscriber_by_phone_number(SUBSCRIBER_NUMBER)
        .await
        .unwrap()
        .unwrap();
    runtime
        .start_m2m_callee(&endpoint, caller, destination, Some("5551212".into()))
        .await;
    assert_eq!(
        runtime.forwarding.feature_treatments.get(&caller),
        Some(&crate::forwarding::CallerTreatment::Reorder)
    );
    assert!(runtime.mt_call.mt_plans.is_empty());
    assert!(runtime.mo_call.pending_sip_routes.is_empty());
}

#[tokio::test]
async fn unconditional_forward_pings_the_idle_handset_when_enabled() {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(8);
    let hlr = M2mHlrRepo::new();
    hlr.profile
        .lock()
        .unwrap()
        .forwarding
        .push(forward_row(ForwardingCondition::Unconditional));
    let (mut runtime, gateway) = runtime_with_gateway(Arc::new(hlr));
    runtime.config.supplementary.forwarding.reminder_ring = true;
    invite(&mut runtime, &endpoint, "s7").await;
    assert_eq!(gateway.created.lock().unwrap().len(), 1);
    let message = receive(&client).await;
    let decoded = message.decode().unwrap();
    assert_eq!(
        decoded.message_type,
        cdma_ios::MessageType::FeatureNotification
    );
    let notification = cdma_ios::FeatureNotificationMessage::decode(&decoded.payload).unwrap();
    assert_eq!(notification.tag, None);
    let records = cdma_ios::info_records::info_record_list(
        notification.ms_information_records.as_ref().unwrap(),
    );
    let signal = records.0[0].signal_info().unwrap().unwrap();
    assert_eq!((signal.signal_type, signal.signal), (0b01, 0b00_0100));
}
