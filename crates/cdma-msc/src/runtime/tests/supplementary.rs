use super::*;
use crate::supplementary::{FarEnd, FeatureState};

const A1_WAIT: Duration = Duration::from_secs(1);
const FIRST_SESSION: &str = "first-call";
const WAITING_SESSION: &str = "waiting-call";
const FIRST_CALLER: &str = "5551112222";
const WAITING_CALLER: &str = "5553334444";
const CODEC: &str = "PCMU";
const FIRST_HANDLE: CallHandle = CallHandle(1);
const WAITING_HANDLE: CallHandle = CallHandle(2);
const CW_SIGNAL_RECORD: [u8; 2] = [0x02, 0x40];
const REORDER_SIGNAL_RECORD: [u8; 2] = [0x01, 0x40];
const DIAL_TONE_RECORD: [u8; 2] = [0x00, 0x00];
const RINGBACK_RECORD: [u8; 2] = [0x00, 0x40];
const TONES_OFF_RECORD: [u8; 2] = [0x0F, 0xC0];
const THIRD_NUMBER: &str = "5550001111";
const THIRD_HANDLE: CallHandle = CallHandle(2);

#[derive(Default)]
struct CwGateway {
    next_handle: std::sync::atomic::AtomicU64,
    progress: std::sync::Mutex<Vec<String>>,
    answer: std::sync::Mutex<Vec<String>>,
    reject: std::sync::Mutex<Vec<(String, u16)>>,
    created: std::sync::Mutex<Vec<crate::media_gateway::CreateCallRequest>>,
    released: std::sync::Mutex<Vec<CallHandle>>,
    forwarded: std::sync::Mutex<Vec<CallHandle>>,
    holds: std::sync::Mutex<Vec<(CallHandle, bool)>>,
}

impl CwGateway {
    fn allocate(&self) -> CallHandle {
        let next = self
            .next_handle
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        CallHandle(next + 1)
    }
}

#[async_trait::async_trait]
impl MediaGatewayClient for CwGateway {
    async fn create_call(
        &self,
        request: crate::media_gateway::CreateCallRequest,
    ) -> Result<CallHandle, crate::media_gateway::MgwError> {
        self.created.lock().unwrap().push(request);
        Ok(self.allocate())
    }
    async fn answer_call(&self, _: CallHandle) -> Result<(), crate::media_gateway::MgwError> {
        Ok(())
    }
    async fn release_call(
        &self,
        handle: CallHandle,
        _: crate::media_gateway::ReleaseCause,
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
        Ok(self.allocate())
    }
    async fn inbound_progress(
        &self,
        session_id: &str,
    ) -> Result<(), crate::media_gateway::MgwError> {
        self.progress.lock().unwrap().push(session_id.to_string());
        Ok(())
    }
    async fn inbound_answer(
        &self,
        session_id: &str,
        _: &str,
    ) -> Result<(), crate::media_gateway::MgwError> {
        self.answer.lock().unwrap().push(session_id.to_string());
        Ok(())
    }
    async fn inbound_reject(
        &self,
        session_id: &str,
        sip_status: u16,
    ) -> Result<(), crate::media_gateway::MgwError> {
        self.reject
            .lock()
            .unwrap()
            .push((session_id.to_string(), sip_status));
        Ok(())
    }
    async fn set_hold(
        &self,
        handle: CallHandle,
        hold: bool,
    ) -> Result<(), crate::media_gateway::MgwError> {
        self.holds.lock().unwrap().push((handle, hold));
        Ok(())
    }
}

async fn settle_spawned() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

async fn receive(client: &cdma_bsc_a1_edge_compat::InProcessMscClient) -> EncodedA1Message {
    timeout(A1_WAIT, client.poll_a1())
        .await
        .expect("MSC A1 response")
        .expect("A1 transport remains open")
}

async fn receive_type(
    client: &cdma_bsc_a1_edge_compat::InProcessMscClient,
    message_type: cdma_ios::MessageType,
) -> EncodedA1Message {
    loop {
        let message = receive(client).await;
        if message.message_type() == message_type {
            return message;
        }
    }
}

fn assert_no_message(client: &cdma_bsc_a1_edge_compat::InProcessMscClient) {
    let pending = client.inbound_rx.try_lock().unwrap().try_recv();
    assert!(
        matches!(pending, Err(tokio::sync::mpsc::error::TryRecvError::Empty)),
        "unexpected A1 message {:?}",
        pending.map(|message| message.message_type())
    );
}

