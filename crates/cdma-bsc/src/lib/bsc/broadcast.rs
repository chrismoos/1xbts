//! SMS broadcast from an A1 ADDS Page with a Broadcast Address identity
//! (A.S0014-D §2.6.1.1, §3.6.1) to the Paging Channel of each selected cell.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use cdma_abis::control::CorrelationId;
use cdma_abis::control::typed::{
    AirInterfaceMessagePayload, MobileIdentity as AbisMobileIdentity, PchMessageTransferMessage,
};
use cdma_common::consts::BURST_TYPE_SMS;
use cdma_common::events::AccessCellId;
use cdma_common::lac::message_types::{MessageId, WireChannel};
use cdma_common::lac::paging_messages::ForwardDataBurstMessage;
use log::{info, warn};

use super::core::{Bsc, next_pch_correlation_id};
use super::mobiles::MsState;

/// A.S0014-D Table 4.2.16-2: Equipment failure.
const A1_CAUSE_EQUIPMENT_FAILURE: u8 = 0x20;
/// A.S0014-D Table 4.2.16-2: No radio resource available.
const A1_CAUSE_NO_RADIO_RESOURCE: u8 = 0x21;
/// NUM_FIELDS is 8 bits (C.S0005-E §3.7.2.3.2.9).
const MAX_BURST_FIELDS: usize = u8::MAX as usize;
/// A broadcast is one Data Burst: MSG_NUMBER = NUM_MSGS = 1 (C.S0015-B §2.4.2.2).
const SINGLE_SEGMENT: u8 = 1;
/// An identical ADDS Page inside this window is a T3113 retransmission from
/// the MSC. It is acknowledged again and not sent to the cells a second time.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(2);
/// A broadcast on a traffic channel is sent without ACK_REQ (C.S0015-B §2.4.2.2).
const BROADCAST_ACK_REQ: bool = false;

#[derive(Default)]
pub(crate) struct BroadcastService {
    recent: HashMap<([u8; 5], u64), Instant>,
    correlations: HashMap<u32, AccessCellId>,
}

impl BroadcastService {
    fn is_retransmission(&mut self, bc_addr: [u8; 5], payload: &[u8], now: Instant) -> bool {
        self.recent
            .retain(|_, seen| now.saturating_duration_since(*seen) < DUPLICATE_WINDOW);
        let mut hasher = DefaultHasher::new();
        payload.hash(&mut hasher);
        let key = (bc_addr, hasher.finish());
        if self.recent.contains_key(&key) {
            return true;
        }
        self.recent.insert(key, now);
        false
    }

    /// The cell a broadcast PCH transfer went to, removed once its Ack arrives.
    pub(crate) fn take_correlation(&mut self, correlation_id: u32) -> Option<AccessCellId> {
        self.correlations.remove(&correlation_id)
    }
}

impl Bsc {
    pub(crate) fn handle_broadcast_page(
        &mut self,
        msg: cdma_ios::AddsPageMessage,
        address: cdma_ios::BroadcastAddress,
    ) {
        let tag = msg.tag.map(|t| t.0);
        let Ok(bc_addr) = address.bc_addr() else {
            warn!("BSC: ADDS Page broadcast address {address:?} does not encode, dropped");
            return;
        };
        let cause = self.dispatch_broadcast(&msg, address, bc_addr);
        if let Some(tag) = tag {
            self.send_broadcast_page_ack(address, tag, cause);
        }
    }

    fn dispatch_broadcast(
        &mut self,
        msg: &cdma_ios::AddsPageMessage,
        address: cdma_ios::BroadcastAddress,
        bc_addr: [u8; 5],
    ) -> Option<u8> {
        let payload = &msg.adds_user_part.data;
        if msg.adds_user_part.burst_type != BURST_TYPE_SMS
            || payload.is_empty()
            || payload.len() > MAX_BURST_FIELDS
        {
            warn!(
                "BSC: broadcast ADDS Page refused burst_type={} payload_octets={}",
                msg.adds_user_part.burst_type,
                payload.len()
            );
            return Some(A1_CAUSE_EQUIPMENT_FAILURE);
        }
        if self
            .broadcast
            .is_retransmission(bc_addr, payload, Instant::now())
        {
            info!("BSC: broadcast {address:?} repeated inside the duplicate window, acknowledged");
            return None;
        }
        let Some(aim) = broadcast_air_interface_message(payload) else {
            return Some(A1_CAUSE_EQUIPMENT_FAILURE);
        };
        let cells = self.broadcast_cells(msg.cell_identifier_list.as_ref());
        let cell_ids: Vec<AccessCellId> = cells.iter().map(|(cell, _)| *cell).collect();
        let identity =
            AbisMobileIdentity::BroadcastAddress(super::paging::abis_broadcast_address(&bc_addr));
        let mut sent = 0usize;
        for (cell, client) in cells {
            let correlation_id = next_pch_correlation_id();
            let pch = PchMessageTransferMessage {
                correlation_id: Some(CorrelationId(correlation_id)),
                mobile_identities: vec![identity.clone()],
                cell_identifier_list: None,
                air_interface_message: Some(aim.clone()),
                layer2_ack_request_results: None,
                abis_ack_notify: None,
            };
            match client.send_pch_message(pch) {
                Ok(()) => {
                    self.broadcast.correlations.insert(correlation_id, cell);
                    sent += 1;
                }
                Err(e) => warn!("BSC: broadcast PCH transfer to cell {cell} failed: {e}"),
            }
        }
        let on_traffic = self.send_broadcast_on_traffic(&cell_ids, payload);
        info!(
            "BSC: broadcast {address:?} sent to {sent} cell(s) and {on_traffic} mobile(s) on a traffic channel, {} payload octets",
            payload.len()
        );
        (sent == 0).then_some(A1_CAUSE_NO_RADIO_RESOURCE)
    }

