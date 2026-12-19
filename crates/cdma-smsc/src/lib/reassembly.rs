use crate::{
    model::{SmsMetadata, SmsState, SmsSubmission},
    repository::PostgresSmscRepository,
};
use cdma_common::{error::Error, sms::udh::ConcatInfo};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReassemblyPart {
    pub source: String,
    pub destination: String,
    pub concat: ConcatInfo,
    pub text: String,
    pub raw_user_data: Option<Vec<u8>>,
    pub teleservice_id: Option<u16>,
    pub metadata: SmsMetadata,
    pub originating_subscriber_id: Option<Uuid>,
    pub from_interconnect: bool,
    pub received_at: DateTime<Utc>,
}
pub struct Intake {
    pub sms_id: Uuid,
    pub accepted: bool,
    pub submission: Option<SmsSubmission>,
}
impl ReassemblyPart {
    fn fingerprint(&self) -> Result<String, Error> {
        Ok(serde_json::to_string(&(
            &self.text,
            &self.raw_user_data,
            self.teleservice_id,
            self.concat.total,
            &self.metadata.options,
            self.metadata.mo_encoding,
            self.from_interconnect,
        ))?)
    }
    fn provisional_id(&self) -> Uuid {
        Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            format!(
                "{}\0{}\0{}",
                self.source, self.destination, self.concat.reference
            )
            .as_bytes(),
        )
    }
}
fn assemble(parts: &[ReassemblyPart]) -> Result<SmsSubmission, Error> {
    let first = parts
        .iter()
        .min_by_key(|part| part.concat.sequence)
        .ok_or("No SMS parts")?;
    let ordered: BTreeMap<_, _> = parts
        .iter()
        .map(|part| (part.concat.sequence, part))
        .collect();
    let mut text = String::new();
    let mut bytes = Vec::new();
    let mut missing = false;
    for sequence in 1..=first.concat.total {
        match ordered.get(&sequence) {
            Some(part) => {
                text.push_str(&part.text);
                if let Some(raw) = &part.raw_user_data {
                    bytes.extend(raw);
                }
            }
            None => {
                missing = true;
                text.push_str("[...]");
            }
        }
    }
    let binary = parts.iter().any(|part| part.raw_user_data.is_some());
    let mut metadata = first.metadata.clone();
    metadata.options.header_ind = false;
    Ok(SmsSubmission {
        sms_id: Uuid::new_v4(),
        message_idempotency_key: None,
        originating_number: first.source.clone(),
        destination_number: Some(first.destination.clone()),
        destination_esn: None,
        destination_imsi: None,
        originating_subscriber_id: first.originating_subscriber_id,
        destination_subscriber_id: None,
        text,
        state: if binary && missing {
            SmsState::Failed
        } else {
            SmsState::Accepted
        },
        failure_reason: (binary && missing).then(|| "Incomplete multipart binary SMS".into()),
        created_at: first.received_at,
        updated_at: Utc::now(),
        teleservice_id: first.teleservice_id,
        raw_user_data: binary.then_some(bytes),
        from_interconnect: first.from_interconnect,
        metadata,
    })
}
async fn read_parts(
    connection: &mut PgConnection,
    source: &str,
    destination: &str,
    reference: u16,
) -> Result<Vec<ReassemblyPart>, Error> {
    let values=sqlx::query_scalar::<_,serde_json::Value>("SELECT message FROM smsc.sms_reassembly WHERE source=$1 AND destination=$2 AND concat_ref=$3 ORDER BY sequence").bind(source).bind(destination).bind(i32::from(reference)).fetch_all(connection).await?;
    values
        .into_iter()
        .map(|value| serde_json::from_value(value).map_err(Into::into))
        .collect()
}
async fn insert_submission(
    connection: &mut PgConnection,
    message: &SmsSubmission,
) -> Result<(), Error> {
    sqlx::query("INSERT INTO smsc.sms_submissions (sms_id,originating_number,destination_number,text,originating_subscriber_id,destination_subscriber_id,state,failure_reason,created_at,updated_at,teleservice_id,raw_user_data,from_interconnect,metadata) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)")
        .bind(message.sms_id).bind(&message.originating_number).bind(&message.destination_number).bind(&message.text).bind(message.originating_subscriber_id).bind(message.destination_subscriber_id).bind(message.state.as_str()).bind(&message.failure_reason).bind(message.created_at).bind(message.updated_at).bind(message.teleservice_id.map(i32::from)).bind(&message.raw_user_data).bind(message.from_interconnect).bind(serde_json::to_value(&message.metadata)?).execute(connection).await?;
    Ok(())
}
async fn lock(
    connection: &mut PgConnection,
    source: &str,
    destination: &str,
    reference: u16,
) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(serde_json::to_string(&(source, destination, reference))?)
        .execute(connection)
        .await?;
    Ok(())
}
async fn complete(
    connection: &mut PgConnection,
    parts: &[ReassemblyPart],
) -> Result<SmsSubmission, Error> {
    let message = assemble(parts)?;
    insert_submission(connection, &message).await?;
    crate::acknowledgment::persist_report(connection, &message, &message.state).await?;
    for part in parts {
        sqlx::query("INSERT INTO smsc.sms_reassembly_completed (source,destination,concat_ref,sequence,fingerprint,sms_id) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (source,destination,concat_ref,sequence) DO UPDATE SET fingerprint=EXCLUDED.fingerprint,sms_id=EXCLUDED.sms_id,completed_at=NOW()")
            .bind(&part.source).bind(&part.destination).bind(i32::from(part.concat.reference)).bind(i16::from(part.concat.sequence)).bind(part.fingerprint()?).bind(message.sms_id).execute(&mut *connection).await?;
    }
    let first = parts.first().ok_or("No SMS parts")?;
    sqlx::query(
        "DELETE FROM smsc.sms_reassembly WHERE source=$1 AND destination=$2 AND concat_ref=$3",
    )
    .bind(&first.source)
    .bind(&first.destination)
    .bind(i32::from(first.concat.reference))
    .execute(connection)
    .await?;
    Ok(message)
}
impl PostgresSmscRepository {
    fn publish_reassembly(&self, message: &SmsSubmission) {
        self.publish_sms_event(message, cdma_events::proto::SmsEventKind::Reassembled);
        if let Some(kind) = crate::events::terminal_kind(message) {
            self.publish_sms_event(message, kind);
        }
    }

