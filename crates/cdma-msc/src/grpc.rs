//! MSC management gRPC server and client.
//!
//! The MSC hosts its own management gRPC endpoint so that `initiate_call`,
//! `list_calls`, and `send_sms` no longer proxy through the BSC.

use tonic::{Request, Response, Status};

use crate::management::{InitiateCallRequest, MSC, ManagementError};

pub mod bsc {
    pub mod v1 {
        tonic::include_proto!("bsc.v1");
    }
}

pub mod events {
    pub mod v1 {
        tonic::include_proto!("events.v1");
    }
}

// Backwards-compatible alias used by `crate::otasp::*` modules.
pub use events as events_proto;

pub mod base_station {
    pub mod v1 {
        tonic::include_proto!("base_station.v1");
    }
}

pub mod msc_management {
    pub mod v1 {
        tonic::include_proto!("msc_management.v1");
    }
}

pub mod voice_gateway {
    pub mod v1 {
        tonic::include_proto!("voice_gateway.v1");
    }
}

pub mod an {
    pub mod v1 {
        tonic::include_proto!("an.v1");
    }
}

pub mod packet {
    pub mod v1 {
        tonic::include_proto!("packet.v1");
    }
}

pub mod bts_management {
    pub mod v1 {
        tonic::include_proto!("bts_management.v1");
    }
}

pub mod bsc_management {
    pub mod v1 {
        tonic::include_proto!("bsc_management.v1");
    }
}

pub mod pcf_management {
    pub mod v1 {
        tonic::include_proto!("pcf_management.v1");
    }
}

pub mod pcf {
    pub mod v1 {
        tonic::include_proto!("pcf.v1");
    }
}

pub mod pdsn_management {
    pub mod v1 {
        tonic::include_proto!("pdsn_management.v1");
    }
}

pub mod management {
    pub mod v1 {
        tonic::include_proto!("management.v1");
    }
}

// The single network management interface. Its implementation lives in
// `crate::mgmt_proxy`.
pub mod mgmt {
    pub mod v1 {
        tonic::include_proto!("mgmt.v1");
    }
}

use bsc::v1 as proto;
use msc_management::v1 as mgmt_proto;
use msc_management::v1::msc_management_service_server::MscManagementService;
use msc_management::v1::{CallInfo, CallList};

/// MSC-side gRPC management service backed by a channel into the MSC runtime.
pub struct MscManagementServiceImpl {
    mgmt_tx: tokio::sync::mpsc::Sender<crate::management::PendingControlRequest>,
    otasp_event_tx: Option<tokio::sync::broadcast::Sender<events_proto::v1::MscNetworkEvent>>,
    authentication_history: Option<std::sync::Arc<crate::authentication::AuthenticationHistory>>,
    admission_history: Option<std::sync::Arc<crate::admission::AdmissionHistory>>,
    access: crate::admission::AccessConfig,
    authentication_mode: crate::authentication::AuthenticationMode,
    base_stations: Option<std::sync::Arc<crate::base_station::BaseStations>>,
}

impl MscManagementServiceImpl {
    /// Creates a gRPC service that feeds management requests into the MSC runtime channel.
    pub fn from_channel(
        mgmt_tx: tokio::sync::mpsc::Sender<crate::management::PendingControlRequest>,
    ) -> Self {
        Self {
            mgmt_tx,
            otasp_event_tx: None,
            authentication_history: None,
            admission_history: None,
            access: Default::default(),
            authentication_mode: Default::default(),
            base_stations: None,
        }
    }

    pub fn with_policy(
        mut self,
        access: crate::admission::AccessConfig,
        authentication_mode: crate::authentication::AuthenticationMode,
    ) -> Self {
        self.access = access;
        self.authentication_mode = authentication_mode;
        self
    }

    pub fn with_base_stations(
        mut self,
        base_stations: std::sync::Arc<crate::base_station::BaseStations>,
    ) -> Self {
        self.base_stations = Some(base_stations);
        self
    }

