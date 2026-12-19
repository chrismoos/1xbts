use std::collections::{HashMap, VecDeque};

mod delivery;
#[cfg(test)]
mod delivery_tests;
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{info, warn};
use uuid::Uuid;

use cdma_hlr::repository::HlrRepository;
use cdma_ios::{
    AddsDeliverAckMessage, AddsDeliverMessage, AddsPageAckMessage, AddsPageMessage,
    AddsTransferMessage, AddsUserPart, MobileIdentity, Tag,
};
use cdma_smsc::model::MoSmsFingerprint;
use cdma_smsc::repository::SmscRepository;

use crate::base_station::BaseStationId;
use crate::runtime::MscA1Endpoint;

fn encode_delivery_payload(
    command: &cdma_smsc::proto::DeliveryCommand,
    message_id: u16,
) -> Result<Vec<u8>, cdma_common::sms::SmsEncodeError> {
    use cdma_common::sms::{
        TELESERVICE_WMT, UserData, encode_sms_deliver, encode_sms_deliver_typed,
    };

    let teleservice = command
        .teleservice_id
        .and_then(|id| u16::try_from(id).ok())
        .unwrap_or(TELESERVICE_WMT);
    if teleservice == TELESERVICE_WMT && command.raw_user_data.is_none() {
        return encode_sms_deliver(&command.originating_number, &command.text, message_id);
    }
    let user_data = match command.raw_user_data.as_deref() {
        Some(bytes) => UserData::Octet(bytes.to_vec()),
        None => UserData::text(&command.text),
    };
    encode_sms_deliver_typed(
        &command.originating_number,
        teleservice,
        &user_data,
        message_id,
    )
}

use cdma_smsc::proto::delivery_outcome::Result as OutcomeResult;

struct SmsCorrelation {
    encoding: Option<u8>,
    rejected_encoding: Option<u8>,
    sms_id: Uuid,
    attempt_id: Uuid,
    sent_at: Instant,
    mobile_identity: MobileIdentity,
    node: BaseStationId,
    remaining: VecDeque<Vec<u8>>,
    delivered: u32,
    traffic_call: Option<crate::call_control::CallId>,
    request_transport_ack: bool,
    reply_seq: Option<u8>,
    link_acked: bool,
    transport_ack_timeout: Duration,
}

pub(crate) struct SmsTrafficDelivery {
    pub sms_id: Uuid,
    pub attempt_id: Uuid,
    pub mobile_identity: MobileIdentity,
    pub serving_node: BaseStationId,
    pub adds_page: Vec<u8>,
    remaining: VecDeque<Vec<u8>>,
    request_transport_ack: bool,
    transport_ack_timeout: Duration,
}

pub(crate) struct MscSmsCoordinator {
    hlr: Arc<dyn HlrRepository>,
    access_mode: crate::admission::AccessMode,
    next_tag: u32,
    completed_sms_calls: Vec<crate::call_control::CallId>,
    pending: HashMap<u32, SmsCorrelation>,
    outcomes: Option<tokio::sync::mpsc::Sender<cdma_smsc::proto::DeliveryOutcome>>,
    mo_submitter: Option<Arc<dyn cdma_smsc::client::MoSubmitter>>,
    traffic_deliveries: Vec<SmsTrafficDelivery>,
    serving_nodes: HashMap<String, BaseStationId>,
}

#[derive(Debug, Clone)]
pub enum SmsDestinationKey {
    PhoneNumber(String),
    Imsi(String),
}

impl std::fmt::Display for SmsDestinationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SmsDestinationKey::PhoneNumber(num) => write!(f, "phone={num}"),
            SmsDestinationKey::Imsi(imsi) => write!(f, "imsi={imsi}"),
        }
    }
}