fn a1(message_type: cdma_ios::MessageType, payload: Vec<u8>, call_id: CallId) -> EncodedA1Message {
    EncodedA1Message::from_message_for_call(
        &cdma_ios::Message::new(message_type, payload),
        Some(call_id.0),
    )
}

fn flash_from_mobile(call_id: CallId, digits: Option<&str>) -> EncodedA1Message {
    let flash = cdma_ios::FlashWithInformationMessage {
        ms_information_records: digits.map(|digits| cdma_ios::MsInformationRecords {
            records: vec![cdma_ios::MsInformationRecord {
                record_type: 0x03,
                content: digits.as_bytes().to_vec(),
            }],
        }),
        ..Default::default()
    };
    a1(
        cdma_ios::MessageType::FlashWithInformation,
        flash.encode().unwrap(),
        call_id,
    )
}

fn decode_flash(message: &EncodedA1Message) -> cdma_ios::FlashWithInformationMessage {
    assert_eq!(
        message.message_type(),
        cdma_ios::MessageType::FlashWithInformation
    );
    cdma_ios::FlashWithInformationMessage::decode(&message.decode().unwrap().payload).unwrap()
}

struct Connected {
    runtime: MscRuntime,
    client: cdma_bsc_a1_edge_compat::InProcessMscClient,
    endpoint: cdma_bsc_a1_edge_compat::InProcessMscEndpoint,
    gateway: Arc<CwGateway>,
    hlr: Arc<M2mHlrRepo>,
    mobile: CallId,
    circuit: u16,
}

/// A mobile in conversation with an inbound SIP caller.
async fn connected_to_sip() -> Connected {
    let (client, endpoint) = cdma_bsc_a1_edge_compat::InProcessMscClient::pair(16);
    let hlr = Arc::new(M2mHlrRepo::new());
    let mut runtime = m2m_runtime(hlr.clone());
    let gateway = Arc::new(CwGateway::default());
    runtime.config.media_gateway = Some(gateway.clone());
    runtime
        .handle_inbound_sip_invite(
            &endpoint,
            FIRST_SESSION.to_string(),
            hlr.phone_number.to_string(),
            FIRST_CALLER.to_string(),
            vec![CODEC.to_string()],
        )
        .await;
    let page = receive(&client).await;
    let mobile = CallId(page.call_id().unwrap());
    let mut response = paging_response();
    response.tag = PagingRequestMessage::decode(&page.decode().unwrap().payload)
        .unwrap()
        .tag;
    runtime
        .handle_bsc_a1_message(
            &endpoint,
            &test_node(),
            a1(
                cdma_ios::MessageType::PagingResponse,
                response
                    .encode_a1(cdma_ios::CellId { cell: 1, sector: 0 })
                    .unwrap(),
                mobile,
            ),
        )
        .await;
    let assignment = receive_type(&client, cdma_ios::MessageType::AssignmentRequest).await;
    let circuit = AssignmentRequestMessage::decode(&assignment.decode().unwrap().payload)
        .unwrap()
        .circuit_identity_code
        .unwrap()
        .to_packed();
    runtime
        .handle_bsc_a1_message(&endpoint, &test_node(), m2m_assignment_complete(mobile))
        .await;
    receive_type(&client, cdma_ios::MessageType::AlertWithInformation).await;
    runtime
        .handle_bsc_a1_message(
            &endpoint,
            &test_node(),
            a1(
                cdma_ios::MessageType::Connect,
                ConnectMessage.encode().unwrap(),
                mobile,
            ),
        )
        .await;
    receive_type(&client, cdma_ios::MessageType::Progress).await;
    assert_eq!(
        runtime.controller.state(mobile),
        Some(cdma_ios::CallControlState::Connected)
    );
    assert_no_message(&client);
    Connected {
        runtime,
        client,
        endpoint,
        gateway,
        hlr,
        mobile,
        circuit,
    }
}

impl Connected {
    async fn second_sip_call(&mut self) {
        self.runtime
            .handle_inbound_sip_invite(
                &self.endpoint,
                WAITING_SESSION.to_string(),
                self.hlr.phone_number.to_string(),
                WAITING_CALLER.to_string(),
                vec![CODEC.to_string()],
            )
            .await;
    }

    async fn from_bsc(&mut self, message: EncodedA1Message) {
        self.runtime
            .handle_bsc_a1_message(&self.endpoint, &test_node(), message)
            .await;
    }