    pub fn with_admission_history(
        mut self,
        history: std::sync::Arc<crate::admission::AdmissionHistory>,
    ) -> Self {
        self.admission_history = Some(history);
        self
    }

    pub fn with_otasp(
        mut self,
        event_tx: tokio::sync::broadcast::Sender<events_proto::v1::MscNetworkEvent>,
    ) -> Self {
        self.authentication_history = Some(
            crate::authentication::AuthenticationHistory::recording(&event_tx),
        );
        self.otasp_event_tx = Some(event_tx);
        self
    }
}

fn broadcast_cell_targets(
    targets: Vec<mgmt_proto::BroadcastCellTarget>,
) -> Result<Option<Vec<crate::broadcast::CellTarget>>, Status> {
    if targets.is_empty() {
        return Ok(None);
    }
    targets
        .into_iter()
        .map(|target| {
            let cells = target
                .cell_ids
                .into_iter()
                .map(broadcast_cell_id)
                .collect::<Result<Vec<_>, Status>>()?;
            Ok(crate::broadcast::CellTarget {
                node: crate::base_station::BaseStationId(target.base_station_id),
                cells,
            })
        })
        .collect::<Result<Vec<_>, Status>>()
        .map(Some)
}

/// The proto CMAS enums are the TIA-1149-0 values plus one, with zero unspecified.
fn cmas_field(value: i32, field: &'static str) -> Result<u8, Status> {
    u8::try_from(value)
        .ok()
        .and_then(|v| v.checked_sub(1))
        .ok_or_else(|| MSC.invalid_field(field, "A value is required"))
}

impl MscManagementServiceImpl {
    async fn submit_broadcast(
        &self,
        request: crate::broadcast::BroadcastRequest,
    ) -> Result<Response<mgmt_proto::SendBroadcastResponse>, Status> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.mgmt_tx
            .send(crate::management::PendingControlRequest::SendBroadcast {
                request,
                response_tx,
            })
            .await
            .map_err(|_| MSC.stopping())?;
        let accepted = response_rx
            .await
            .map_err(|_| MSC.stopping())?
            .map_err(ManagementError::into_status)?;
        Ok(Response::new(mgmt_proto::SendBroadcastResponse {
            broadcast_id: accepted.id.to_string(),
            message_id: u32::from(accepted.message_id),
        }))
    }
}

/// The 12-bit cell and 4-bit sector of a Cell Identifier with discriminator
/// '0000 0010' (A.S0014-D §4.2.17).
const CELL_SECTOR_BITS: u32 = 4;
const DEFAULT_CMAS_EXPIRES_MINUTES: u32 = 60;
const SECTOR_MASK: u32 = 0x0f;
const MAX_CELL_SECTOR: u32 = 0xffff;

fn broadcast_cell_id(value: u32) -> Result<cdma_ios::CellId, Status> {
    if value > MAX_CELL_SECTOR || value >> CELL_SECTOR_BITS == 0 {
        return Err(MSC.invalid_field("cell_ids", "A cell ID must be 0x0010 to 0xFFFF"));
    }
    Ok(cdma_ios::CellId {
        cell: (value >> CELL_SECTOR_BITS) as u16,
        sector: (value & SECTOR_MASK) as u8,
    })
}