/// Inputs to a management-plane SMS send request.
#[derive(Debug)]
pub struct SmsSendRequest {
    pub options: Option<Box<cdma_smsc::proto::BearerOptions>>,
    pub message_idempotency_key: Option<String>,
    pub originating_number: String,
    pub text: String,
    pub destination: SmsDestinationKey,
    pub timeout_ms: u64,
    /// C.S0015-B teleservice ID. `None` selects WMT (0x1002).
    pub teleservice_id: Option<u16>,
    /// Opaque User Data bytes for non-text teleservices. When set, the BSC
    /// emits these verbatim as the bearer-data User Data sub-parameter
    /// (MSG_ENCODING=0x00 octet) instead of encoding `text`. Used to carry
    /// WAP Push PDUs end to end.
    pub raw_user_data: Option<Vec<u8>>,
    /// The base station to page through when the caller already knows it,
    /// as the registration path does. Otherwise the HLR binding decides.
    pub serving_node: Option<BaseStationId>,
}

impl MscSmsCoordinator {
    pub(crate) fn new(
        _smsc: Arc<dyn SmscRepository>,
        hlr: Arc<dyn HlrRepository>,
        access_mode: crate::admission::AccessMode,
    ) -> Self {
        Self {
            hlr,
            access_mode,
            next_tag: 1,
            completed_sms_calls: Vec::new(),
            pending: HashMap::new(),
            outcomes: None,
            mo_submitter: None,
            traffic_deliveries: Vec::new(),
            serving_nodes: HashMap::new(),
        }
    }

    pub(crate) fn record_mobile_contact(&mut self, imsi: &str, node: &BaseStationId) {
        self.serving_nodes.insert(imsi.to_string(), node.clone());
    }

    pub(crate) fn remove_serving_node(&mut self, node: &BaseStationId) {
        self.serving_nodes.retain(|_, serving| serving != node);
    }

    fn delivery_node(
        &self,
        identity: &MobileIdentity,
        supplied: Option<&str>,
    ) -> Option<BaseStationId> {
        if let Some(node) = supplied {
            return Some(BaseStationId(node.to_string()));
        }
        let MobileIdentity::Imsi(imsi) = identity else {
            return None;
        };
        self.serving_nodes.get(imsi).cloned()
    }

    pub(crate) fn set_mo_submitter(&mut self, submitter: Arc<dyn cdma_smsc::client::MoSubmitter>) {
        self.mo_submitter = Some(submitter);
    }

    pub(crate) fn set_outcome_reporter(
        &mut self,
        outcomes: tokio::sync::mpsc::Sender<cdma_smsc::proto::DeliveryOutcome>,
    ) {
        self.outcomes = Some(outcomes);
    }

    async fn report(
        &self,
        sms_id: Uuid,
        attempt_id: Uuid,
        result: OutcomeResult,
        detail: Option<String>,
    ) {
        self.report_progress(sms_id, attempt_id, result, detail, 0, None)
            .await;
    }
    async fn report_progress(
        &self,
        sms_id: Uuid,
        attempt_id: Uuid,
        result: OutcomeResult,
        detail: Option<String>,
        segments_delivered: u32,
        rejected_encoding: Option<u8>,
    ) {
        let Some(outcomes) = self.outcomes.as_ref() else {
            return;
        };
        let outcome = cdma_smsc::proto::DeliveryOutcome {
            sms_id: sms_id.to_string(),
            attempt_id: attempt_id.to_string(),
            result: result as i32,
            detail,
            segments_delivered,
            rejected_encoding: rejected_encoding.map(u32::from),
        };
        if outcomes.send(outcome).await.is_err() {
            warn!("MSC SMS: could not report the outcome for {sms_id}");
        }
    }

    pub(crate) async fn destination_admitted(&self, destination: &SmsDestinationKey) -> bool {
        if self.access_mode == crate::admission::AccessMode::Open {
            return true;
        }
        let resolved = match destination {
            SmsDestinationKey::PhoneNumber(number) => {
                self.hlr.get_subscriber_by_phone_number(number).await
            }
            SmsDestinationKey::Imsi(imsi) => {
                let Some(node) = self.serving_nodes.get(imsi) else {
                    return false;
                };
                self.hlr
                    .resolve_registered_imsi(imsi, &node.0)
                    .await
                    .map_err(|error| error.to_string())
            }
        };
        Self::mt_subscriber_admitted(resolved)
    }