    async fn release_controlling_mobile(&mut self) {
        self.from_bsc(EncodedA1Message::from_message_for_call(
            &cdma_ios::Message::new(
                cdma_ios::MessageType::ClearRequest,
                cdma_ios::ClearRequestMessage {
                    cause: Cause(0x16),
                    cause_layer3: None,
                }
                .encode()
                .unwrap(),
            ),
            Some(self.mobile.0),
        ))
        .await;
        receive_type(&self.client, cdma_ios::MessageType::ClearCommand).await;
        self.from_bsc(EncodedA1Message::from_message_for_call(
            &cdma_ios::Message::new(
                cdma_ios::MessageType::ClearComplete,
                cdma_ios::ClearCompleteMessage {
                    power_down_indicator: false,
                }
                .encode()
                .unwrap(),
            ),
            Some(self.mobile.0),
        ))
        .await;
        assert_eq!(self.runtime.controller.state(self.mobile), None);
    }

    /// Pages the subscriber for the kept far end and answers the recall.
    async fn answer_recall(&mut self) -> CallId {
        self.runtime
            .tick_supplementary(&self.endpoint, std::time::Instant::now())
            .await;
        let page = receive_type(&self.client, cdma_ios::MessageType::PagingRequest).await;
        let recall = CallId(page.call_id().unwrap());
        let mut response = paging_response();
        response.tag = PagingRequestMessage::decode(&page.decode().unwrap().payload)
            .unwrap()
            .tag;
        self.from_bsc(a1(
            cdma_ios::MessageType::PagingResponse,
            response
                .encode_a1(cdma_ios::CellId { cell: 1, sector: 0 })
                .unwrap(),
            recall,
        ))
        .await;
        let assignment = receive_type(&self.client, cdma_ios::MessageType::AssignmentRequest).await;
        let assignment =
            cdma_ios::AssignmentRequestMessage::decode(&assignment.decode().unwrap().payload)
                .unwrap();
        assert_eq!(
            assignment.ms_information_records.unwrap().records[0],
            crate::supplementary::recall_alert_record(),
            "a recall uses the distinctive recall alert"
        );
        self.from_bsc(m2m_assignment_complete(recall)).await;
        let alert = receive_type(&self.client, cdma_ios::MessageType::AlertWithInformation).await;
        let alert = cdma_ios::AlertWithInformationMessage::decode(&alert.decode().unwrap().payload)
            .unwrap();
        assert_eq!(
            alert.ms_information_records.unwrap().records[0],
            crate::supplementary::recall_alert_record()
        );
        self.from_bsc(a1(
            cdma_ios::MessageType::Connect,
            ConnectMessage.encode().unwrap(),
            recall,
        ))
        .await;
        recall
    }

    fn active_handle(&self) -> Option<CallHandle> {
        self.runtime.circuits.circuits[&self.circuit].media_gateway_handle
    }

    async fn tone(&self) -> [u8; 2] {
        let flash = decode_flash(&receive(&self.client).await);
        assert_eq!(flash.tag, None);
        let records = flash.ms_information_records.unwrap().records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].record_type, 0x05);
        records[0].content.clone().try_into().unwrap()
    }

    async fn gateway_event(&mut self, event: MediaGatewayEvent) -> bool {
        self.runtime
            .supplementary_gateway_event(&self.endpoint, &event)
            .await
    }

    fn state(&self) -> Option<FeatureState> {
        self.runtime
            .supplementary
            .parties
            .get(&self.mobile)
            .map(|party| party.state)
    }
}