#[tonic::async_trait]
impl MscManagementService for MscManagementServiceImpl {
    async fn list_base_stations(
        &self,
        _: Request<()>,
    ) -> Result<Response<mgmt_proto::BaseStationList>, Status> {
        let Some(base_stations) = self.base_stations.as_ref() else {
            return Err(MSC.not_configured(
                "base_stations",
                "No base stations are configured on the MSC",
            ));
        };
        let nodes = base_stations
            .summaries()
            .into_iter()
            .map(|summary| mgmt_proto::BaseStationSummary {
                management_endpoint: summary.management_endpoint,
                node_id: summary.node_id.map(|id| id.0).unwrap_or_default(),
                a1_addr: summary
                    .a1_addr
                    .map(|addr| addr.to_string())
                    .unwrap_or_default(),
                attached: summary.attached,
                cells: summary
                    .cells
                    .into_iter()
                    .map(|cell| base_station::v1::ServedCell {
                        cell: Some(proto::CellId {
                            cell: u32::from(cell.cell.cell),
                            sector: u32::from(cell.cell.sector),
                        }),
                        sid: u32::from(cell.sid),
                        nid: u32::from(cell.nid),
                        mcc_digits: cell.mcc_digits,
                        imsi_11_12_digits: cell.imsi_11_12_digits,
                        in_service: cell.in_service,
                        reg_prd: cell.reg_prd.map(u32::from),
                    })
                    .collect(),
                status_detail: summary.status_detail,
            })
            .collect();
        Ok(Response::new(mgmt_proto::BaseStationList { nodes }))
    }

    async fn initiate_otasp(
        &self,
        request: Request<mgmt_proto::InitiateOtaspRequest>,
    ) -> Result<Response<mgmt_proto::InitiateOtaspResponse>, Status> {
        let request = request.into_inner();
        let subscriber_id =
            uuid::Uuid::parse_str(&request.subscriber_id).map_err(|_| subscriber_id_invalid())?;
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.mgmt_tx
            .send(crate::management::PendingControlRequest::InitiateOtasp {
                subscriber_id,
                imsi: request.imsi,
                response_tx,
            })
            .await
            .map_err(|_| MSC.stopping())?;
        let accepted = response_rx
            .await
            .map_err(|_| MSC.stopping())?
            .map_err(ManagementError::into_status)?;
        Ok(Response::new(mgmt_proto::InitiateOtaspResponse {
            call_id: accepted.call_id.0,
        }))
    }

    async fn initiate_call(
        &self,
        request: Request<proto::InitiateCallRequest>,
    ) -> Result<Response<proto::InitiateCallResponse>, Status> {
        let inner = request.into_inner();
        let subscriber_id =
            uuid::Uuid::parse_str(&inner.subscriber_id).map_err(|_| subscriber_id_invalid())?;
        let service_option = inner
            .service_option
            .map(|so| {
                u16::try_from(so).map_err(|_| {
                    MSC.invalid_field("service_option", "The service option must be 65535 or less")
                })
            })
            .transpose()?;
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.mgmt_tx
            .send(crate::management::PendingControlRequest::InitiateCall {
                request: InitiateCallRequest {
                    subscriber_id,
                    audio_file: inner.audio_file,
                    caller_number: inner.caller_number,
                    service_option,
                },
                response_tx,
            })
            .await
            .map_err(|_| MSC.stopping())?;
        let result = response_rx
            .await
            .map_err(|_| MSC.stopping())?
            .map_err(ManagementError::into_status)?;
        Ok(Response::new(proto::InitiateCallResponse {
            accepted: true,
            message: format!("call_id={}", result.call_id.0),
        }))
    }