    fn mt_subscriber_admitted(
        resolved: Result<Option<cdma_hlr::model::ResolvedSubscriber>, String>,
    ) -> bool {
        match resolved {
            Ok(Some(resolved)) => matches!(
                resolved.subscriber.status,
                cdma_hlr::model::SubscriberStatus::Active
                    | cdma_hlr::model::SubscriberStatus::Suspended
            ),
            Ok(None) => false,
            Err(error) => {
                warn!("MSC SMS: recipient admission lookup failed: {error}");
                false
            }
        }
    }

    async fn delivery_admitted(&self, identity: &MobileIdentity, node: &BaseStationId) -> bool {
        if self.access_mode == crate::admission::AccessMode::Open {
            return true;
        }
        let resolved = match identity {
            MobileIdentity::Imsi(imsi) => self
                .hlr
                .resolve_registered_imsi(imsi, &node.0)
                .await
                .map_err(|error| error.to_string()),
            MobileIdentity::Esn(esn) => self
                .hlr
                .resolve_by_hardware_identity(Some(*esn), None)
                .await
                .map_err(|error| error.to_string())
                .map(|resolved| {
                    resolved.filter(|resolved| {
                        resolved.binding.as_ref().is_some_and(|binding| {
                            binding.serving_bs_id == node.0
                                && binding.esn == Some(*esn)
                                && binding.imsi.as_ref().is_some_and(|imsi| {
                                    resolved
                                        .identities
                                        .iter()
                                        .any(|identity| identity.imsi.as_ref() == Some(imsi))
                                })
                        })
                    })
                }),
            MobileIdentity::Meid(_) | MobileIdentity::BroadcastAddress(_) => return false,
        };
        Self::mt_subscriber_admitted(resolved)
    }

    pub(crate) async fn send_sms(
        &mut self,
        req: SmsSendRequest,
    ) -> Result<Uuid, crate::management::ManagementError> {
        use crate::management::ManagementError;
        use cdma_rpc_error::ErrorReason;
        if !self.destination_admitted(&req.destination).await {
            warn!(
                "MSC SMS: submission to {} refused by closed access policy",
                req.destination
            );
            return Err(ManagementError::rejected(
                ErrorReason::AccessClosed,
                "Access is closed and the destination is not a provisioned subscriber",
            ));
        }
        let Some(submitter) = self.mo_submitter.as_ref() else {
            return Err(ManagementError::unavailable(
                ErrorReason::NotConfigured,
                "The MSC has no SMSC configured",
            )
            .with("feature", "smsc"));
        };
        let message = cdma_smsc::client::MtSubmission {
            options: req.options.as_deref().cloned(),
            message_idempotency_key: req.message_idempotency_key.clone(),
            originating_number: req.originating_number.clone(),
            destination: match &req.destination {
                SmsDestinationKey::PhoneNumber(number) => {
                    cdma_smsc::model::SmsDestination::PhoneNumber(number.clone())
                }
                SmsDestinationKey::Imsi(imsi) => {
                    cdma_smsc::model::SmsDestination::Imsi(imsi.clone())
                }
            },
            text: req.text.clone(),
            teleservice_id: req.teleservice_id,
            raw_user_data: req.raw_user_data.clone(),
            destination_subscriber_id: None,
            serving_node: req.serving_node.as_ref().map(|node| node.0.clone()),
        };
        submitter.submit_mt(message).await.map_err(|e| {
            warn!("MSC SMS: the SMSC would not take the message: {e}");
            ManagementError::rejected(
                ErrorReason::SmsRejected,
                format!("The SMSC did not take the message: {e}"),
            )
        })
    }