#[tokio::test]
async fn waiting_sip_call_is_offered_answered_and_swapped() {
    let mut call = connected_to_sip().await;
    call.second_sip_call().await;

    let notification = decode_flash(&receive(&call.client).await);
    let tag = notification.tag.expect("the notification is acknowledged");
    let records = notification.ms_information_records.unwrap().records;
    assert_eq!(records[0].record_type, 0x05);
    assert_eq!(records[0].content, CW_SIGNAL_RECORD);
    assert_eq!(records[1].record_type, 0x03);
    assert_eq!(records.len(), 2, "P_REV 6 has no Call Waiting Indicator");
    assert_eq!(
        *call.gateway.progress.lock().unwrap(),
        vec![FIRST_SESSION, WAITING_SESSION]
    );
    assert!(call.gateway.reject.lock().unwrap().is_empty());
    assert_eq!(call.state(), Some(FeatureState::CwNotification));
    assert_eq!(call.active_handle(), Some(FIRST_HANDLE));

    call.from_bsc(a1(
        cdma_ios::MessageType::FlashWithInformationAck,
        cdma_ios::FlashWithInformationAckMessage {
            tag,
            service_option_connection_identifier: None,
        }
        .encode()
        .unwrap(),
        call.mobile,
    ))
    .await;
    assert!(call.runtime.supplementary.pending_acks.is_empty());

    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(
        *call.gateway.answer.lock().unwrap(),
        vec![FIRST_SESSION, WAITING_SESSION]
    );
    assert_eq!(call.state(), Some(FeatureState::CwHeld));
    assert_eq!(call.active_handle(), Some(WAITING_HANDLE));
    let listed = call.runtime.call_list_entries();
    let view = listed[0].supplementary.as_ref().unwrap();
    assert_eq!(view.selected_party.as_deref(), Some(WAITING_CALLER));
    assert_eq!(view.held_party.as_deref(), Some(FIRST_CALLER));
    settle_spawned().await;
    assert_eq!(
        *call.gateway.holds.lock().unwrap(),
        vec![(FIRST_HANDLE, true)]
    );

    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(call.state(), Some(FeatureState::CwHeld));
    assert_eq!(call.active_handle(), Some(FIRST_HANDLE));
    assert_no_message(&call.client);
    settle_spawned().await;
    let holds = call.gateway.holds.lock().unwrap().clone();
    assert_eq!(holds[0], (FIRST_HANDLE, true));
    let mut swapped = holds[1..].to_vec();
    swapped.sort_by_key(|(handle, _)| handle.0);
    assert_eq!(
        swapped,
        vec![(FIRST_HANDLE, false), (WAITING_HANDLE, true)],
        "the SIP party not routed to the mobile is held"
    );

    assert!(
        call.runtime
            .supplementary_gateway_event(
                &call.endpoint,
                &MediaGatewayEvent::Released {
                    handle: WAITING_HANDLE,
                    cause: crate::media_gateway::ReleaseCause::RemoteReleased,
                },
            )
            .await
    );
    assert_eq!(call.state(), None, "the party dissolves back to two-way");
    assert_eq!(call.active_handle(), Some(FIRST_HANDLE));
    assert_eq!(
        call.runtime.controller.state(call.mobile),
        Some(cdma_ios::CallControlState::Connected)
    );
    assert_no_message(&call.client);
}

#[tokio::test]
async fn releasing_the_selected_party_reconnects_the_held_one() {
    let mut call = connected_to_sip().await;
    call.second_sip_call().await;
    receive(&call.client).await;
    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(call.active_handle(), Some(WAITING_HANDLE));
    assert!(
        call.runtime
            .supplementary_gateway_event(
                &call.endpoint,
                &MediaGatewayEvent::Released {
                    handle: WAITING_HANDLE,
                    cause: crate::media_gateway::ReleaseCause::RemoteReleased,
                },
            )
            .await
    );
    assert_eq!(call.active_handle(), Some(FIRST_HANDLE));
    assert!(call.runtime.supplementary.parties.is_empty());
    assert!(
        !call
            .runtime
            .supplementary_gateway_event(
                &call.endpoint,
                &MediaGatewayEvent::Released {
                    handle: FIRST_HANDLE,
                    cause: crate::media_gateway::ReleaseCause::RemoteReleased,
                },
            )
            .await,
        "the last far end uses the two-party release"
    );
}

#[tokio::test]
async fn unanswered_waiting_call_is_repeated_then_rejected() {
    let mut call = connected_to_sip().await;
    call.second_sip_call().await;
    receive(&call.client).await;
    let offered = call.runtime.supplementary.parties[&call.mobile]
        .cw_offered_at
        .unwrap();
    let repeat = crate::supplementary::CALL_WAITING_REPEAT;
    let no_answer = Duration::from_millis(
        call.runtime
            .config
            .supplementary
            .call_waiting
            .no_answer_timeout_ms,
    );

    call.runtime
        .tick_supplementary(&call.endpoint, offered + repeat)
        .await;
    let repeated = decode_flash(&receive(&call.client).await);
    assert_eq!(
        repeated.ms_information_records.unwrap().records[0].content,
        CW_SIGNAL_RECORD
    );

    call.runtime
        .tick_supplementary(&call.endpoint, offered + no_answer)
        .await;
    assert_eq!(
        *call.gateway.reject.lock().unwrap(),
        vec![(WAITING_SESSION.to_string(), 480)]
    );
    assert!(call.runtime.supplementary.parties.is_empty());
    assert_eq!(call.active_handle(), Some(FIRST_HANDLE));
}