    async fn send_sms(
        &self,
        request: Request<mgmt_proto::SendSmsRequest>,
    ) -> Result<Response<mgmt_proto::SendSmsResponse>, Status> {
        let inner = request.into_inner();
        if inner.message_idempotency_key.as_deref() == Some("") {
            return Err(MSC.invalid_field("message_idempotency_key", "The key must not be empty"));
        }
        let destination = match inner.destination {
            Some(mgmt_proto::send_sms_request::Destination::DestinationNumber(num)) => {
                crate::sms::SmsDestinationKey::PhoneNumber(num)
            }
            Some(mgmt_proto::send_sms_request::Destination::DestinationImsi(imsi)) => {
                crate::sms::SmsDestinationKey::Imsi(imsi)
            }
            None => {
                return Err(MSC.invalid_field(
                    "destination",
                    "A destination phone number or IMSI is required",
                ));
            }
        };
        let teleservice_id = inner
            .teleservice_id
            .map(|v| {
                u16::try_from(v).map_err(|_| {
                    MSC.invalid_field("teleservice_id", "The teleservice ID must be 65535 or less")
                })
            })
            .transpose()?;
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.mgmt_tx
            .send(crate::management::PendingControlRequest::SendSms {
                request: crate::sms::SmsSendRequest {
                    options: inner.options.map(Box::new),
                    message_idempotency_key: inner.message_idempotency_key,
                    originating_number: inner.originating_number,
                    text: inner.text,
                    destination,
                    timeout_ms: inner.timeout_ms.unwrap_or(30_000),
                    teleservice_id,
                    raw_user_data: inner.raw_user_data,
                    serving_node: None,
                },
                response_tx,
            })
            .await
            .map_err(|_| MSC.stopping())?;
        let sms_id = response_rx
            .await
            .map_err(|_| MSC.stopping())?
            .map_err(ManagementError::into_status)?;
        Ok(Response::new(mgmt_proto::SendSmsResponse {
            accepted: true,
            message: format!("sms_id={sms_id}"),
        }))
    }

    type StreamOtaspEventsStream = std::pin::Pin<
        Box<
            dyn tokio_stream::Stream<Item = Result<events_proto::v1::MscNetworkEvent, Status>>
                + Send
                + 'static,
        >,
    >;