    /// Handles an ADDS Transfer from BS (MO SMS received on access channel).
    pub(crate) async fn handle_adds_transfer(
        &mut self,
        msg: &AddsTransferMessage,
        serving_node: &BaseStationId,
        a1: &dyn MscA1Endpoint,
    ) {
        if self
            .handle_transport_ack(
                &msg.mobile_identity_imsi,
                serving_node,
                &msg.adds_user_part,
                a1,
            )
            .await
        {
            return;
        }
        self.record_mo_sms(
            &msg.mobile_identity_imsi,
            msg.mobile_identity_esn.as_ref(),
            msg.mobile_identity_meid.as_ref(),
            Some(serving_node),
            &msg.adds_user_part,
        )
        .await;
    }

    /// Handles an ADDS Deliver from BS (MO SMS received on traffic channel).
    pub(crate) async fn handle_adds_deliver_mo(
        &mut self,
        msg: &AddsDeliverMessage,
        mobile_identity: &MobileIdentity,
        mobile_identity_esn: Option<&MobileIdentity>,
        mobile_identity_meid: Option<&MobileIdentity>,
        serving_node: &BaseStationId,
        a1: &dyn MscA1Endpoint,
    ) {
        if self
            .handle_transport_ack(mobile_identity, serving_node, &msg.adds_user_part, a1)
            .await
        {
            return;
        }
        self.record_mo_sms(
            mobile_identity,
            mobile_identity_esn,
            mobile_identity_meid,
            None,
            &msg.adds_user_part,
        )
        .await;
    }

    // Internal helpers

    fn alloc_tag(&mut self) -> u32 {
        let tag = self.next_tag;
        self.next_tag = (self.next_tag.wrapping_add(1) & 0x7fff_ffff).max(1);
        tag
    }

    async fn record_mo_sms(
        &mut self,
        mobile_identity_imsi: &MobileIdentity,
        mobile_identity_esn: Option<&MobileIdentity>,
        mobile_identity_meid: Option<&MobileIdentity>,
        serving_node: Option<&BaseStationId>,
        adds_user_part: &AddsUserPart,
    ) {
        if adds_user_part.burst_type != 0x03 {
            warn!(
                "MSC SMS: ADDS MO message burst_type=0x{:02X} (not SMS) — dropped",
                adds_user_part.burst_type
            );
            return;
        }

        let Some(decoded) = cdma_common::sms::decode_mo_sms(&adds_user_part.data) else {
            warn!("MSC SMS: failed to decode C.S0015-B MO SMS payload");
            return;
        };

        if !matches!(decoded.message_type, 2 | 5 | 6) {
            info!(
                "MSC SMS: ignoring unsupported MO bearer message type {}",
                decoded.message_type
            );
            return;
        }
        let imsi = match mobile_identity_imsi {
            MobileIdentity::Imsi(imsi) => imsi.as_str(),
            MobileIdentity::Esn(_) => {
                warn!("MSC SMS: ADDS Transfer with ESN-only identity, no IMSI");
                return;
            }
            MobileIdentity::Meid(_) | MobileIdentity::BroadcastAddress(_) => {
                warn!("MSC SMS: ADDS Transfer without an IMSI identity");
                return;
            }
        };
        let resolved = match mo_sms_lookup(
            imsi,
            mobile_identity_esn,
            mobile_identity_meid,
            serving_node,
        ) {
            Some(MoSmsLookup::Complete(identity_key)) => {
                match self.hlr.resolve_by_identity(&identity_key).await {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        warn!("MSC SMS: HLR identity lookup failed: {error}");
                        return;
                    }
                }
            }
            Some(MoSmsLookup::Registration(node)) => {
                match self.hlr.resolve_registered_imsi(imsi, &node.0).await {
                    Ok(resolved) => {
                        if let Some(subscriber) = &resolved {
                            info!(
                                "MSC SMS: resolved IMSI-only origin {imsi} on {} to subscriber {} ({}) using registration binding",
                                node.0,
                                subscriber.subscriber.subscriber_id,
                                subscriber.subscriber.phone_number
                            );
                        }
                        resolved
                    }
                    Err(error) => {
                        warn!(
                            "MSC SMS: registered IMSI lookup failed for {imsi} on {}: {error}",
                            node.0
                        );
                        return;
                    }
                }
            }
            None => None,
        };
        let Some(originating) = resolved.map(|resolved| resolved.subscriber) else {
            warn!("MSC SMS: no subscriber identity or matching registration for IMSI {imsi}");
            if self.access_mode == crate::admission::AccessMode::Open {
                self.record_mo_sms_unknown_originator(imsi, &decoded).await;
            }
            return;
        };