#[tokio::test]
async fn unanswered_waiting_call_follows_no_answer_forwarding() {
    let mut call = connected_to_sip().await;
    call.hlr
        .profile
        .lock()
        .unwrap()
        .forwarding
        .push(cdma_hlr::model::CallForwarding {
            condition: cdma_hlr::model::ForwardingCondition::NoAnswer,
            authorized: true,
            active: true,
            forward_to: Some("5559000".into()),
            to_voicemail: false,
            no_answer_seconds: None,
        });
    call.second_sip_call().await;
    receive(&call.client).await;
    let offered = call.runtime.supplementary.parties[&call.mobile]
        .cw_offered_at
        .unwrap();
    let no_answer = Duration::from_millis(
        call.runtime
            .config
            .supplementary
            .call_waiting
            .no_answer_timeout_ms,
    );
    call.runtime
        .tick_supplementary(
            &call.endpoint,
            offered + crate::supplementary::CALL_WAITING_REPEAT,
        )
        .await;
    receive(&call.client).await;

    let created_before = call.gateway.created.lock().unwrap().len();
    call.runtime
        .tick_supplementary(&call.endpoint, offered + no_answer)
        .await;
    assert!(call.gateway.reject.lock().unwrap().is_empty());
    let created = call.gateway.created.lock().unwrap().clone();
    assert_eq!(created.len(), created_before + 1);
    let forwarded = created.last().unwrap();
    assert_eq!(forwarded.called_party.as_deref(), Some("5559000"));
    assert_eq!(
        forwarded.diversion.as_ref().map(|d| d.reason),
        Some(crate::media_gateway::DiversionReason::NoAnswer)
    );
    assert!(call.runtime.supplementary.parties.is_empty());
    assert_eq!(call.active_handle(), Some(FIRST_HANDLE));
}

#[tokio::test]
async fn abandoned_waiting_call_returns_to_two_way() {
    let mut call = connected_to_sip().await;
    call.second_sip_call().await;
    receive(&call.client).await;
    call.runtime
        .handle_inbound_sip_cancel(&call.endpoint, WAITING_SESSION.to_string())
        .await;
    assert!(call.runtime.supplementary.parties.is_empty());
    assert_eq!(
        call.runtime.controller.state(call.mobile),
        Some(cdma_ios::CallControlState::Connected)
    );
    assert_no_message(&call.client);
}

#[tokio::test]
async fn unacknowledged_notification_is_resent_once() {
    let mut call = connected_to_sip().await;
    call.second_sip_call().await;
    let first = decode_flash(&receive(&call.client).await).tag.unwrap();
    let deadline = call.runtime.supplementary.pending_acks[&first.0].deadline;
    call.runtime
        .tick_supplementary(&call.endpoint, deadline)
        .await;
    let resent = decode_flash(&receive(&call.client).await).tag.unwrap();
    assert_ne!(first, resent);
    let deadline = call.runtime.supplementary.pending_acks[&resent.0].deadline;
    call.runtime
        .tick_supplementary(&call.endpoint, deadline)
        .await;
    assert!(call.runtime.supplementary.pending_acks.is_empty());
    assert_no_message(&call.client);
}

#[tokio::test]
async fn busy_treatment_applies_when_call_waiting_is_off() {
    let mut call = connected_to_sip().await;
    call.runtime.config.supplementary.call_waiting.enabled = false;
    call.second_sip_call().await;
    assert_eq!(
        *call.gateway.reject.lock().unwrap(),
        vec![(WAITING_SESSION.to_string(), 486)]
    );
    assert!(call.runtime.supplementary.parties.is_empty());
    assert_no_message(&call.client);
}

#[tokio::test]
async fn cancel_code_refuses_later_waiting_calls_and_bare_flash_is_denied() {
    let mut call = connected_to_sip().await;
    call.runtime.config.supplementary.three_way_calling.enabled = false;
    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    let denied = decode_flash(&receive(&call.client).await);
    assert_eq!(denied.tag, None);
    assert_eq!(
        denied.ms_information_records.unwrap().records[0].content,
        REORDER_SIGNAL_RECORD
    );
    assert!(call.runtime.supplementary.parties.is_empty());

    call.from_bsc(flash_from_mobile(call.mobile, Some("*70")))
        .await;
    receive(&call.client).await;
    assert!(call.runtime.supplementary.parties[&call.mobile].cw_cancelled_for_call);
    call.second_sip_call().await;
    assert_eq!(
        *call.gateway.reject.lock().unwrap(),
        vec![(WAITING_SESSION.to_string(), 486)]
    );
}