    pub(super) async fn ingest_part(&self, part: ReassemblyPart) -> Result<Intake, Error> {
        part.concat.validate()?;
        let mut tx = self.pool.begin().await?;
        lock(
            &mut tx,
            &part.source,
            &part.destination,
            part.concat.reference,
        )
        .await?;
        let mut parts = read_parts(
            &mut tx,
            &part.source,
            &part.destination,
            part.concat.reference,
        )
        .await?;
        let flushed = if parts
            .iter()
            .any(|old| old.concat.total != part.concat.total)
        {
            let message = complete(&mut tx, &parts).await?;
            parts.clear();
            Some(message)
        } else {
            None
        };
        let previous=sqlx::query("SELECT fingerprint,sms_id FROM smsc.sms_reassembly_completed WHERE source=$1 AND destination=$2 AND concat_ref=$3 AND sequence=$4")
            .bind(&part.source).bind(&part.destination).bind(i32::from(part.concat.reference)).bind(i16::from(part.concat.sequence)).fetch_optional(&mut *tx).await?;
        if let Some(previous) = previous {
            if previous.try_get::<String, _>("fingerprint")? == part.fingerprint()? {
                return Ok(Intake {
                    sms_id: previous.try_get("sms_id")?,
                    accepted: false,
                    submission: None,
                });
            }
            sqlx::query("DELETE FROM smsc.sms_reassembly_completed WHERE source=$1 AND destination=$2 AND concat_ref=$3").bind(&part.source).bind(&part.destination).bind(i32::from(part.concat.reference)).execute(&mut *tx).await?;
        }
        if parts.iter().any(|old| {
            old.teleservice_id != part.teleservice_id
                || old.metadata.mo_encoding != part.metadata.mo_encoding
                || old.from_interconnect != part.from_interconnect
                || old.originating_subscriber_id != part.originating_subscriber_id
                || old.raw_user_data.is_some() != part.raw_user_data.is_some()
        }) {
            return Err("Conflicting multipart SMS metadata".into());
        }
        if let Some(old) = parts
            .iter()
            .find(|old| old.concat.sequence == part.concat.sequence)
        {
            if old.fingerprint()? != part.fingerprint()? {
                return Err("Conflicting multipart SMS part".into());
            }
            return Ok(Intake {
                sms_id: part.provisional_id(),
                accepted: false,
                submission: None,
            });
        }
        sqlx::query("INSERT INTO smsc.sms_reassembly (source,destination,concat_ref,total,sequence,message,received_at) VALUES ($1,$2,$3,$4,$5,$6,$7)")
            .bind(&part.source).bind(&part.destination).bind(i32::from(part.concat.reference)).bind(i16::from(part.concat.total)).bind(i16::from(part.concat.sequence)).bind(serde_json::to_value(&part)?).bind(part.received_at).execute(&mut *tx).await?;
        let provisional = part.provisional_id();
        parts.push(part);
        let submission = if parts.len() == usize::from(parts[0].concat.total) {
            Some(complete(&mut tx, &parts).await?)
        } else {
            None
        };
        tx.commit().await?;
        if let Some(message) = &flushed {
            self.publish_reassembly(message);
        }
        if let Some(message) = &submission {
            self.publish_reassembly(message);
        }
        Ok(Intake {
            sms_id: submission
                .as_ref()
                .map_or(provisional, |message| message.sms_id),
            accepted: true,
            submission,
        })
    }
    pub(super) async fn flush_parts(
        &self,
        older_than: DateTime<Utc>,
    ) -> Result<Vec<SmsSubmission>, Error> {
        let groups=sqlx::query("SELECT source,destination,concat_ref FROM smsc.sms_reassembly GROUP BY source,destination,concat_ref HAVING MIN(received_at)<$1 ORDER BY MIN(received_at) LIMIT 100").bind(older_than).fetch_all(&self.pool).await?;
        let mut messages = Vec::new();
        for group in groups {
            let source: String = group.try_get("source")?;
            let destination: String = group.try_get("destination")?;
            let reference = u16::try_from(group.try_get::<i32, _>("concat_ref")?)?;
            let mut tx = self.pool.begin().await?;
            lock(&mut tx, &source, &destination, reference).await?;
            let parts = read_parts(&mut tx, &source, &destination, reference).await?;
            if parts.iter().any(|part| part.received_at < older_than) {
                messages.push(complete(&mut tx, &parts).await?);
            }
            tx.commit().await?;
        }
        sqlx::query("DELETE FROM smsc.sms_reassembly_completed WHERE completed_at<$1")
            .bind(older_than)
            .execute(&self.pool)
            .await?;
        for message in &messages {
            self.publish_reassembly(message);
        }
        Ok(messages)
    }
}