        if self.access_mode == crate::admission::AccessMode::Closed
            && originating.status != cdma_hlr::model::SubscriberStatus::Active
        {
            warn!(
                "MSC SMS: MO submission from subscriber {} refused by closed access policy",
                originating.subscriber_id
            );
            return;
        }

        self.submit_decoded_mo(
            originating.phone_number,
            Some(originating.subscriber_id),
            decoded,
        );
    }

    fn submit_decoded_mo(
        &self,
        originating_number: String,
        originating_subscriber_id: Option<Uuid>,
        decoded: cdma_common::sms::DecodedMoSms,
    ) {
        let Some(submitter) = self.mo_submitter.as_ref() else {
            warn!("MSC SMS: no SMSC to hand the message to — dropped");
            return;
        };
        let preserve_raw = !decoded
            .msg_encoding
            .is_some_and(|encoding| encoding.is_text())
            || decoded
                .header
                .as_ref()
                .is_some_and(|header| header.has_extended_content())
            || matches!(
                decoded.teleservice_id,
                cdma_common::sms::TELESERVICE_WAP | cdma_common::sms::TELESERVICE_CATPT
            );
        let message = cdma_smsc::client::MoSubmission {
            originating_number: originating_number.clone(),
            destination_number: decoded.destination_number.clone(),
            text: decoded.text.clone(),
            originating_subscriber_id,
            teleservice_id: Some(decoded.teleservice_id),
            raw_user_data: preserve_raw.then(|| {
                decoded
                    .bearer
                    .user_data
                    .as_ref()
                    .map(|data| data.chari.clone())
                    .unwrap_or_default()
            }),
            raw_bearer_data: decoded.raw_bearer_data.clone(),
            options: None,
            encoding: decoded.msg_encoding.map(|encoding| encoding.code()),
            concat: if preserve_raw {
                None
            } else {
                decoded
                    .header
                    .as_ref()
                    .and_then(|header| header.concat().ok().flatten())
            },
            header_ind: decoded.bearer.header_ind,
            bearer_message_type: decoded.message_type,
            fingerprint: MoSmsFingerprint {
                teleservice_id: decoded.teleservice_id,
                message_type: decoded.message_type,
                message_id: decoded.message_id,
            },
        };
        let submitter = Arc::clone(submitter);
        tokio::spawn(async move {
            match submitter.submit_mo(message).await {
                Ok((sms_id, accepted)) => info!(
                    "MSC SMS: handed {} -> {} to the SMSC as {sms_id} (new={accepted})",
                    originating_number, decoded.destination_number
                ),
                Err(e) => warn!("MSC SMS: the SMSC would not take the message: {e}"),
            }
        });
    }

    async fn record_mo_sms_unknown_originator(
        &self,
        originating_number: &str,
        decoded: &cdma_common::sms::DecodedMoSms,
    ) {
        self.submit_decoded_mo(originating_number.to_owned(), None, decoded.clone());
    }
}

