use crate::model::{SmsMetadata, SmsState, SmsSubmission};
use cdma_common::sms::bearer::MessageStatus;

pub(crate) fn delivery_report(original: &SmsSubmission, state: &SmsState) -> Option<SmsSubmission> {
    if !original.metadata.options.delivery_ack_requested
        || original.metadata.options.origin_message_id.is_none()
        || original.metadata.ack_of_sms_id.is_some()
    {
        return None;
    }
    let (error_class, code, label) = match state {
        SmsState::Delivered => (0, 2, "Delivered"),
        SmsState::Forwarded => (0, 0, "Accepted by the next network"),
        SmsState::Failed => (3, 31, "Not delivered"),
        SmsState::Expired => (3, 13, "Expired"),
        _ => return None,
    };
    let destination = original
        .destination_number
        .clone()
        .or_else(|| original.destination_imsi.clone())
        .unwrap_or_default();
    let now = chrono::Utc::now();
    let mut report = original.clone();
    report.sms_id = uuid::Uuid::new_v4();
    report.message_idempotency_key = None;
    report.originating_number = destination.clone();
    report.destination_number = Some(original.originating_number.clone());
    report.destination_esn = None;
    report.destination_imsi = None;
    report.originating_subscriber_id = original.destination_subscriber_id;
    report.destination_subscriber_id = original.originating_subscriber_id;
    report.text = format!("{label}: {destination}");
    report.state = SmsState::Accepted;
    report.failure_reason = None;
    report.created_at = now;
    report.updated_at = now;
    report.teleservice_id = Some(cdma_common::sms::TELESERVICE_WMT);
    report.raw_user_data = None;
    report.from_interconnect = false;
    report.metadata = SmsMetadata {
        mt_message_type: 4,
        ack_of_sms_id: Some(original.sms_id),
        ..Default::default()
    };
    report.metadata.options.origin_message_id = original.metadata.options.origin_message_id;
    report.metadata.options.message_status = Some(MessageStatus { error_class, code });
    Some(report)
}

pub(crate) async fn persist_report(
    connection: &mut sqlx::PgConnection,
    original: &SmsSubmission,
    state: &SmsState,
) -> Result<(), cdma_common::error::Error> {
    if let Some(report) = delivery_report(original, state) {
        sqlx::query("INSERT INTO smsc.sms_submissions (sms_id,originating_number,destination_number,text,originating_subscriber_id,destination_subscriber_id,teleservice_id,metadata) VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING")
            .bind(report.sms_id).bind(report.originating_number).bind(report.destination_number).bind(report.text).bind(report.originating_subscriber_id).bind(report.destination_subscriber_id).bind(report.teleservice_id.map(i32::from)).bind(serde_json::to_value(report.metadata)?).execute(connection).await?;
    }
    Ok(())
}
