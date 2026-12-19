use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};

use crate::config::{LoggingConfig, QueueConfig, VoiceGatewayConfig};
use crate::proto::gateway_to_msc_event::Event as GatewayEvent;
use crate::proto::msc_to_gateway_event::Event as MscEvent;
use crate::proto::voice_gateway_server::{VoiceGateway, VoiceGatewayServer};
use crate::proto::{
    AirVoiceFrame, GatewayAnswered, GatewayFailed, GatewayReleased, GatewayRinging,
    GatewayToMscEvent, GatewayVoiceFrame, MscToGatewayEvent, ReleaseReason,
};
use crate::sip::{
    LibreSipBackend, OutboundSipCall, SipBackend, SipBackendError, SipBackendEvent,
    SipBackendEventSender, UnavailableSipBackend,
};

type ControlResponseStream =
    Pin<Box<dyn Stream<Item = Result<GatewayToMscEvent, Status>> + Send + 'static>>;
type MediaResponseStream =
    Pin<Box<dyn Stream<Item = Result<GatewayVoiceFrame, Status>> + Send + 'static>>;

const MESSAGE_WAITING_RESEND_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone)]
pub struct VoiceGatewayService {
    sip_backend: Arc<dyn SipBackend>,
    logging: LoggingConfig,
    media_stream_capacity: usize,
}

impl VoiceGatewayService {
    pub fn new() -> Self {
        Self {
            sip_backend: Arc::new(UnavailableSipBackend),
            logging: LoggingConfig::default(),
            media_stream_capacity: QueueConfig::default().media_stream_frames,
        }
    }

    pub fn with_sip_backend(sip_backend: Arc<dyn SipBackend>) -> Self {
        Self {
            sip_backend,
            logging: LoggingConfig::default(),
            media_stream_capacity: QueueConfig::default().media_stream_frames,
        }
    }

    pub fn try_new_with_libre(config: VoiceGatewayConfig) -> Result<Self, SipBackendError> {
        let logging = config.logging.clone();
        let media_stream_capacity = config.queues.media_stream_frames;
        Ok(Self {
            sip_backend: Arc::new(LibreSipBackend::new(config)?),
            logging,
            media_stream_capacity,
        })
    }

    pub fn try_new_with_codec_factory(
        config: VoiceGatewayConfig,
        factory: Arc<dyn crate::codec::SpeechCodecFactory>,
    ) -> Result<Self, SipBackendError> {
        let logging = config.logging.clone();
        let media_stream_capacity = config.queues.media_stream_frames;
        Ok(Self {
            sip_backend: Arc::new(LibreSipBackend::new_with_codec_factory(config, factory)?),
            logging,
            media_stream_capacity,
        })
    }

    pub async fn shutdown(&self) -> Result<(), SipBackendError> {
        self.sip_backend.shutdown().await
    }

    pub fn with_logging(mut self, logging: LoggingConfig) -> Self {
        self.logging = logging;
        self
    }
}

impl Default for VoiceGatewayService {
    fn default() -> Self {
        Self::new()
    }
}

#[tonic::async_trait]
impl VoiceGateway for VoiceGatewayService {
    type ControlStream = ControlResponseStream;
    type MediaStream = MediaResponseStream;

    async fn get_media_stats(
        &self,
        request: Request<crate::proto::MediaStatsRequest>,
    ) -> Result<Response<crate::proto::MediaStatsResponse>, Status> {
        let requested = request.into_inner().session_ids;
        let sessions = self
            .sip_backend
            .media_stats()
            .into_iter()
            .filter(|stats| requested.is_empty() || requested.contains(&stats.session_id))
            .map(media_stats_message)
            .collect();
        Ok(Response::new(crate::proto::MediaStatsResponse { sessions }))
    }