fn mo_sms_identity_key(
    imsi: &str,
    esn: Option<&MobileIdentity>,
    meid: Option<&MobileIdentity>,
) -> Option<cdma_hlr::model::MobileIdentityKey> {
    let esn = match esn {
        Some(MobileIdentity::Esn(value)) => Some(*value),
        _ => None,
    };
    let meid = meid.and_then(crate::runtime::meid_hex);
    cdma_hlr::model::MobileIdentityKey::from_parts(Some(imsi), esn, meid.as_deref()).ok()
}

enum MoSmsLookup {
    Complete(cdma_hlr::model::MobileIdentityKey),
    Registration(BaseStationId),
}

fn mo_sms_lookup(
    imsi: &str,
    esn: Option<&MobileIdentity>,
    meid: Option<&MobileIdentity>,
    serving_node: Option<&BaseStationId>,
) -> Option<MoSmsLookup> {
    if let Some(identity) = mo_sms_identity_key(imsi, esn, meid) {
        return Some(MoSmsLookup::Complete(identity));
    }
    if esn.is_none() && meid.is_none() {
        return serving_node.cloned().map(MoSmsLookup::Registration);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdma_hlr::model::MobileIdentityKey;

    struct CapturedMo(tokio::sync::mpsc::Sender<cdma_smsc::client::MoSubmission>);

    #[async_trait::async_trait]
    impl cdma_smsc::client::MoSubmitter for CapturedMo {
        async fn submit_mo(
            &self,
            message: cdma_smsc::client::MoSubmission,
        ) -> Result<(Uuid, bool), String> {
            self.0
                .send(message)
                .await
                .map_err(|error| error.to_string())?;
            Ok((Uuid::new_v4(), true))
        }

        async fn submit_mt(&self, _: cdma_smsc::client::MtSubmission) -> Result<Uuid, String> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn mo_handoff_preserves_unicode_binary_and_extended_user_data() {
        use cdma_common::sms::{
            BearerData, EncodedUserData, MessageType, MsgEncoding, PointToPoint, SmsAddress,
            TELESERVICE_WAP, TELESERVICE_WEMT, TELESERVICE_WMT, TransportMessage,
            bearer::{Priority, ReplyOption},
            text::encode_text_with_header,
            udh::{HeaderElement, UserDataHeader},
        };
        let mut coordinator = MscSmsCoordinator::new(
            Arc::new(
                cdma_smsc::repository::GrpcSmscRepository::connect_lazy("http://127.0.0.1:1")
                    .unwrap(),
            ),
            Arc::new(
                cdma_hlr::repository::GrpcHlrRepository::connect_lazy("http://127.0.0.1:1")
                    .unwrap(),
            ),
            crate::admission::AccessMode::Open,
        );
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        coordinator.set_mo_submitter(Arc::new(CapturedMo(sender)));
        let text = "Zażółć 你好 😀";
        let header = UserDataHeader {
            elements: vec![HeaderElement {
                identifier: cdma_common::sms::udh::IEI_PORTS_16BIT,
                data: vec![0x0b, 0x84, 0x23, 0xf0],
            }],
        };
        for (teleservice, data, raw) in [
            (
                TELESERVICE_WMT,
                encode_text_with_header(MsgEncoding::Unicode, text, None).unwrap(),
                false,
            ),
            (
                TELESERVICE_WAP,
                EncodedUserData::octets(&[0, 1, 0, 0x0b, 0x84, 0, 0, 0xff]).unwrap(),
                true,
            ),
            (
                TELESERVICE_WEMT,
                encode_text_with_header(MsgEncoding::Unicode, text, Some(&header)).unwrap(),
                true,
            ),
        ] {
            let bearer = BearerData {
                message_type: Some(MessageType::Submit),
                message_id: 42,
                header_ind: teleservice == TELESERVICE_WEMT,
                user_data: Some(data.clone()),
                priority: Some(Priority::Urgent),
                reply_option: Some(ReplyOption {
                    delivery_ack: true,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let bytes = TransportMessage::PointToPoint(PointToPoint {
                teleservice_id: teleservice,
                destination: Some(SmsAddress::new("1001").unwrap()),
                bearer_data: Some(bearer.encode().unwrap()),
                ..Default::default()
            })
            .encode()
            .unwrap();
            let decoded = cdma_common::sms::decode_mo_sms(&bytes).unwrap();
            for subscriber in [None, Some(Uuid::new_v4())] {
                coordinator.submit_decoded_mo("1000".into(), subscriber, decoded.clone());
                let submitted = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(submitted.teleservice_id, Some(teleservice));
                assert_eq!(submitted.originating_subscriber_id, subscriber);
                assert_eq!(submitted.destination_number, "1001");
                assert_eq!(submitted.raw_bearer_data, bearer.encode().unwrap());
                assert_eq!(submitted.raw_user_data, raw.then(|| data.chari.clone()));
                if !raw {
                    assert_eq!(submitted.text, text);
                }
                assert!(submitted.concat.is_none());
                assert_eq!(submitted.header_ind, bearer.header_ind);
            }
        }
    }

    #[test]
    fn delivery_encodes_unicode_for_default_and_explicit_teleservices() {
        for teleservice_id in [
            None,
            Some(u32::from(cdma_common::sms::TELESERVICE_WMT)),
            Some(0x1005),
        ] {
            let command = cdma_smsc::proto::DeliveryCommand {
                originating_number: "1234".into(),
                text: "café 你好 😀".into(),
                teleservice_id,
                ..Default::default()
            };
            let bytes = encode_delivery_payload(&command, 42).unwrap();
            let decoded = cdma_common::sms::decode_mt_sms(&bytes).unwrap();
            assert_eq!(decoded.text, command.text);
            assert_eq!(decoded.message_id, 42);
        }
    }

    #[test]
    fn oversized_delivery_returns_an_encoding_error() {
        for raw_user_data in [None, Some(vec![0; 256])] {
            let command = cdma_smsc::proto::DeliveryCommand {
                originating_number: "1234".into(),
                text: "a".repeat(256),
                raw_user_data,
                ..Default::default()
            };
            assert!(matches!(
                encode_delivery_payload(&command, 1),
                Err(cdma_common::sms::SmsEncodeError::TooLong { .. })
            ));
        }
    }

    pub(super) struct BinarySmsEndpoint {
        pub(super) supports_adds_page: bool,
        pub(super) sent: std::sync::Mutex<Vec<cdma_ios::EncodedA1Message>>,
    }

    #[async_trait::async_trait]
    impl MscA1Endpoint for BinarySmsEndpoint {
        async fn recv(&self) -> Option<crate::base_station::A1Event> {
            None
        }
        async fn send(
            &self,
            message: cdma_ios::EncodedA1Message,
        ) -> Result<(), cdma_ios::A1TransportError> {
            self.sent.lock().unwrap().push(message);
            Ok(())
        }
        async fn send_to_node(
            &self,
            _: &BaseStationId,
            message: cdma_ios::EncodedA1Message,
        ) -> Result<(), cdma_ios::A1TransportError> {
            self.sent.lock().unwrap().push(message);
            Ok(())
        }
        fn bind_call(&self, _: crate::call_control::CallId, _: &BaseStationId) {}
        fn release_call(&self, _: crate::call_control::CallId) {}
        fn node_for_call(&self, _: crate::call_control::CallId) -> Option<BaseStationId> {
            None
        }
        fn is_attached(&self, _: &BaseStationId) -> bool {
            true
        }
        fn supports_binary_sms_adds_page(&self, _: &BaseStationId) -> bool {
            self.supports_adds_page
        }
        fn served_cell(
            &self,
            _: &BaseStationId,
            _: cdma_ios::CellId,
        ) -> Option<crate::base_station::ServedCell> {
            None
        }
        fn serving_imsi_prefix(&self, _: &BaseStationId) -> Option<(String, String)> {
            None
        }
    }

    #[tokio::test]
    async fn binary_sms_uses_the_enrolled_nodes_delivery_capability() {
        for supports_adds_page in [true, false] {
            let mut coordinator = MscSmsCoordinator::new(
                Arc::new(
                    cdma_smsc::repository::GrpcSmscRepository::connect_lazy("http://127.0.0.1:1")
                        .unwrap(),
                ),
                Arc::new(
                    cdma_hlr::repository::GrpcHlrRepository::connect_lazy("http://127.0.0.1:1")
                        .unwrap(),
                ),
                crate::admission::AccessMode::Open,
            );
            let endpoint = BinarySmsEndpoint {
                supports_adds_page,
                sent: Default::default(),
            };
            let command = cdma_smsc::proto::DeliveryCommand {
                sms_id: Uuid::new_v4().to_string(),
                attempt_id: Uuid::new_v4().to_string(),
                target: Some(cdma_smsc::proto::DeliveryTarget {
                    identity: Some(cdma_smsc::proto::delivery_target::Identity::Imsi(
                        "310006054426442".into(),
                    )),
                    serving_node: Some("serving-node".into()),
                }),
                originating_number: "2025550167".into(),
                text: String::new(),
                teleservice_id: Some(u32::from(cdma_common::sms::TELESERVICE_WAP)),
                raw_user_data: Some(vec![0, 1, 2, 3]),
                ..Default::default()
            };
            let expected_payload = encode_delivery_payload(&command, 1).unwrap();
            coordinator.deliver_from_smsc(command, &endpoint).await;
            let sent = endpoint.sent.lock().unwrap();
            let traffic = coordinator.take_traffic_deliveries();
            assert_eq!(sent.len(), usize::from(supports_adds_page));
            assert_eq!(traffic.len(), usize::from(!supports_adds_page));
            let payload = if supports_adds_page {
                assert_eq!(sent[0].message_type(), cdma_ios::MessageType::AddsPage);
                sent[0].decode().unwrap().payload
            } else {
                traffic[0].adds_page.clone()
            };
            let page = AddsPageMessage::decode(&payload).unwrap();
            assert_eq!(page.adds_user_part.data, expected_payload);
            assert_eq!(
                page.mobile_identity,
                MobileIdentity::Imsi("310006054426442".into())
            );
        }
    }

    #[test]
    fn mo_sms_identity_accepts_meid_without_esn() {
        let meid = MobileIdentity::Meid([0xa0, 0x00, 0x00, 0x2c, 0xc8, 0x1a, 0x35]);
        assert_eq!(
            mo_sms_identity_key("310005551239876", None, Some(&meid)),
            Some(MobileIdentityKey::ImsiMeid {
                imsi: "310005551239876".into(),
                meid: "a000002cc81a35".into(),
            })
        );
    }

    #[test]
    fn mo_sms_identity_requires_hardware_identity() {
        assert!(mo_sms_identity_key("310005551239876", None, None).is_none());
    }
    #[test]
    fn imsi_only_sms_uses_serving_registration() {
        let node = BaseStationId("femto-fcs-1".into());
        assert!(
            matches!(mo_sms_lookup("310005551239876", None, None, Some(&node)), Some(MoSmsLookup::Registration(found)) if found == node)
        );
        assert!(mo_sms_lookup("310005551239876", None, None, None).is_none());
    }

    #[test]
    fn supplied_hardware_identity_never_uses_registration_fallback() {
        let node = BaseStationId("femto-fcs-1".into());
        let esn = MobileIdentity::Esn(0x80b6_6bd7);
        assert!(matches!(
            mo_sms_lookup("310005551239876", Some(&esn), None, Some(&node)),
            Some(MoSmsLookup::Complete(MobileIdentityKey::ImsiEsn {
                esn: 0x80b6_6bd7,
                ..
            }))
        ));
        assert!(mo_sms_lookup("310005551239876", None, Some(&esn), Some(&node)).is_none());
    }
}
