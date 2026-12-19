use super::{SMSC, SmscServiceImpl, validate_mt_payload};
use crate::proto::{SubmitMtRequest, SubmitMtResponse, smsc_service_server::SmscService};
use tonic::{Request, Response, Status};

impl SmscServiceImpl {
    pub(super) async fn preview(
        &self,
        request: Request<crate::proto::PreviewMtEncodingRequest>,
    ) -> Result<Response<crate::proto::PreviewMtEncodingResponse>, Status> {
        let request = request.into_inner();
        let settings = self
            .dispatcher
            .as_ref()
            .map(|dispatcher| dispatcher.settings().clone())
            .unwrap_or_default();
        let metadata = crate::options::metadata_from_options(request.options.as_ref())
            .map_err(|error| SMSC.invalid_field("options", error.to_string()))?;
        validate_mt_payload(
            &request.originating_number,
            &request.text,
            None,
            None,
            &metadata,
            &settings,
        )?;
        let choice = crate::encoding::choose_encoding(
            &request.text,
            metadata.options.text_encoding.unwrap_or(settings.encoding),
            metadata.options.unencodable.unwrap_or(settings.unencodable),
        )
        .map_err(|error| SMSC.invalid_field("text", error.to_string()))?;
        let parts = cdma_common::sms::segment::segment_text(
            &choice.text,
            choice.encoding,
            crate::encoding::choose_concat(metadata.options.concat.unwrap_or(settings.concat)),
            &cdma_common::sms::segment::SegmentPolicy {
                segment_octets: crate::config::SEGMENT_OCTETS,
                max_segments: settings.max_segments,
            },
            0,
        )
        .map_err(|error| SMSC.invalid_field("text", error.to_string()))?;
        Ok(Response::new(crate::proto::PreviewMtEncodingResponse {
            encoding: u32::from(choice.encoding.code()),
            segments: parts.len() as u32,
            characters: request.text.chars().count() as u32,
            degraded: choice.degraded,
            fields_per_segment: parts
                .iter()
                .map(|part| cdma_common::sms::text::field_count(choice.encoding, &part.text) as u32)
                .collect(),
        }))
    }
    pub(super) async fn program_categories(
        &self,
        request: Request<crate::proto::ProgramSmsCategoriesRequest>,
    ) -> Result<Response<SubmitMtResponse>, Status> {
        let request = request.into_inner();
        if request.categories.is_empty() {
            return Err(
                SMSC.invalid_field("categories", "At least one category operation is required")
            );
        }
        self.submit_mt(Request::new(SubmitMtRequest {
            originating_number: request.originating_number,
            destination: Some(crate::proto::submit_mt_request::Destination::Number(
                request.destination_number,
            )),
            teleservice_id: Some(u32::from(cdma_common::sms::TELESERVICE_SCPT)),
            options: Some(crate::proto::BearerOptions {
                categories: request.categories,
                category_encoding: Some(request.encoding),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
    }
}
