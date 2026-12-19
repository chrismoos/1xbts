use super::*;
use crate::call_control::CallId;
use cdma_common::sms::{PointToPoint, SmsAddress, TransportMessage};

fn transport_messages(
    command: &cdma_smsc::proto::DeliveryCommand,
    message_id: u16,
) -> Result<VecDeque<Vec<u8>>, cdma_common::error::Error> {
    if command.segments.is_empty() {
        return Ok(VecDeque::from([encode_delivery_payload(
            command, message_id,
        )?]));
    }
    command
        .segments
        .iter()
        .map(|segment| {
            let teleservice_id = u16::try_from(segment.teleservice_id)?;
            cdma_common::sms::BearerData::decode(&segment.bearer_data)?;
            Ok(TransportMessage::PointToPoint(PointToPoint {
                teleservice_id,
                originating: Some(SmsAddress::new(&command.originating_number)?),
                bearer_data: Some(segment.bearer_data.clone()),
                ..Default::default()
            })
            .encode()?)
        })
        .collect()
}
fn identity(command: &cdma_smsc::proto::DeliveryCommand) -> Option<MobileIdentity> {
    match command.target.as_ref()?.identity.as_ref()? {
        cdma_smsc::proto::delivery_target::Identity::Imsi(imsi) => {
            Some(MobileIdentity::Imsi(imsi.clone()))
        }
        cdma_smsc::proto::delivery_target::Identity::Esn(esn) => {
            u32::try_from(*esn).ok().map(MobileIdentity::Esn)
        }
    }
}
impl MscSmsCoordinator {
    pub(crate) async fn deliver_from_smsc(
        &mut self,
        command: cdma_smsc::proto::DeliveryCommand,
        a1: &dyn MscA1Endpoint,
    ) {
        let (Ok(sms_id), Ok(attempt_id)) = (
            Uuid::parse_str(&command.sms_id),
            Uuid::parse_str(&command.attempt_id),
        ) else {
            warn!("MSC SMS: delivery has an invalid submission or attempt ID");
            return;
        };
        let Some(mobile_identity) = identity(&command) else {
            self.report(
                sms_id,
                attempt_id,
                OutcomeResult::Failed,
                Some("no valid target identity".into()),
            )
            .await;
            return;
        };
        let supplied = command
            .target
            .as_ref()
            .and_then(|target| target.serving_node.as_deref());
        let Some(node) = self
            .delivery_node(&mobile_identity, supplied)
            .filter(|node| a1.is_attached(node))
        else {
            self.report(
                sms_id,
                attempt_id,
                OutcomeResult::NotReachable,
                Some("no attached serving node".into()),
            )
            .await;
            return;
        };
        if !self.delivery_admitted(&mobile_identity, &node).await {
            self.report(
                sms_id,
                attempt_id,
                OutcomeResult::Failed,
                Some("recipient access denied".into()),
            )
            .await;
            return;
        }
        let message_id = self.alloc_tag() as u16;
        let mut remaining = match transport_messages(&command, message_id) {
            Ok(messages) => messages,
            Err(error) => {
                self.report(
                    sms_id,
                    attempt_id,
                    OutcomeResult::Failed,
                    Some(error.to_string()),
                )
                .await;
                return;
            }
        };
        let Some(first) = remaining.pop_front() else {
            self.report(
                sms_id,
                attempt_id,
                OutcomeResult::Failed,
                Some("delivery has no segments".into()),
            )
            .await;
            return;
        };
        let ack_timeout = Duration::from_secs(command.transport_ack_timeout_secs.max(1));
        let correlation = SmsCorrelation {
            encoding: None,
            rejected_encoding: None,
            sms_id,
            attempt_id,
            sent_at: Instant::now(),
            mobile_identity: mobile_identity.clone(),
            node: node.clone(),
            remaining,
            delivered: 0,
            traffic_call: None,
            request_transport_ack: command.request_transport_ack,
            reply_seq: None,
            link_acked: false,
            transport_ack_timeout: ack_timeout,
        };
        let binary = command.raw_user_data.is_some()
            || command.segments.iter().any(|segment| {
                segment.teleservice_id == u32::from(cdma_common::sms::TELESERVICE_WAP)
            });
        let threshold = if command.traffic_channel_min_segments == 0 {
            u32::MAX
        } else {
            command.traffic_channel_min_segments
        };
        let traffic = (binary && !a1.supports_binary_sms_adds_page(&node))
            || command.segments.len() >= threshold as usize;
        if traffic {
            let tag = self.alloc_tag();
            let page = AddsPageMessage {
                mobile_identity: mobile_identity.clone(),
                adds_user_part: AddsUserPart {
                    burst_type: cdma_common::consts::BURST_TYPE_SMS,
                    data: first,
                },
                tag: Some(Tag(tag)),
                cell_identifier_list: None,
                slot_cycle_index: None,
            };
            match page.encode() {
                Ok(adds_page) => self.traffic_deliveries.push(SmsTrafficDelivery {
                    sms_id,
                    attempt_id,
                    mobile_identity,
                    serving_node: node,
                    adds_page,
                    remaining: correlation.remaining,
                    request_transport_ack: correlation.request_transport_ack,
                    transport_ack_timeout: ack_timeout,
                }),
                Err(error) => {
                    self.report(
                        sms_id,
                        attempt_id,
                        OutcomeResult::Failed,
                        Some(error.to_string()),
                    )
                    .await
                }
            }
        } else {
            self.send_segment(correlation, first, a1).await;
        }
    }
    pub(crate) fn take_traffic_deliveries(&mut self) -> Vec<SmsTrafficDelivery> {
        std::mem::take(&mut self.traffic_deliveries)
    }
    pub(crate) fn take_completed_sms_calls(&mut self) -> Vec<CallId> {
        std::mem::take(&mut self.completed_sms_calls)
    }
    pub(crate) async fn activate_traffic_delivery(
        &mut self,
        delivery: SmsTrafficDelivery,
        call: CallId,
        a1: &dyn MscA1Endpoint,
    ) {
        let first = match AddsPageMessage::decode(&delivery.adds_page) {
            Ok(page) => page.adds_user_part.data,
            Err(error) => {
                self.report(
                    delivery.sms_id,
                    delivery.attempt_id,
                    OutcomeResult::Failed,
                    Some(error.to_string()),
                )
                .await;
                self.completed_sms_calls.push(call);
                return;
            }
        };
        let correlation = SmsCorrelation {
            encoding: None,
            rejected_encoding: None,
            sms_id: delivery.sms_id,
            attempt_id: delivery.attempt_id,
            sent_at: Instant::now(),
            mobile_identity: delivery.mobile_identity,
            node: delivery.serving_node,
            remaining: delivery.remaining,
            delivered: 0,
            traffic_call: Some(call),
            request_transport_ack: delivery.request_transport_ack,
            reply_seq: None,
            link_acked: false,
            transport_ack_timeout: delivery.transport_ack_timeout,
        };
        self.send_segment(correlation, first, a1).await;
    }
    async fn send_segment(
        &mut self,
        mut correlation: SmsCorrelation,
        mut payload: Vec<u8>,
        a1: &dyn MscA1Endpoint,
    ) {
        correlation.encoding = TransportMessage::decode(&payload)
            .ok()
            .and_then(|message| match message {
                TransportMessage::PointToPoint(message) => message.bearer_data,
                _ => None,
            })
            .and_then(|bytes| cdma_common::sms::BearerData::decode(&bytes).ok())
            .and_then(|bearer| bearer.user_data.map(|data| data.encoding.code()));
        let tag = self.alloc_tag();
        if correlation.request_transport_ack {
            let seq = (0..64u8).find(|seq| {
                !self.pending.values().any(|pending| {
                    pending.node == correlation.node
                        && pending.mobile_identity == correlation.mobile_identity
                        && pending.reply_seq == Some(*seq)
                })
            });
            let Some(seq) = seq else {
                self.finish_correlation(
                    correlation,
                    OutcomeResult::NotReachable,
                    Some("all SMS transport reply sequences are in use".into()),
                )
                .await;
                return;
            };
            let message = TransportMessage::decode(&payload).and_then(|message| match message {
                TransportMessage::PointToPoint(mut message) => {
                    message.bearer_reply_seq = Some(seq);
                    TransportMessage::PointToPoint(message).encode()
                }
                _ => Err(cdma_common::sms::SmsCodecError::InvalidField {
                    field: "MT transport type",
                    value: 0,
                }),
            });
            match message {
                Ok(bytes) => payload = bytes,
                Err(error) => {
                    self.finish_correlation(
                        correlation,
                        OutcomeResult::Failed,
                        Some(error.to_string()),
                    )
                    .await;
                    return;
                }
            }
            correlation.reply_seq = Some(seq);
        }
        let page = AddsPageMessage {
            mobile_identity: correlation.mobile_identity.clone(),
            adds_user_part: AddsUserPart {
                burst_type: cdma_common::consts::BURST_TYPE_SMS,
                data: payload,
            },
            tag: Some(Tag(tag)),
            cell_identifier_list: None,
            slot_cycle_index: None,
        };
        let payload = match page.encode() {
            Ok(payload) => payload,
            Err(error) => {
                self.finish_correlation(
                    correlation,
                    OutcomeResult::Failed,
                    Some(error.to_string()),
                )
                .await;
                return;
            }
        };
        let message = cdma_ios::EncodedA1Message::from_message_for_call(
            &cdma_ios::Message::new(cdma_ios::MessageType::AddsPage, payload),
            correlation.traffic_call.map(|call| call.0),
        );
        if let Err(error) = a1.send_to_node(&correlation.node, message).await {
            self.finish_correlation(
                correlation,
                OutcomeResult::NotReachable,
                Some(error.to_string()),
            )
            .await;
            return;
        }
        correlation.sent_at = Instant::now();
        correlation.link_acked = false;
        self.pending.insert(tag, correlation);
    }
    async fn finish_correlation(
        &mut self,
        correlation: SmsCorrelation,
        result: OutcomeResult,
        detail: Option<String>,
    ) {
        if let Some(call) = correlation.traffic_call {
            self.completed_sms_calls.push(call);
        }
        self.report_progress(
            correlation.sms_id,
            correlation.attempt_id,
            result,
            detail,
            correlation.delivered,
            correlation.rejected_encoding,
        )
        .await;
    }
    async fn segment_delivered(&mut self, mut correlation: SmsCorrelation, a1: &dyn MscA1Endpoint) {
        correlation.delivered += 1;
        if let Some(next) = correlation.remaining.pop_front() {
            self.report_progress(
                correlation.sms_id,
                correlation.attempt_id,
                OutcomeResult::SegmentDelivered,
                None,
                correlation.delivered,
                None,
            )
            .await;
            self.send_segment(correlation, next, a1).await;
        } else {
            self.finish_correlation(correlation, OutcomeResult::Delivered, None)
                .await;
        }
    }
    async fn link_ack(
        &mut self,
        tag: Option<Tag>,
        cause: Option<cdma_ios::Cause>,
        a1: &dyn MscA1Endpoint,
    ) {
        let Some(tag) = tag else {
            return;
        };
        let Some(mut correlation) = self.pending.remove(&tag.0) else {
            return;
        };
        if let Some(cause) = cause {
            self.finish_correlation(
                correlation,
                OutcomeResult::NotReachable,
                Some(format!("ADDS acknowledgment cause=0x{:02X}", cause.0)),
            )
            .await;
            return;
        }
        if correlation.request_transport_ack {
            if !correlation.link_acked {
                correlation.sent_at = Instant::now();
            }
            correlation.link_acked = true;
            self.pending.insert(tag.0, correlation);
        } else {
            self.segment_delivered(correlation, a1).await;
        }
    }
    pub(crate) async fn handle_adds_page_ack(
        &mut self,
        msg: &AddsPageAckMessage,
        a1: &dyn MscA1Endpoint,
    ) {
        self.link_ack(msg.tag, msg.cause, a1).await;
    }
    pub(crate) async fn handle_adds_deliver_ack(
        &mut self,
        msg: &AddsDeliverAckMessage,
        a1: &dyn MscA1Endpoint,
    ) {
        self.link_ack(msg.tag, msg.cause, a1).await;
    }
    pub(crate) async fn handle_transport_ack(
        &mut self,
        identity: &MobileIdentity,
        node: &BaseStationId,
        part: &AddsUserPart,
        a1: &dyn MscA1Endpoint,
    ) -> bool {
        if part.burst_type != cdma_common::consts::BURST_TYPE_SMS {
            return false;
        }
        let Ok(TransportMessage::Acknowledge {
            reply_seq,
            error_class,
            cause_code,
            ..
        }) = TransportMessage::decode(&part.data)
        else {
            return false;
        };
        let tag = self
            .pending
            .iter()
            .find(|(_, pending)| {
                pending.node == *node
                    && pending.mobile_identity == *identity
                    && pending.reply_seq == Some(reply_seq)
            })
            .map(|(tag, _)| *tag);
        if let Some(tag) = tag
            && let Some(mut correlation) = self.pending.remove(&tag)
        {
            if error_class == 0 {
                self.segment_delivered(correlation, a1).await;
            } else {
                if error_class == 3 {
                    correlation.rejected_encoding = correlation.encoding;
                }
                self.finish_correlation(
                    correlation,
                    if error_class == 3 {
                        OutcomeResult::Failed
                    } else {
                        OutcomeResult::NotReachable
                    },
                    Some(format!(
                        "SMS transport acknowledgment class={error_class} cause={cause_code:?}"
                    )),
                )
                .await;
            }
        }
        true
    }
    pub(crate) async fn expire_pending(&mut self, timeout: Duration) {
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, pending)| {
                pending.sent_at.elapsed()
                    > if pending.link_acked && pending.request_transport_ack {
                        pending.transport_ack_timeout
                    } else {
                        timeout
                    }
            })
            .map(|(tag, _)| *tag)
            .collect();
        for tag in expired {
            if let Some(correlation) = self.pending.remove(&tag) {
                self.finish_correlation(
                    correlation,
                    OutcomeResult::NotReachable,
                    Some("delivery acknowledgment timeout".into()),
                )
                .await;
            }
        }
    }
}