#[tokio::test]
async fn controlling_mobile_release_recalls_the_waiting_caller() {
    let mut call = connected_to_sip().await;
    call.second_sip_call().await;
    receive(&call.client).await;
    call.release_controlling_mobile().await;
    assert!(call.gateway.reject.lock().unwrap().is_empty());
    assert!(call.runtime.supplementary.parties.is_empty());
    assert_eq!(call.runtime.supplementary.reoffers.len(), 1);

    let recall = call.answer_recall().await;
    assert_eq!(
        *call.gateway.answer.lock().unwrap(),
        vec![FIRST_SESSION, WAITING_SESSION],
        "answering the recall answers the waiting caller"
    );
    assert_eq!(
        call.runtime.controller.state(recall),
        Some(cdma_ios::CallControlState::Connected)
    );
    assert!(call.runtime.supplementary.recalls.is_empty());
}

#[tokio::test]
async fn controlling_mobile_release_recalls_the_held_party() {
    let mut call = connected_to_sip().await;
    call.second_sip_call().await;
    receive(&call.client).await;
    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(call.state(), Some(FeatureState::CwHeld));
    settle_spawned().await;
    call.release_controlling_mobile().await;
    settle_spawned().await;
    assert!(
        call.gateway
            .released
            .lock()
            .unwrap()
            .contains(&WAITING_HANDLE),
        "the selected party is released with the controlling mobile"
    );
    assert!(
        !call
            .gateway
            .released
            .lock()
            .unwrap()
            .contains(&FIRST_HANDLE)
    );

    let recall = call.answer_recall().await;
    assert_eq!(
        call.runtime.media_gw.media_gateway_calls.get(&FIRST_HANDLE),
        Some(&recall)
    );
    settle_spawned().await;
    assert_eq!(
        call.gateway.holds.lock().unwrap().last(),
        Some(&(FIRST_HANDLE, false)),
        "the held SIP party is resumed"
    );
}

#[tokio::test]
async fn unanswered_recall_releases_the_kept_party() {
    let mut call = connected_to_sip().await;
    call.second_sip_call().await;
    receive(&call.client).await;
    call.release_controlling_mobile().await;
    call.runtime
        .tick_supplementary(&call.endpoint, std::time::Instant::now())
        .await;
    receive_type(&call.client, cdma_ios::MessageType::PagingRequest).await;
    assert_eq!(call.runtime.supplementary.recalls.len(), 1);
    call.runtime
        .tick_supplementary(
            &call.endpoint,
            std::time::Instant::now() + Duration::from_secs(3600),
        )
        .await;
    settle_spawned().await;
    assert!(call.runtime.supplementary.recalls.is_empty());
    assert_eq!(
        *call.gateway.reject.lock().unwrap(),
        vec![(WAITING_SESSION.to_string(), 487)],
        "clearing the unanswered recall rejects the waiting caller"
    );
}

#[tokio::test]
async fn selected_party_leaving_during_a_notification_realerts_the_mobile() {
    let mut call = connected_to_sip().await;
    call.second_sip_call().await;
    receive(&call.client).await;
    assert!(
        call.gateway_event(MediaGatewayEvent::Released {
            handle: FIRST_HANDLE,
            cause: crate::media_gateway::ReleaseCause::RemoteReleased,
        })
        .await
    );
    receive_type(&call.client, cdma_ios::MessageType::AlertWithInformation).await;
    assert_eq!(
        call.runtime.controller.state(call.mobile),
        Some(cdma_ios::CallControlState::Alerting)
    );
    call.from_bsc(a1(
        cdma_ios::MessageType::Connect,
        ConnectMessage.encode().unwrap(),
        call.mobile,
    ))
    .await;
    assert_eq!(
        call.runtime.controller.state(call.mobile),
        Some(cdma_ios::CallControlState::Connected)
    );
    assert_eq!(
        *call.gateway.answer.lock().unwrap(),
        vec![FIRST_SESSION, WAITING_SESSION]
    );
    assert_eq!(call.active_handle(), Some(WAITING_HANDLE));
    assert_eq!(call.state(), None, "the party dissolves back to two-way");
}

