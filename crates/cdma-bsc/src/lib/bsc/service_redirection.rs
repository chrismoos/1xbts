use std::time::{Duration, Instant};

use cdma_common::lac::message_types::MessageId;
use cdma_common::lac::paging_messages::{
    MsAddress, PagingChannelMessage, ServiceRedirectionMessage,
};
use log::{info, warn};

use super::core::Bsc;
use super::mobiles::{MsState, RegistrationStatus};
use crate::addressing::format_ms_address;

/// How long a Service Redirection Message waits for the mobile's Layer 2 ack.
const PENDING_LIFETIME: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub(crate) struct PendingServiceRedirection {
    pub addr: MsAddress,
    pub sent_at: Instant,
}

impl Bsc {
    /// Delivers an A1 Service Redirection as a Service Redirection Message on
    /// the paging channel (A.S0014-D 3.8.1, C.S0005-E 3.7.2.3.2.16). The
    /// pending registration or origination of the connection ends here.
    pub(crate) fn handle_a1_service_redirection(
        &mut self,
        call_id: Option<u64>,
        msg: cdma_ios::ServiceRedirectionMessage,
    ) {
        let cdma_ios::MobileIdentity::Imsi(imsi) = &msg.mobile_identity else {
            warn!("BSC: Service Redirection with a non-IMSI identity dropped");
            return;
        };
        let registration = call_id.and_then(|id| self.a1.take_pending_registration(id));
        let origination = if registration.is_none() {
            call_id.and_then(|id| self.a1.pop_pending_assignment(id))
        } else {
            None
        };
        if let Some(pending) = &origination
            && let super::a1::PendingA1AssignmentKind::Voice { session_id, .. } = pending.kind
        {
            self.voice
                .retain_sessions(|session| session.id != session_id);
        }
        let located = match (registration, origination) {
            (Some(pending), _) => Some((pending.fwd_address, pending.cell)),
            (None, Some(pending)) => {
                let cell = self.serving_cell(&pending.fwd_address);
                Some((pending.fwd_address, cell))
            }
            (None, None) => self.mobiles.get_by_imsi(imsi).map(|ms| {
                let addr = ms.fwd_address.clone();
                (addr, ms.serving_cell)
            }),
        };
        let Some((addr, cell)) = located else {
            warn!("BSC: Service Redirection for unknown IMSI {imsi} dropped");
            return;
        };
        if self
            .mobiles
            .get(&addr)
            .is_some_and(|ms| ms.state == MsState::TrafficActive)
        {
            warn!(
                "BSC: Service Redirection for IMSI {imsi} not sent because the mobile is on a traffic channel"
            );
            return;
        }
        let srdm = ServiceRedirectionMessage {
            return_if_fail: msg.info.return_if_fail,
            delete_tmsi: false,
            redirect_type: msg.info.ndss,
            record_type: msg.redirection_record.record_type,
            record: msg.redirection_record.record.clone(),
        };
        let record = match srdm.redirection_record() {
            Ok(record) => record,
            Err(error) => {
                warn!("BSC: Service Redirection for IMSI {imsi} has an invalid record: {error}");
                return;
            }
        };
        let sdu = srdm.to_sdu();
        let correlation_id = match self.access_tx.send_directed_fpch(
            cell,
            &addr,
            MessageId::ServiceRedirection,
            PagingChannelMessage::ServiceRedirection(srdm),
            sdu,
            true,
        ) {
            Ok(id) => id,
            Err(error) => {
                warn!("BSC: failed to send Service Redirection to IMSI {imsi}: {error}");
                return;
            }
        };
        info!(
            "BSC: redirected {} to {:?} correlation_id={correlation_id}",
            format_ms_address(&addr),
            record
        );
        self.mobiles.update(&addr, |mobile| {
            mobile.registration_status = RegistrationStatus::Redirected;
        });
        self.publish_mobiles();
        self.pending_service_redirections.insert(
            correlation_id,
            PendingServiceRedirection {
                addr,
                sent_at: Instant::now(),
            },
        );
    }

    /// Completes a pending redirection from the BTS ack. A redirected mobile
    /// sends no layer 3 response, so the Layer 2 ack is the only confirmation
    /// that it is leaving. Returns false when the correlation id is not a
    /// Service Redirection.
    pub(crate) fn complete_service_redirection(
        &mut self,
        correlation_id: u32,
        l2_termination: Option<bool>,
        cause: Option<u8>,
    ) -> bool {
        // Wait for the second BTS ack, the first one just confirms the message is queued.
        if l2_termination.is_none() && cause.is_none() {
            return self
                .pending_service_redirections
                .contains_key(&correlation_id);
        }
        let Some(pending) = self.pending_service_redirections.remove(&correlation_id) else {
            return false;
        };
        if l2_termination != Some(true) {
            warn!(
                "BSC: Service Redirection to {} was not acknowledged cause={cause:?}",
                format_ms_address(&pending.addr)
            );
            return true;
        }
        info!(
            "BSC: {} acknowledged its redirection and left the system",
            format_ms_address(&pending.addr)
        );
        self.mobiles.remove(&pending.addr);
        self.publish_mobiles();
        true
    }

    pub(crate) fn expire_service_redirections(&mut self, now: Instant) {
        self.pending_service_redirections
            .retain(|_, pending| now.duration_since(pending.sent_at) < PENDING_LIFETIME);
    }
}
