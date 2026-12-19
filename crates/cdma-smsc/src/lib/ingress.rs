use std::sync::Arc;

use async_trait::async_trait;
use cdma_interconnect::{IncomingSms, MtAcceptError, MtSink};
use uuid::Uuid;

use crate::model::SmsDestination;
use crate::repository::{CreateSubmissionOptions, SmscRepository};

pub struct RepositoryMtSink {
    smsc: Arc<dyn SmscRepository>,
    settings: crate::config::TextOptions,
}

impl RepositoryMtSink {
    pub fn new(smsc: Arc<dyn SmscRepository>) -> Self {
        Self {
            smsc,
            settings: Default::default(),
        }
    }
    pub fn with_settings(mut self, settings: crate::config::TextOptions) -> Self {
        self.settings = settings;
        self
    }
}

#[async_trait]
impl MtSink for RepositoryMtSink {
    async fn deliver(&self, message: IncomingSms) -> Result<Uuid, MtAcceptError> {
        let mut metadata = crate::model::SmsMetadata::default();
        if message.teleservice == Some(cdma_common::sms::TELESERVICE_WAP) {
            metadata.expires_at =
                Some(chrono::Utc::now() + chrono::Duration::seconds(crate::config::WAP_TTL_SECS));
        }
        metadata.options.header_ind = message.header_ind;
        metadata.options.priority = message.priority;
        metadata.options.callback_number = message.callback_number.clone();
        if let Some(concat) = message.concat
            && concat.total > 1
        {
            let part = crate::reassembly::ReassemblyPart {
                source: message.source,
                destination: message.destination,
                concat: cdma_common::sms::udh::ConcatInfo {
                    reference: concat.reference,
                    total: concat.total,
                    sequence: concat.sequence,
                },
                text: message.text,
                raw_user_data: message.bearer_data,
                teleservice_id: message.teleservice,
                metadata,
                originating_subscriber_id: None,
                from_interconnect: true,
                received_at: chrono::Utc::now(),
            };
            return self
                .smsc
                .accept_part(part)
                .await
                .map(|intake| intake.sms_id)
                .map_err(|error| MtAcceptError::Storage(error.to_string()));
        }
        crate::mt_build::validate_mt_payload(
            &message.source,
            &message.text,
            message.teleservice,
            message.bearer_data.as_deref(),
            &metadata,
            &self.settings,
        )
        .map_err(|error| MtAcceptError::InvalidPayload(error.to_string()))?;
        let submission = self
            .smsc
            .create_submission(
                &message.source,
                SmsDestination::PhoneNumber(message.destination.clone()),
                &message.text,
                None,
                None,
                CreateSubmissionOptions {
                    teleservice_id: message.teleservice,
                    raw_user_data: message.bearer_data.as_deref(),
                    // Inbound interconnect messages must not be routed back out, or they loop.
                    from_interconnect: true,
                    message_idempotency_key: None,
                    metadata: Some(&metadata),
                },
            )
            .await
            .map_err(MtAcceptError::Storage)?;
        Ok(submission.sms_id)
    }
}