#[tokio::test]
async fn waiting_mobile_caller_hears_ringback_and_connects_on_answer() {
    let mut call = connected_to_sip().await;
    let caller = CallId(4242);
    let request = cm_service_request_cli3(Some(vec![0x81, 0x55, 0x95, 0x78, 0x56, 0x34]));
    call.from_bsc(a1(
        cdma_ios::MessageType::CompleteLayer3Information,
        request.encode().unwrap(),
        caller,
    ))
    .await;
    let mut saw_assignment = false;
    let mut saw_notification = false;
    for _ in 0..2 {
        let message = receive(&call.client).await;
        match message.message_type() {
            cdma_ios::MessageType::AssignmentRequest => {
                assert_eq!(message.call_id(), Some(caller.0));
                saw_assignment = true;
            }
            cdma_ios::MessageType::FlashWithInformation => {
                assert_eq!(message.call_id(), Some(call.mobile.0));
                saw_notification = true;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(saw_assignment && saw_notification);
    assert_eq!(
        call.runtime.supplementary.mobile_owner.get(&caller),
        Some(&call.mobile)
    );
    assert!(
        call.runtime.mt_call.mt_plans.is_empty(),
        "the busy mobile is not paged"
    );

    call.from_bsc(m2m_assignment_complete(caller)).await;
    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(
        receive_type(&call.client, cdma_ios::MessageType::Progress)
            .await
            .call_id(),
        Some(caller.0)
    );
    assert_eq!(
        call.runtime.controller.state(caller),
        Some(cdma_ios::CallControlState::Connected)
    );
    let party = &call.runtime.supplementary.parties[&call.mobile];
    assert_eq!(party.selected, Some(FarEnd::Mobile(caller)));
    assert_eq!(party.held, Some(FarEnd::Sip(FIRST_HANDLE)));
    let caller_circuit = call
        .runtime
        .circuits
        .circuits
        .iter()
        .find(|(_, session)| session.call_id == caller)
        .map(|(circuit, _)| *circuit)
        .unwrap();
    assert_eq!(
        call.runtime.circuits.circuits[&call.circuit].peer_circuit_id,
        Some(caller_circuit)
    );
    assert_eq!(
        call.runtime.circuits.circuits[&caller_circuit].peer_circuit_id,
        Some(call.circuit)
    );
    assert_eq!(call.active_handle(), None);

    assert!(call.runtime.supplementary.injections.is_empty());

    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(call.active_handle(), Some(FIRST_HANDLE));
    assert_eq!(
        call.runtime.circuits.circuits[&call.circuit].peer_circuit_id,
        None
    );
    assert_eq!(
        call.runtime.circuits.circuits[&caller_circuit].peer_circuit_id,
        None
    );
    assert_eq!(
        call.runtime
            .supplementary
            .injections
            .get(&caller_circuit)
            .map(|injection| injection.kind),
        Some(crate::conference::InjectionKind::Hold),
        "the held mobile hears the hold source"
    );

    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert!(
        call.runtime.supplementary.injections.is_empty(),
        "a retrieved mobile hears its party again"
    );
}

#[tokio::test]
async fn inband_call_waiting_tone_replaces_forward_voice_for_one_burst() {
    let mut call = connected_to_sip().await;
    call.runtime.config.supplementary.call_waiting.inband_tone = true;
    call.second_sip_call().await;
    decode_flash(&receive(&call.client).await);
    assert_eq!(
        call.runtime
            .supplementary
            .injections
            .get(&call.circuit)
            .map(|injection| injection.kind),
        Some(crate::conference::InjectionKind::CallWaitingTone)
    );
    assert!(call.runtime.supplementary.media_active());
    assert!(
        call.gateway_event(MediaGatewayEvent::MediaFrame {
            handle: FIRST_HANDLE,
            payload: VocoderFrame {
                payload: vec![0; 16],
                rate_bps: 1200,
            },
            sequence: 1,
            service_option: 0,
        })
        .await,
        "the active far end is muted during the burst"
    );
    for _ in 0..20 {
        call.runtime.supplementary_media_tick().await;
    }
    assert!(call.runtime.supplementary.injections.is_empty());
    assert!(!call.runtime.supplementary.media_active());
}

#[tokio::test]
async fn three_way_call_adds_conferences_and_drops_a_sip_party() {
    let mut call = connected_to_sip().await;
    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(call.tone().await, DIAL_TONE_RECORD);
    assert_eq!(call.state(), Some(FeatureState::AddingOn));
    assert_eq!(call.active_handle(), None, "the first party is held");

    call.from_bsc(flash_from_mobile(call.mobile, Some(THIRD_NUMBER)))
        .await;
    assert_eq!(call.tone().await, TONES_OFF_RECORD);
    {
        let created = call.gateway.created.lock().unwrap();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].called_party.as_deref(), Some(THIRD_NUMBER));
        assert_eq!(
            created[0].calling_party.as_deref(),
            Some(call.hlr.phone_number)
        );
    }
    assert_eq!(call.state(), Some(FeatureState::HoldingTwoWay));
    assert_eq!(call.active_handle(), Some(THIRD_HANDLE));

    assert!(
        call.gateway_event(MediaGatewayEvent::Ringing {
            handle: THIRD_HANDLE,
            sip_status: 180,
            codec: CODEC.to_string(),
        })
        .await
    );
    assert_eq!(call.tone().await, RINGBACK_RECORD);
    assert!(
        call.gateway_event(MediaGatewayEvent::Answered {
            handle: THIRD_HANDLE,
            sip_status: 200,
            codec: CODEC.to_string(),
        })
        .await
    );
    assert_eq!(call.tone().await, TONES_OFF_RECORD);
    assert!(
        call.gateway_event(MediaGatewayEvent::MediaFrame {
            handle: FIRST_HANDLE,
            payload: VocoderFrame {
                payload: vec![0; 16],
                rate_bps: 1200,
            },
            sequence: 1,
            service_option: 0,
        })
        .await,
        "the held party is not heard"
    );

    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(call.state(), Some(FeatureState::ThreeWay));
    assert_eq!(call.active_handle(), None);
    let bridge = &call.runtime.supplementary.conferences[&call.mobile];
    assert!(bridge.contains(crate::conference::MediaEndpoint::Circuit(call.circuit)));
    assert!(bridge.contains(crate::conference::MediaEndpoint::Gateway(FIRST_HANDLE)));
    assert!(bridge.contains(crate::conference::MediaEndpoint::Gateway(THIRD_HANDLE)));
    call.runtime.mix_conferences().await;
    let mut forwarded = call.gateway.forwarded.lock().unwrap().clone();
    forwarded.sort_by_key(|handle| handle.0);
    assert_eq!(forwarded, vec![FIRST_HANDLE, THIRD_HANDLE]);

    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(*call.gateway.released.lock().unwrap(), vec![THIRD_HANDLE]);
    assert!(call.runtime.supplementary.conferences.is_empty());
    assert_eq!(call.state(), None, "back to a plain two-party call");
    assert_eq!(call.active_handle(), Some(FIRST_HANDLE));
    assert_no_message(&call.client);
}

#[tokio::test]
async fn failed_third_party_reconnects_the_held_party() {
    let mut call = connected_to_sip().await;
    call.from_bsc(flash_from_mobile(call.mobile, Some(THIRD_NUMBER)))
        .await;
    assert_eq!(call.state(), Some(FeatureState::HoldingTwoWay));
    assert_eq!(call.active_handle(), Some(THIRD_HANDLE));
    assert!(
        call.gateway_event(MediaGatewayEvent::Failed {
            handle: THIRD_HANDLE,
            sip_status: Some(486),
            cause: crate::media_gateway::ReleaseCause::SipFailure,
            reason: "busy".to_string(),
        })
        .await
    );
    assert_eq!(call.tone().await, REORDER_SIGNAL_RECORD);
    assert_eq!(call.state(), None);
    assert_eq!(call.active_handle(), Some(FIRST_HANDLE));
    assert_eq!(
        call.runtime.controller.state(call.mobile),
        Some(cdma_ios::CallControlState::Connected)
    );
    assert_no_message(&call.client);
}

#[tokio::test]
async fn busy_local_third_party_is_denied_and_held_party_released_ends_the_call() {
    let mut call = connected_to_sip().await;
    let own_number = call.hlr.phone_number;
    call.from_bsc(flash_from_mobile(call.mobile, Some(own_number)))
        .await;
    assert_eq!(call.tone().await, REORDER_SIGNAL_RECORD);
    assert_eq!(call.state(), None);
    assert!(call.gateway.created.lock().unwrap().is_empty());

    call.from_bsc(flash_from_mobile(call.mobile, None)).await;
    assert_eq!(call.tone().await, DIAL_TONE_RECORD);
    assert!(
        !call
            .gateway_event(MediaGatewayEvent::Released {
                handle: FIRST_HANDLE,
                cause: crate::media_gateway::ReleaseCause::RemoteReleased,
            })
            .await,
        "4H: the existing release clears the mobile"
    );
    assert!(call.runtime.supplementary.parties.is_empty());
    assert_eq!(
        call.runtime.media_gw.media_gateway_calls.get(&FIRST_HANDLE),
        Some(&call.mobile)
    );
}