    async fn control(
        &self,
        request: Request<Streaming<MscToGatewayEvent>>,
    ) -> Result<Response<Self::ControlStream>, Status> {
        let mut inbound = request.into_inner();
        let (outbound_tx, outbound_rx) = mpsc::channel(32);
        let (sip_event_tx, mut sip_event_rx) = mpsc::unbounded_channel();
        let sip_backend = self.sip_backend.clone();
        let sip_outbound_tx = outbound_tx.clone();
        let logging = self.logging.clone();

        if let Err(error) = sip_backend
            .register_inbound_handler(sip_event_tx.clone())
            .await
        {
            log::warn!("VoiceGW failed to register inbound SIP handler: {error}");
        }

        // Weak, or this task keeps the backend alive and shutdown hangs.
        let resend_backend = Arc::downgrade(&sip_backend);
        tokio::spawn(async move {
            let mut resend = tokio::time::interval(MESSAGE_WAITING_RESEND_INTERVAL);
            resend.tick().await;
            loop {
                let events = tokio::select! {
                    event = sip_event_rx.recv() => match event {
                        Some(event) => vec![event],
                        None => break,
                    },
                    _ = resend.tick() => match resend_backend.upgrade() {
                        Some(backend) => backend.unacknowledged_message_waiting(),
                        None => break,
                    },
                };
                for event in events {
                    if logging.control_events {
                        log::debug!(
                            "VoiceGW control event to MSC: {}",
                            describe_gateway_event(&event)
                        );
                    }
                    let gateway_event = sip_backend_event_to_gateway_event(event);
                    if sip_outbound_tx.send(Ok(gateway_event)).await.is_err() {
                        return;
                    }
                }
            }
        });

        let logging = self.logging.clone();
        tokio::spawn(async move {
            while let Some(next) = inbound.next().await {
                match next {
                    Ok(event) => {
                        if logging.control_events {
                            log::debug!(
                                "VoiceGW control event from MSC: {}",
                                describe_msc_event(&event)
                            );
                        }
                        handle_control_event(
                            event,
                            sip_backend.as_ref(),
                            sip_event_tx.clone(),
                            &outbound_tx,
                        )
                        .await;
                    }
                    Err(status) => {
                        log::warn!("VoiceGW control stream error from MSC: {}", status);
                        break;
                    }
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(outbound_rx))))
    }

    async fn media(
        &self,
        request: Request<Streaming<AirVoiceFrame>>,
    ) -> Result<Response<Self::MediaStream>, Status> {
        let mut inbound = request.into_inner();
        let (outbound_tx, outbound_rx) = mpsc::channel(self.media_stream_capacity);
        let sip_backend = self.sip_backend.clone();
        let mut gateway_voice_rx = sip_backend.subscribe_gateway_voice_frames();
        let logging = self.logging.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    next = inbound.next() => {
                        match next {
                            Some(Ok(frame)) => {
                                if logging.media_frames {
                                    log::trace!(
                                        "VoiceGW media frame from MSC: session={} bits={} rate_bps={} seq={}",
                                        frame.session_id,
                                        frame.num_bits,
                                        frame.rate_bps,
                                        frame.sequence
                                    );
                                }
                                if let Err(err) = sip_backend.handle_air_frame(frame).await {
                                    log::warn!("VoiceGW failed to handle MSC media frame: {}", err);
                                }
                            }
                            Some(Err(status)) => {
                                log::warn!("VoiceGW media stream error from MSC: {}", status);
                                break;
                            }
                            None => break,
                        }
                    }
                    frame = gateway_voice_rx.recv() => {
                        match frame {
                            Ok(frame) => {
                                if logging.media_frames {
                                    log::trace!(
                                        "VoiceGW media frame to MSC: session={} bits={} rate={:?} seq={}",
                                        frame.session_id,
                                        frame.num_bits,
                                        frame.rate,
                                        frame.sequence
                                    );
                                }
                                match outbound_tx.try_send(Ok(frame)) {
                                    Ok(()) => {}
                                    Err(TrySendError::Full(_)) => {
                                        log::warn!("VoiceGW media stream to MSC is full; dropping RTP frame");
                                    }
                                    Err(TrySendError::Closed(_)) => break,
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                log::warn!("VoiceGW media stream lagged by {} frame(s)", skipped);
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(outbound_rx))))
    }
}

async fn handle_control_event(
    event: MscToGatewayEvent,
    sip_backend: &dyn SipBackend,
    sip_event_tx: SipBackendEventSender,
    outbound_tx: &mpsc::Sender<Result<GatewayToMscEvent, Status>>,
) {
    match event.event {
        Some(MscEvent::StartOutboundCall(start)) => {
            let session_id = start.session_id.clone();
            let air_codec = match crate::proto::AirCodec::try_from(start.air_codec) {
                Ok(codec) => codec,
                Err(_) => {
                    send_gateway_failed(
                        outbound_tx,
                        session_id,
                        SipBackendError::Codec(crate::codec::CodecError::Unsupported(
                            start.air_codec,
                        )),
                    )
                    .await;
                    return;
                }
            };
            let service_option = match if matches!(
                air_codec,
                crate::proto::AirCodec::IdenVselp8k
                    | crate::proto::AirCodec::IdenVselp4k2
                    | crate::proto::AirCodec::Pcm168k
            ) && start.service_option == 0
            {
                Ok(0)
            } else {
                start_service_option_to_u16(start.service_option)
            } {
                Ok(service_option) => service_option,
                Err(err) => {
                    send_gateway_failed(outbound_tx, session_id, err).await;
                    return;
                }
            };
            let call = OutboundSipCall {
                session_id: start.session_id,
                called_number: start.called_number,
                caller_number: start.caller_number,
                caller_name: start.caller_name.filter(|name| !name.trim().is_empty()),
                service_option,
                air_codec,
                caller_privacy: start.caller_privacy,
                diversion: start.diversion,
            };

            if let Err(err) = sip_backend.start_outbound_call(call, sip_event_tx).await {
                send_gateway_failed(outbound_tx, session_id, err).await;
            }
        }
        Some(MscEvent::ReleaseCall(release)) => {
            let reason =
                ReleaseReason::try_from(release.reason).unwrap_or(ReleaseReason::MobileReleased);

            if let Err(err) = sip_backend.release_call(&release.session_id, reason).await {
                log::warn!(
                    "failed to release SIP session {} after MSC release: {}",
                    release.session_id,
                    err
                );
            }

            let _ = outbound_tx
                .send(Ok(GatewayToMscEvent {
                    event_id: uuid::Uuid::new_v4().to_string(),
                    event: Some(GatewayEvent::Released(GatewayReleased {
                        session_id: release.session_id,
                        reason: reason as i32,
                    })),
                }))
                .await;
        }
        Some(MscEvent::InboundCallProgress(p)) => {
            if let Err(err) = sip_backend.inbound_progress(&p.session_id).await {
                log::warn!("VoiceGW inbound_progress({}) failed: {}", p.session_id, err);
            }
        }
        Some(MscEvent::InboundCallAnswer(a)) => {
            if let Err(err) = sip_backend.inbound_answer(&a.session_id, &a.codec).await {
                log::warn!("VoiceGW inbound_answer({}) failed: {}", a.session_id, err);
            }
        }
        Some(MscEvent::InboundCallReject(r)) => {
            let sip_status = u16::try_from(r.sip_status).unwrap_or(503);
            if let Err(err) = sip_backend.inbound_reject(&r.session_id, sip_status).await {
                log::warn!("VoiceGW inbound_reject({}) failed: {}", r.session_id, err);
            }
        }
        Some(MscEvent::SendDtmf(d)) => {
            let request = crate::sip::SendDtmfRequest {
                session_id: d.session_id.clone(),
                event_code: d.event_code as u8,
                volume: d.volume as u8,
                duration_samples: u16::try_from(d.duration_samples).unwrap_or(u16::MAX),
                end: d.end,
                start_of_event: d.start_of_event,
            };
            if let Err(err) = sip_backend.send_dtmf(request).await {
                log::warn!("VoiceGW send_dtmf({}) failed: {}", d.session_id, err);
            }
        }
        Some(MscEvent::SetCallHold(h)) => {
            if let Err(err) = sip_backend.set_hold(&h.session_id, h.hold).await {
                log::warn!("VoiceGW set_hold({}) failed: {}", h.session_id, err);
            }
        }
        Some(MscEvent::MessageWaitingAck(ack)) => {
            sip_backend.message_waiting_acknowledged(&ack.mailbox, ack.new_messages);
        }
        None => {
            log::warn!("received empty VoiceGW control event from MSC");
        }
    }
}

fn describe_msc_event(event: &MscToGatewayEvent) -> String {
    match event.event.as_ref() {
        Some(MscEvent::StartOutboundCall(start)) => {
            format!(
                "StartOutboundCall session={} caller={} called={} service_option={}",
                start.session_id, start.caller_number, start.called_number, start.service_option
            )
        }
        Some(MscEvent::ReleaseCall(release)) => format!(
            "ReleaseCall session={} reason={:?}",
            release.session_id,
            ReleaseReason::try_from(release.reason).unwrap_or(ReleaseReason::Unspecified)
        ),
        Some(MscEvent::InboundCallProgress(p)) => {
            format!("InboundCallProgress session={}", p.session_id)
        }
        Some(MscEvent::InboundCallAnswer(a)) => format!(
            "InboundCallAnswer session={} codec={}",
            a.session_id, a.codec
        ),
        Some(MscEvent::InboundCallReject(r)) => format!(
            "InboundCallReject session={} sip_status={}",
            r.session_id, r.sip_status
        ),
        Some(MscEvent::SendDtmf(d)) => format!(
            "SendDtmf session={} event={} duration={} end={} start={}",
            d.session_id, d.event_code, d.duration_samples, d.end, d.start_of_event
        ),
        Some(MscEvent::SetCallHold(h)) => {
            format!("SetCallHold session={} hold={}", h.session_id, h.hold)
        }
        Some(MscEvent::MessageWaitingAck(ack)) => format!(
            "MessageWaitingAck mailbox={} new={}",
            ack.mailbox, ack.new_messages
        ),
        None => "Empty".to_string(),
    }
}

fn describe_gateway_event(event: &SipBackendEvent) -> String {
    match event {
        SipBackendEvent::Ringing {
            session_id,
            sip_status,
            codec,
        } => format!("Ringing session={session_id} sip_status={sip_status} codec={codec}"),
        SipBackendEvent::Answered {
            session_id,
            sip_status,
            codec,
            ..
        } => format!("Answered session={session_id} sip_status={sip_status} codec={codec}"),
        SipBackendEvent::Failed {
            session_id,
            sip_status,
            reason,
        } => format!("Failed session={session_id} sip_status={sip_status:?} reason={reason}"),
        SipBackendEvent::Released { session_id, reason } => {
            format!("Released session={session_id} reason={reason:?}")
        }
        SipBackendEvent::InboundInvite {
            session_id,
            called_number,
            caller_number,
            caller_display,
            offered_codecs,
            ..
        } => format!(
            "InboundInvite session={session_id} called={called_number} from=\"{caller_display}\" <{caller_number}> codecs={offered_codecs:?}"
        ),
        SipBackendEvent::InboundCancel { session_id } => {
            format!("InboundCancel session={session_id}")
        }
        SipBackendEvent::RemoteHold { session_id, held } => {
            format!("RemoteHold session={session_id} held={held}")
        }
        SipBackendEvent::MessageWaiting {
            mailbox,
            new_messages,
            old_messages,
        } => format!("MessageWaiting mailbox={mailbox} new={new_messages} old={old_messages}"),
    }
}

fn start_service_option_to_u16(service_option: u32) -> Result<u16, SipBackendError> {
    let service_option = if service_option == 0 {
        3
    } else {
        u16::try_from(service_option).map_err(|_| {
            SipBackendError::Media(format!("invalid voice service option {service_option}"))
        })?
    };
    Ok(service_option)
}

fn sip_backend_event_to_gateway_event(event: SipBackendEvent) -> GatewayToMscEvent {
    let event = match event {
        SipBackendEvent::Ringing {
            session_id,
            sip_status,
            codec,
        } => GatewayEvent::Ringing(GatewayRinging {
            session_id,
            sip_status: u32::from(sip_status),
            codec,
        }),
        SipBackendEvent::Answered {
            session_id,
            sip_status,
            codec,
            telephone_event_payload_type,
        } => GatewayEvent::Answered(GatewayAnswered {
            session_id,
            sip_status: u32::from(sip_status),
            codec,
            telephone_event_payload_type: telephone_event_payload_type.map(u32::from),
        }),
        SipBackendEvent::Failed {
            session_id,
            sip_status,
            reason,
        } => GatewayEvent::Failed(GatewayFailed {
            session_id,
            sip_status: sip_status.map(u32::from).unwrap_or(0),
            reason,
            release_reason: ReleaseReason::SipFailure as i32,
        }),
        SipBackendEvent::Released { session_id, reason } => {
            GatewayEvent::Released(GatewayReleased {
                session_id,
                reason: reason as i32,
            })
        }
        SipBackendEvent::InboundInvite {
            session_id,
            called_number,
            caller_number,
            caller_display,
            caller_privacy,
            diversion,
            offered_codecs,
            telephone_event_payload_type,
        } => GatewayEvent::InboundCall(crate::proto::GatewayInboundCall {
            session_id,
            called_number,
            caller_number,
            caller_display,
            caller_privacy,
            diversion,
            offered_codecs,
            telephone_event_payload_type: telephone_event_payload_type.map(u32::from),
        }),
        SipBackendEvent::InboundCancel { session_id } => {
            GatewayEvent::InboundCancel(crate::proto::GatewayInboundCancel { session_id })
        }
        SipBackendEvent::RemoteHold { session_id, held } => {
            GatewayEvent::RemoteHold(crate::proto::GatewayRemoteHold { session_id, held })
        }
        SipBackendEvent::MessageWaiting {
            mailbox,
            new_messages,
            old_messages,
        } => GatewayEvent::MessageWaiting(crate::proto::GatewayMessageWaiting {
            mailbox,
            new_messages,
            old_messages,
        }),
    };

    GatewayToMscEvent {
        event_id: uuid::Uuid::new_v4().to_string(),
        event: Some(event),
    }
}

async fn send_gateway_failed(
    outbound_tx: &mpsc::Sender<Result<GatewayToMscEvent, Status>>,
    session_id: String,
    err: SipBackendError,
) {
    let reason = err.to_string();

    log::warn!(
        "failing outbound SIP session {} before answer: {}",
        session_id,
        reason
    );

    let _ = outbound_tx
        .send(Ok(GatewayToMscEvent {
            event_id: uuid::Uuid::new_v4().to_string(),
            event: Some(GatewayEvent::Failed(GatewayFailed {
                session_id,
                sip_status: 0,
                reason,
                release_reason: ReleaseReason::SetupFailed as i32,
            })),
        }))
        .await;
}

pub async fn run_grpc_server(
    addr: SocketAddr,
    service: VoiceGatewayService,
) -> Result<(), tonic::transport::Error> {
    Server::builder()
        .add_service(VoiceGatewayServer::new(service))
        .serve(addr)
        .await
}

fn media_stats_message(stats: crate::media::RtpMediaStats) -> crate::proto::MediaStats {
    crate::proto::MediaStats {
        session_id: stats.session_id,
        local_address: stats
            .local_addr
            .map(|address| address.to_string())
            .unwrap_or_default(),
        remote_address: stats
            .remote_addr
            .map(|address| address.to_string())
            .unwrap_or_default(),
        codec: format!("{:?}", stats.codec),
        duration_ms: u64::try_from(stats.duration_ms).unwrap_or(u64::MAX),
        idle_ms: u64::try_from(stats.idle_ms).unwrap_or(u64::MAX),
        rtp_tx_packets: stats.rtp_tx_packets,
        rtp_rx_packets: stats.rtp_rx_packets,
        rtp_rx_dropped_packets: stats.rtp_rx_dropped_packets,
        rtp_late_or_duplicate_packets: stats.rtp_late_or_duplicate_packets,
        rtp_missing_packets: stats.rtp_missing_packets,
        gateway_voice_frames: stats.gateway_voice_frames,
        gateway_silence_frames: stats.gateway_silence_frames,
        decode_failures: stats.evrc_decode_failures,
        erasure_frames: stats.erasure_frames,
        rtp_tx_silence_packets: stats.rtp_tx_silence_packets,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use tokio::sync::broadcast;

    #[derive(Default)]
    struct RecordingBackend {
        starts: Mutex<Vec<OutboundSipCall>>,
        releases: Mutex<Vec<(String, ReleaseReason)>>,
        start_error: Option<String>,
    }

    #[async_trait::async_trait]
    impl SipBackend for RecordingBackend {
        async fn start_outbound_call(
            &self,
            call: OutboundSipCall,
            _events: SipBackendEventSender,
        ) -> crate::sip::Result<()> {
            self.starts
                .lock()
                .expect("start recorder mutex should not be poisoned")
                .push(call);

            if let Some(reason) = &self.start_error {
                Err(SipBackendError::Unavailable(reason.clone()))
            } else {
                Ok(())
            }
        }

        async fn release_call(
            &self,
            session_id: &str,
            reason: ReleaseReason,
        ) -> crate::sip::Result<()> {
            self.releases
                .lock()
                .expect("release recorder mutex should not be poisoned")
                .push((session_id.to_string(), reason));
            Ok(())
        }

        async fn handle_air_frame(&self, _frame: AirVoiceFrame) -> crate::sip::Result<()> {
            Ok(())
        }

        fn subscribe_gateway_voice_frames(&self) -> broadcast::Receiver<GatewayVoiceFrame> {
            let (_tx, rx) = broadcast::channel(1);
            rx
        }
    }

    #[test]
    fn media_stats_preserve_counters_addresses_and_durations() {
        let stats = media_stats_message(crate::media::RtpMediaStats {
            session_id: "stats-a".into(),
            local_addr: Some("127.0.0.1:16000".parse().unwrap()),
            remote_addr: Some("127.0.0.1:17000".parse().unwrap()),
            codec: crate::media::G711Codec::Pcmu,
            voice_codec: None,
            duration_ms: 1234,
            idle_ms: 56,
            rtp_tx_packets: 10,
            rtp_tx_silence_packets: 2,
            rtp_rx_packets: 20,
            rtp_rx_dropped_packets: 3,
            rtp_late_or_duplicate_packets: 4,
            rtp_missing_packets: 5,
            gateway_voice_frames: 6,
            gateway_silence_frames: 7,
            evrc_decode_failures: 8,
            erasure_frames: 9,
        });
        assert_eq!(stats.session_id, "stats-a");
        assert_eq!(stats.local_address, "127.0.0.1:16000");
        assert_eq!(stats.remote_address, "127.0.0.1:17000");
        assert_eq!((stats.duration_ms, stats.idle_ms), (1234, 56));
        assert_eq!(
            (
                stats.rtp_tx_packets,
                stats.rtp_rx_packets,
                stats.rtp_tx_silence_packets
            ),
            (10, 20, 2)
        );
        assert_eq!(
            (
                stats.rtp_rx_dropped_packets,
                stats.rtp_late_or_duplicate_packets,
                stats.rtp_missing_packets
            ),
            (3, 4, 5)
        );
        assert_eq!(
            (
                stats.gateway_voice_frames,
                stats.gateway_silence_frames,
                stats.decode_failures,
                stats.erasure_frames
            ),
            (6, 7, 8, 9)
        );
    }

    #[test]
    fn maps_sip_answer_event_to_gateway_event() {
        let event = sip_backend_event_to_gateway_event(SipBackendEvent::Answered {
            session_id: "session-1".to_string(),
            sip_status: 200,
            codec: "PCMU".to_string(),
            telephone_event_payload_type: None,
        });

        assert!(matches!(
            event.event,
            Some(GatewayEvent::Answered(answered))
                if answered.session_id == "session-1"
                    && answered.sip_status == 200
                    && answered.codec == "PCMU"
        ));
    }

    #[tokio::test]
    async fn start_outbound_call_is_forwarded_to_backend() {
        let backend = RecordingBackend::default();
        let (outbound_tx, mut outbound_rx) = mpsc::channel(1);
        let (sip_event_tx, _sip_event_rx) = mpsc::unbounded_channel();

        handle_control_event(
            MscToGatewayEvent {
                event_id: "event-1".to_string(),
                event: Some(MscEvent::StartOutboundCall(
                    crate::proto::StartOutboundCall {
                        session_id: "session-1".to_string(),
                        called_number: "18005550199".to_string(),
                        caller_number: "15551230000".to_string(),
                        service_option: 68,
                        air_codec: 0,
                        ..Default::default()
                    },
                )),
            },
            &backend,
            sip_event_tx,
            &outbound_tx,
        )
        .await;

        let starts = backend
            .starts
            .lock()
            .expect("start recorder mutex should not be poisoned");
        assert_eq!(
            starts.as_slice(),
            [OutboundSipCall {
                session_id: "session-1".to_string(),
                called_number: "18005550199".to_string(),
                caller_number: "15551230000".to_string(),
                caller_name: None,
                service_option: 68,
                air_codec: crate::proto::AirCodec::Unspecified,
                caller_privacy: false,
                diversion: None,
            }]
        );
        assert!(outbound_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn start_outbound_call_error_emits_gateway_failed() {
        let backend = RecordingBackend {
            start_error: Some("backend down".to_string()),
            ..RecordingBackend::default()
        };
        let (outbound_tx, mut outbound_rx) = mpsc::channel(1);
        let (sip_event_tx, _sip_event_rx) = mpsc::unbounded_channel();

        handle_control_event(
            MscToGatewayEvent {
                event_id: "event-1".to_string(),
                event: Some(MscEvent::StartOutboundCall(
                    crate::proto::StartOutboundCall {
                        session_id: "session-1".to_string(),
                        called_number: "18005550199".to_string(),
                        caller_number: "15551230000".to_string(),
                        service_option: 3,
                        air_codec: 0,
                        ..Default::default()
                    },
                )),
            },
            &backend,
            sip_event_tx,
            &outbound_tx,
        )
        .await;

        let event = outbound_rx.recv().await.unwrap().unwrap();
        assert!(matches!(
            event.event,
            Some(GatewayEvent::Failed(failed))
                if failed.session_id == "session-1"
                    && failed.sip_status == 0
                    && failed.release_reason == ReleaseReason::SetupFailed as i32
                    && failed.reason.contains("backend down")
        ));
    }

    #[tokio::test]
    async fn release_call_releases_backend_and_echoes_released() {
        let backend = RecordingBackend::default();
        let (outbound_tx, mut outbound_rx) = mpsc::channel(1);
        let (sip_event_tx, _sip_event_rx) = mpsc::unbounded_channel();

        handle_control_event(
            MscToGatewayEvent {
                event_id: "event-1".to_string(),
                event: Some(MscEvent::ReleaseCall(crate::proto::ReleaseCall {
                    session_id: "session-1".to_string(),
                    reason: ReleaseReason::MscTeardown as i32,
                })),
            },
            &backend,
            sip_event_tx,
            &outbound_tx,
        )
        .await;

        let releases = backend
            .releases
            .lock()
            .expect("release recorder mutex should not be poisoned");
        assert_eq!(
            releases.as_slice(),
            [("session-1".to_string(), ReleaseReason::MscTeardown)]
        );

        let event = outbound_rx.recv().await.unwrap().unwrap();
        assert!(matches!(
            event.event,
                Some(GatewayEvent::Released(released))
                    if released.session_id == "session-1"
                    && released.reason == ReleaseReason::MscTeardown as i32
        ));
    }
}
