use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crate::delivery::{AttemptResult, DeliveryHub, PushResult};
use crate::model::SmsSubmission;
use crate::proto::{DeliveryCommand, DeliveryTarget, delivery_target::Identity};
use crate::repository::{DeliveryCompletion, SmscRepository};
use crate::routing::{MoSmsRoute, Resolution, Router, route};
use cdma_interconnect::{InterconnectEgress, InterconnectError, InterconnectSms};

const INTERCONNECT_SUBMIT_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Deferral {
    Scheduled,
    NoMsc,
    Offline,
    UnknownDestination,
    NotAddressable,
    Storage(String),
    Interconnect(String),
    Undeliverable(String),
}

struct DeliveryAddress {
    identity: Identity,
    subscriber_id: Option<Uuid>,
    serving_node: Option<String>,
}

pub struct Dispatcher {
    settings: crate::config::TextOptions,
    repo: Arc<dyn SmscRepository>,
    router: Router,
    deliveries: Arc<DeliveryHub>,
    interconnect: Option<Arc<dyn InterconnectEgress>>,
}

impl Dispatcher {
    pub fn new(
        repo: Arc<dyn SmscRepository>,
        router: Router,
        deliveries: Arc<DeliveryHub>,
    ) -> Self {
        Self {
            settings: Default::default(),
            repo,
            router,
            deliveries,
            interconnect: None,
        }
    }

    pub fn with_settings(mut self, settings: crate::config::TextOptions) -> Self {
        self.settings = settings;
        self
    }
    pub fn settings(&self) -> &crate::config::TextOptions {
        &self.settings
    }

    pub fn with_interconnect(mut self, egress: Arc<dyn InterconnectEgress>) -> Self {
        self.interconnect = Some(egress);
        self
    }

    pub fn deliveries(&self) -> Arc<DeliveryHub> {
        self.deliveries.clone()
    }

    pub async fn dispatch(&self, submission: &SmsSubmission) -> Result<(), Deferral> {
        if submission.metadata.store_only {
            return Err(Deferral::Scheduled);
        }
        if submission
            .metadata
            .not_before
            .is_some_and(|time| time > chrono::Utc::now())
        {
            return Err(Deferral::Scheduled);
        }
        if submission
            .metadata
            .expires_at
            .is_some_and(|time| time <= chrono::Utc::now())
        {
            self.repo
                .expire_due(chrono::Utc::now())
                .await
                .map_err(|error| Deferral::Storage(error.to_string()))?;
            return Err(Deferral::Undeliverable("Message expired".into()));
        }

        let Some(number) = submission.destination_number.as_deref() else {
            return self.try_deliver(submission).await;
        };
        let local = match submission.destination_subscriber_id {
            Some(id) => Some(id),
            None => match self.router.resolve_number(number).await {
                Resolution::Ready { subscriber_id, .. }
                | Resolution::Deferred { subscriber_id } => Some(subscriber_id),
                Resolution::Unknown => None,
                Resolution::Unavailable(error) => return Err(Deferral::Storage(error)),
            },
        };
        match route(
            number,
            local,
            self.interconnect.is_some(),
            submission.from_interconnect,
        ) {
            MoSmsRoute::Local { .. } => self.try_deliver(submission).await,
            MoSmsRoute::Interconnect if matches!(submission.metadata.mt_message_type, 4..=6) => {
                let reason = "acknowledgment not forwardable".to_string();
                if let Some(attempt) = self
                    .repo
                    .claim_delivery(submission.sms_id, local)
                    .await
                    .map_err(|error| Deferral::Storage(error.to_string()))?
                {
                    self.finish(
                        submission.sms_id,
                        attempt.sms_delivery_attempt_id,
                        DeliveryCompletion::Failed(Some(reason.clone())),
                    )
                    .await?;
                }
                Err(Deferral::Undeliverable(reason))
            }
            MoSmsRoute::Interconnect => self.forward(submission).await,
            MoSmsRoute::Undeliverable(cause) => {
                let reason = cause.reason().to_string();
                if let Some(attempt) = self
                    .repo
                    .claim_delivery(submission.sms_id, local)
                    .await
                    .map_err(|error| Deferral::Storage(error.to_string()))?
                {
                    self.finish(
                        submission.sms_id,
                        attempt.sms_delivery_attempt_id,
                        DeliveryCompletion::Failed(Some(reason.clone())),
                    )
                    .await?;
                }
                Err(Deferral::Undeliverable(reason))
            }
        }
    }