    async fn stream_otasp_events(
        &self,
        _: Request<()>,
    ) -> Result<Response<Self::StreamOtaspEventsStream>, Status> {
        let Some(tx) = self.otasp_event_tx.as_ref() else {
            return Err(MSC.not_configured("otasp", "OTASP is not set up on the MSC"));
        };
        let mut rx = tx.subscribe();
        let stream = async_stream::stream! {
            loop {
                match rx.recv().await {
                    Ok(ev) => yield Ok(ev),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn list_authentication_events(
        &self,
        request: Request<mgmt_proto::ListAuthenticationEventsRequest>,
    ) -> Result<Response<mgmt_proto::AuthenticationEventList>, Status> {
        let Some(history) = self.authentication_history.as_ref() else {
            return Err(MSC.not_configured(
                "authentication_history",
                "Authentication history is not set up on the MSC",
            ));
        };
        let request = request.into_inner();
        Ok(Response::new(mgmt_proto::AuthenticationEventList {
            events: history.matching(&request.imsis, request.esn, request.limit as usize),
        }))
    }

    async fn list_admission_events(
        &self,
        request: Request<mgmt_proto::ListAdmissionEventsRequest>,
    ) -> Result<Response<mgmt_proto::AdmissionEventList>, Status> {
        let Some(history) = self.admission_history.as_ref() else {
            return Err(MSC.not_configured(
                "admission_history",
                "Admission history is not set up on the MSC",
            ));
        };
        let request = request.into_inner();
        let meid = (!request.meid.is_empty()).then_some(request.meid.as_str());
        Ok(Response::new(mgmt_proto::AdmissionEventList {
            events: if request.current_only {
                history.current_matching(&request.imsis, request.esn, meid, request.limit as usize)
            } else {
                history.matching(&request.imsis, request.esn, meid, request.limit as usize)
            },
            current_snapshot: request.current_only,
            access_mode: self.access.mode.config_name().to_string(),
            register_policy: self.access.register_policy.config_name().to_string(),
            authentication_mode: self.authentication_mode.config_name().to_string(),
        }))
    }

    async fn send_broadcast(
        &self,
        request: Request<mgmt_proto::SendBroadcastRequest>,
    ) -> Result<Response<mgmt_proto::SendBroadcastResponse>, Status> {
        let inner = request.into_inner();
        let service_category = u16::try_from(inner.service_category)
            .ok()
            .filter(|category| *category != 0)
            .ok_or_else(|| {
                MSC.invalid_field(
                    "service_category",
                    "The service category must be 1 to 65535",
                )
            })?;
        let language = u8::try_from(inner.language)
            .map_err(|_| MSC.invalid_field("language", "Unknown language"))?;
        let priority = u8::try_from(inner.priority)
            .ok()
            .filter(|priority| *priority <= cdma_common::sms_broadcast::priority::EMERGENCY)
            .ok_or_else(|| MSC.invalid_field("priority", "Unknown priority"))?;
        let cells = broadcast_cell_targets(inner.cells)?;
        self.submit_broadcast(crate::broadcast::BroadcastRequest {
            service_category,
            language,
            priority,
            text: inner.text,
            call_back_number: inner.call_back_number,
            cells,
            repeat: inner.repeat.map(|repeat| crate::broadcast::RepeatPolicy {
                count: repeat.count,
                interval_secs: repeat.interval_secs,
            }),
            cmas: None,
        })
        .await
    }

    async fn send_cmas_alert(
        &self,
        request: Request<mgmt_proto::SendCmasAlertRequest>,
    ) -> Result<Response<mgmt_proto::SendBroadcastResponse>, Status> {
        let inner = request.into_inner();
        let service_category = u16::try_from(inner.alert_class)
            .ok()
            .filter(|class| cdma_common::sms_broadcast::service_category::is_cmas(*class))
            .ok_or_else(|| MSC.invalid_field("alert_class", "A CMAS alert class is required"))?;
        let language = u8::try_from(inner.language)
            .map_err(|_| MSC.invalid_field("language", "Unknown language"))?;
        let category = cdma_common::cmas::CmaeCategory {
            category: cmas_field(inner.category, "category")?,
            response_type: cmas_field(inner.response_type, "response_type")?,
            severity: cmas_field(inner.severity, "severity")?,
            urgency: cmas_field(inner.urgency, "urgency")?,
            certainty: cmas_field(inner.certainty, "certainty")?,
        };
        let cells = broadcast_cell_targets(inner.cells)?;
        self.submit_broadcast(crate::broadcast::BroadcastRequest {
            service_category,
            language,
            priority: cdma_common::sms_broadcast::priority::EMERGENCY,
            text: inner.text,
            call_back_number: None,
            cells,
            repeat: inner.repeat.map(|repeat| crate::broadcast::RepeatPolicy {
                count: repeat.count,
                interval_secs: repeat.interval_secs,
            }),
            cmas: Some(crate::broadcast::CmasFields {
                category,
                expires_minutes: inner
                    .expires_minutes
                    .unwrap_or(DEFAULT_CMAS_EXPIRES_MINUTES),
            }),
        })
        .await
    }

    async fn cancel_broadcast(
        &self,
        request: Request<mgmt_proto::CancelBroadcastRequest>,
    ) -> Result<Response<()>, Status> {
        let id = uuid::Uuid::parse_str(&request.into_inner().broadcast_id)
            .map_err(|_| MSC.invalid_field("broadcast_id", "The broadcast ID must be a UUID"))?;
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.mgmt_tx
            .send(crate::management::PendingControlRequest::CancelBroadcast { id, response_tx })
            .await
            .map_err(|_| MSC.stopping())?;
        response_rx
            .await
            .map_err(|_| MSC.stopping())?
            .map_err(ManagementError::into_status)?;
        Ok(Response::new(()))
    }

    async fn list_broadcasts(
        &self,
        _: Request<()>,
    ) -> Result<Response<mgmt_proto::BroadcastList>, Status> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.mgmt_tx
            .send(crate::management::PendingControlRequest::ListBroadcasts { response_tx })
            .await
            .map_err(|_| MSC.stopping())?;
        let broadcasts = response_rx
            .await
            .map_err(|_| MSC.stopping())?
            .map_err(ManagementError::into_status)?;
        Ok(Response::new(mgmt_proto::BroadcastList { broadcasts }))
    }

    async fn release_call(
        &self,
        request: Request<mgmt_proto::ReleaseCallRequest>,
    ) -> Result<Response<()>, Status> {
        let call_id = crate::call_control::CallId(request.into_inner().call_id);
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.mgmt_tx
            .send(crate::management::PendingControlRequest::ReleaseCall {
                call_id,
                response_tx,
            })
            .await
            .map_err(|_| MSC.stopping())?;
        match response_rx.await.map_err(|_| MSC.stopping())? {
            Ok(()) => Ok(Response::new(())),
            Err(error) => Err(error.into_status()),
        }
    }

    async fn set_message_waiting(
        &self,
        request: Request<mgmt_proto::SetMessageWaitingRequest>,
    ) -> Result<Response<mgmt_proto::SetMessageWaitingResponse>, Status> {
        let request = request.into_inner();
        let subscriber_id =
            uuid::Uuid::parse_str(&request.subscriber_id).map_err(|_| subscriber_id_invalid())?;
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.mgmt_tx
            .send(
                crate::management::PendingControlRequest::SetMessageWaiting {
                    subscriber_id,
                    count: request.count,
                    response_tx,
                },
            )
            .await
            .map_err(|_| MSC.stopping())?;
        let notified = response_rx
            .await
            .map_err(|_| MSC.stopping())?
            .map_err(ManagementError::into_status)?;
        Ok(Response::new(mgmt_proto::SetMessageWaitingResponse {
            notified,
        }))
    }

    async fn list_calls(&self, _: Request<()>) -> Result<Response<CallList>, Status> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.mgmt_tx
            .send(crate::management::PendingControlRequest::ListCalls { response_tx })
            .await
            .map_err(|_| MSC.stopping())?;
        let snapshots = response_rx
            .await
            .map_err(|_| MSC.stopping())?
            .map_err(ManagementError::into_status)?;
        Ok(Response::new(CallList {
            call_ids: snapshots
                .iter()
                .map(|entry| entry.snapshot.id.0.to_string())
                .collect(),
            calls: snapshots
                .iter()
                .map(|entry| {
                    let view = entry.supplementary.as_ref();
                    CallInfo {
                        call_id: entry.snapshot.id.0.to_string(),
                        subscriber_id: entry.subscriber_id.map(|id| id.to_string()),
                        state: view
                            .map_or(events_proto::v1::SupplementaryCallState::TwoWay, |view| {
                                view.state
                            }) as i32,
                        selected_party: view.and_then(|view| view.selected_party.clone()),
                        held_party: view.and_then(|view| view.held_party.clone()),
                        waiting_party: view.and_then(|view| view.waiting_party.clone()),
                    }
                })
                .collect(),
        }))
    }
}

fn subscriber_id_invalid() -> Status {
    MSC.invalid_field("subscriber_id", "The subscriber ID is not valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn current_admission_rpc_returns_snapshot_without_activity_history() {
        let history = std::sync::Arc::new(crate::admission::AdmissionHistory::default());
        let denied = events_proto::v1::AdmissionEvent {
            imsi: "310006026392922".into(),
            esn: Some(0x3626_2F13),
            admission_class: events_proto::v1::AdmissionClass::Denied as i32,
            ..Default::default()
        };
        history.update_current(&denied);
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let service = MscManagementServiceImpl::from_channel(tx).with_admission_history(history);
        let request = |current_only| {
            Request::new(mgmt_proto::ListAdmissionEventsRequest {
                current_only,
                ..Default::default()
            })
        };
        let snapshot = service
            .list_admission_events(request(true))
            .await
            .unwrap()
            .into_inner();
        assert!(snapshot.current_snapshot);
        assert_eq!(snapshot.events, vec![denied]);
        let activity = service
            .list_admission_events(request(false))
            .await
            .unwrap()
            .into_inner();
        assert!(activity.events.is_empty());
    }
}