    /// Sends the broadcast as a Data Burst on the traffic channel of every
    /// mobile in a call on one of `cells`, which does not monitor the Paging
    /// Channel (C.S0015-B §2.4.2.2). Returns how many mobiles it went to.
    fn send_broadcast_on_traffic(&mut self, cells: &[AccessCellId], payload: &[u8]) -> usize {
        let targets: Vec<(AccessCellId, u8)> = self
            .mobiles
            .iter()
            .filter(|ms| ms.state == MsState::TrafficActive)
            .filter_map(|ms| Some((ms.serving_cell?, ms.current_traffic_walsh()?)))
            .filter(|(cell, _)| cells.contains(cell))
            .collect();
        let mut sent = 0usize;
        for (cell, walsh_code) in targets {
            let data_burst = broadcast_data_burst(payload);
            let sdu = data_burst.to_sdu();
            match self.send_traffic_signaling(
                cell,
                walsh_code,
                sdu,
                MessageId::DataBurst,
                0,
                BROADCAST_ACK_REQ,
                None,
                None,
                None,
                Some(data_burst),
                None,
            ) {
                Ok(_) => sent += 1,
                Err(e) => warn!(
                    "BSC: broadcast Data Burst to traffic walsh={walsh_code} on cell {cell} failed: {e}"
                ),
            }
        }
        sent
    }

    /// In-service cells, limited to the Cell Identifier List when the ADDS
    /// Page has one (A.S0014-D §3.6.1).
    fn broadcast_cells(
        &self,
        list: Option<&cdma_ios::CellIdentifierList>,
    ) -> Vec<(
        AccessCellId,
        std::sync::Arc<dyn crate::abis_edge::BtsControlClient>,
    )> {
        self.config
            .bts
            .in_service()
            .into_iter()
            .filter(|entry| match list {
                Some(cdma_ios::CellIdentifierList::Cells(cells)) => {
                    let cell = entry.cell();
                    cells
                        .iter()
                        .any(|c| c.cell == cell.cell && c.sector == cell.sector)
                }
                Some(cdma_ios::CellIdentifierList::LocationAreas(_)) | None => true,
            })
            .filter_map(|entry| entry.control().map(|client| (entry.cell(), client)))
            .collect()
    }

    fn send_broadcast_page_ack(
        &self,
        address: cdma_ios::BroadcastAddress,
        tag: u32,
        cause: Option<u8>,
    ) {
        let client = self.a1.msc_client.clone();
        tokio::spawn(async move {
            let ack = cdma_ios::AddsPageAckMessage {
                mobile_identity: cdma_ios::MobileIdentity::BroadcastAddress(address),
                tag: Some(cdma_ios::Tag(tag)),
                mobile_identity_esn: None,
                cause: cause.map(cdma_ios::Cause),
            };
            match ack.encode() {
                Ok(payload) => {
                    let msg = cdma_ios::EncodedA1Message::from_message(&cdma_ios::Message::new(
                        cdma_ios::MessageType::AddsPageAck,
                        payload,
                    ));
                    if let Err(e) = client.send_a1(msg).await {
                        warn!("BSC: failed to send broadcast ADDS Page Ack to MSC: {e}");
                    }
                }
                Err(e) => warn!("BSC: failed to encode broadcast ADDS Page Ack: {e}"),
            }
        });
    }
}

fn broadcast_data_burst(payload: &[u8]) -> ForwardDataBurstMessage {
    ForwardDataBurstMessage {
        msg_number: SINGLE_SEGMENT,
        burst_type: BURST_TYPE_SMS,
        num_msgs: SINGLE_SEGMENT,
        fields: payload.to_vec(),
    }
}

fn broadcast_air_interface_message(payload: &[u8]) -> Option<AirInterfaceMessagePayload> {
    let sdu = broadcast_data_burst(payload).to_sdu();
    let wire_type = MessageId::DataBurst.wire_type(WireChannel::ForwardCommon)?;
    match AirInterfaceMessagePayload::new(wire_type, sdu.to_packed_bytes()) {
        Ok(aim) => Some(aim),
        Err(e) => {
            warn!("BSC: broadcast Air Interface Message did not build: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_page_inside_the_window_is_a_retransmission() {
        let mut service = BroadcastService::default();
        let now = Instant::now();
        let bc_addr = [0xC5, 0x00, 0x10, 0x01, 0x01];
        assert!(!service.is_retransmission(bc_addr, b"one", now));
        assert!(service.is_retransmission(bc_addr, b"one", now + Duration::from_secs(1)));
        assert!(!service.is_retransmission(bc_addr, b"two", now + Duration::from_secs(1)));
        assert!(!service.is_retransmission(bc_addr, b"one", now + Duration::from_secs(3)));
    }
}