    async fn forward(&self, submission: &SmsSubmission) -> Result<(), Deferral> {
        let Some(egress) = self.interconnect.as_ref() else {
            return Err(Deferral::UnknownDestination);
        };
        if !egress.is_available() {
            return Err(Deferral::Interconnect(
                "the configured interconnect is not connected".into(),
            ));
        }
        let Some(attempt) = self
            .repo
            .claim_delivery(submission.sms_id, None)
            .await
            .map_err(|error| Deferral::Storage(error.to_string()))?
        else {
            return Ok(());
        };
        let message = InterconnectSms {
            priority: submission.metadata.options.priority,
            sms_id: submission.sms_id,
            source: submission.originating_number.clone(),
            destination: submission.destination_number.clone().unwrap_or_default(),
            text: submission.text.clone(),
            bearer_data: submission.raw_user_data.clone(),
            teleservice: submission.teleservice_id,
        };
        let result = tokio::time::timeout(INTERCONNECT_SUBMIT_TIMEOUT, egress.submit(message))
            .await
            .unwrap_or_else(|_| {
                Err(InterconnectError::Transient(
                    "interconnect submission timed out".into(),
                ))
            });
        let (outcome, error) = match result {
            Ok(()) => (DeliveryCompletion::Forwarded, None),
            Err(InterconnectError::Rejected(reason)) => (
                DeliveryCompletion::Failed(Some(reason.clone())),
                Some(Deferral::Undeliverable(reason)),
            ),
            Err(error) => {
                let reason = error.to_string();
                (
                    DeliveryCompletion::Retry(Some(reason.clone())),
                    Some(Deferral::Interconnect(reason)),
                )
            }
        };
        self.finish(submission.sms_id, attempt.sms_delivery_attempt_id, outcome)
            .await?;
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub async fn deliver_at(
        &self,
        submission: &SmsSubmission,
        imsi: &str,
        serving_node: &str,
    ) -> Result<(), Deferral> {
        self.push(
            submission,
            Identity::Imsi(imsi.to_string()),
            submission.destination_subscriber_id,
            Some(serving_node.to_string()),
        )
        .await
    }

    pub async fn try_deliver(&self, submission: &SmsSubmission) -> Result<(), Deferral> {
        let address = self.address(submission).await?;
        self.push(
            submission,
            address.identity,
            address.subscriber_id,
            address.serving_node,
        )
        .await
    }

    async fn push(
        &self,
        submission: &SmsSubmission,
        identity: Identity,
        subscriber_id: Option<Uuid>,
        serving_node: Option<String>,
    ) -> Result<(), Deferral> {
        if submission.metadata.store_only {
            return Err(Deferral::Scheduled);
        }
        if submission
            .metadata
            .not_before
            .is_some_and(|time| time > chrono::Utc::now())
        {
            return Err(Deferral::Scheduled);
        }
        let Some(attempt) = self
            .repo
            .claim_delivery(submission.sms_id, subscriber_id)
            .await
            .map_err(|error| Deferral::Storage(error.to_string()))?
        else {
            return Ok(());
        };
        let mut submission = self
            .repo
            .get_submission(submission.sms_id)
            .await
            .map_err(|error| Deferral::Storage(error.to_string()))?
            .unwrap_or_else(|| submission.clone());
        let built = match crate::mt_build::build_mt_segments(&submission, &self.settings) {
            Ok(built) => built,
            Err(error) => {
                self.finish(
                    submission.sms_id,
                    attempt.sms_delivery_attempt_id,
                    DeliveryCompletion::Failed(Some(error.to_string())),
                )
                .await?;
                return Err(Deferral::Undeliverable(error.to_string()));
            }
        };
        let encoding = built.encoding.map(|encoding| encoding.code());
        let total = built.segments.len() as u32;
        if submission.metadata.mt_encoding != encoding
            || submission.metadata.mt_segments_total != Some(total)
        {
            submission.metadata.mt_segments_done = 0;
        }
        submission.metadata.mt_segments = built.segments.clone();
        submission.metadata.mt_encoding = encoding;
        submission.metadata.mt_segments_total = Some(total);
        submission.metadata.degraded = built.degraded;
        self.repo
            .save_metadata(submission.sms_id, &submission.metadata)
            .await
            .map_err(|error| Deferral::Storage(error.to_string()))?;
        let done = submission.metadata.mt_segments_done;
        if done == total {
            self.finish(
                submission.sms_id,
                attempt.sms_delivery_attempt_id,
                DeliveryCompletion::Delivered,
            )
            .await?;
            return Ok(());
        }
        let command = DeliveryCommand {
            segments: built
                .segments
                .into_iter()
                .skip(done as usize)
                .map(|segment| crate::proto::MtSegment {
                    teleservice_id: u32::from(segment.teleservice_id),
                    bearer_data: segment.bearer_data,
                })
                .collect(),
            segments_done: done,
            request_transport_ack: self.settings.request_transport_ack,
            traffic_channel_min_segments: self.settings.traffic_channel_min_segments as u32,
            transport_ack_timeout_secs: crate::config::TRANSPORT_ACK_TIMEOUT_SECS,
            sms_id: submission.sms_id.to_string(),
            attempt_id: attempt.sms_delivery_attempt_id.to_string(),
            target: Some(DeliveryTarget {
                identity: Some(identity),
                serving_node,
            }),
            originating_number: submission.originating_number.clone(),
            text: submission.text.clone(),
            teleservice_id: submission.teleservice_id.map(u32::from),
            raw_user_data: submission.raw_user_data.clone(),
        };
        match self.deliveries.push(command).await {
            PushResult::Sent => Ok(()),
            PushResult::NoMsc | PushResult::Backlogged => {
                self.finish(
                    submission.sms_id,
                    attempt.sms_delivery_attempt_id,
                    DeliveryCompletion::Retry(Some("no MSC available to deliver it".into())),
                )
                .await?;
                Err(Deferral::NoMsc)
            }
        }
    }

    async fn address(&self, submission: &SmsSubmission) -> Result<DeliveryAddress, Deferral> {
        if let Some(imsi) = submission.destination_imsi.as_deref() {
            return Ok(DeliveryAddress {
                identity: Identity::Imsi(imsi.to_string()),
                subscriber_id: submission.destination_subscriber_id,
                serving_node: None,
            });
        }
        if let Some(esn) = submission.destination_esn {
            return Ok(DeliveryAddress {
                identity: Identity::Esn(u64::from(esn)),
                subscriber_id: submission.destination_subscriber_id,
                serving_node: None,
            });
        }
        let Some(number) = submission.destination_number.as_deref() else {
            return Err(Deferral::NotAddressable);
        };
        match self.router.resolve_number(number).await {
            Resolution::Ready {
                imsi,
                serving_node,
                subscriber_id,
            } => Ok(DeliveryAddress {
                identity: Identity::Imsi(imsi),
                subscriber_id: Some(subscriber_id),
                serving_node: Some(serving_node),
            }),
            Resolution::Deferred { .. } => Err(Deferral::Offline),
            Resolution::Unknown => Err(Deferral::UnknownDestination),
            Resolution::Unavailable(error) => Err(Deferral::Storage(error)),
        }
    }

    async fn finish(
        &self,
        sms_id: Uuid,
        attempt_id: Uuid,
        outcome: DeliveryCompletion,
    ) -> Result<(), Deferral> {
        if !self
            .repo
            .finish_delivery(sms_id, attempt_id, outcome)
            .await
            .map_err(|error| Deferral::Storage(error.to_string()))?
        {
            log::debug!("SMSC: ignored stale outcome for {sms_id}/{attempt_id}");
        }
        Ok(())
    }

    pub async fn record_segment_progress(
        &self,
        sms_id: Uuid,
        attempt_id: Uuid,
        segments: u32,
    ) -> Result<bool, cdma_common::error::Error> {
        self.repo
            .record_segment_progress(sms_id, attempt_id, segments)
            .await
    }

    pub async fn record_outcome(&self, sms_id: Uuid, attempt_id: Uuid, result: AttemptResult) {
        self.record_outcome_progress(sms_id, attempt_id, result, 0)
            .await;
    }
    pub async fn record_outcome_progress(
        &self,
        sms_id: Uuid,
        attempt_id: Uuid,
        result: AttemptResult,
        segments_delivered: u32,
    ) {
        let outcome = match result {
            AttemptResult::Delivered => DeliveryCompletion::Delivered,
            AttemptResult::Failed(detail) => DeliveryCompletion::Failed(detail),
            AttemptResult::NotReachable(detail) => DeliveryCompletion::Retry(detail),
        };
        if let Err(error) = self
            .repo
            .finish_delivery_progress(sms_id, attempt_id, outcome, segments_delivered)
            .await
        {
            log::error!("SMSC: could not record outcome for {sms_id}/{attempt_id}: {error:?}");
        }
    }
}

const DISPATCH_QUEUE: usize = 64;

pub struct DispatchQueue {
    sender: tokio::sync::mpsc::Sender<DispatchRequest>,
}

struct DispatchRequest {
    submission: SmsSubmission,
    serving_node: Option<String>,
}

impl DispatchQueue {
    pub fn start(dispatcher: Arc<Dispatcher>) -> Self {
        let (sender, mut requests) = tokio::sync::mpsc::channel::<DispatchRequest>(DISPATCH_QUEUE);
        tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                let result = match (
                    request.serving_node.as_deref(),
                    request.submission.destination_imsi.as_deref(),
                ) {
                    (Some(node), Some(imsi)) => {
                        dispatcher.deliver_at(&request.submission, imsi, node).await
                    }
                    _ => dispatcher.dispatch(&request.submission).await,
                };
                if let Err(reason) = result {
                    log::info!(
                        "SMSC: dispatch for {}: {reason:?}",
                        request.submission.sms_id
                    );
                }
            }
        });
        Self { sender }
    }

    pub fn enqueue(&self, submission: SmsSubmission, serving_node: Option<String>) {
        let sms_id = submission.sms_id;
        if self
            .sender
            .try_send(DispatchRequest {
                submission,
                serving_node,
            })
            .is_err()
        {
            // Acceptance is durable. The retry sweep drains messages beyond this queue's capacity.
            log::warn!("SMSC: immediate dispatch queue is full, retaining {sms_id} for the sweep");
        }
    }
}
