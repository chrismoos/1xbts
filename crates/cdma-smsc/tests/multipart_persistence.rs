use cdma_common::sms::{MsgEncoding, TELESERVICE_WEMT, udh::ConcatInfo};
use cdma_smsc::{
    model::{SmsDestination, SmsMetadata, SmsState},
    reassembly::ReassemblyPart,
    repository::{
        CreateSubmissionOptions, DeliveryCompletion, PostgresSmscRepository, SmscRepository,
    },
};
use chrono::{Duration, Utc};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

struct Database {
    admin: PgPool,
    pool: PgPool,
    name: String,
}
impl Database {
    async fn new() -> Self {
        let db = Self::empty().await;
        db.repository().run_migrations().await.unwrap();
        db
    }
    async fn empty() -> Self {
        let dsn = std::env::var("SMSC_TEST_DSN").expect("set SMSC_TEST_DSN");
        let admin = PgPoolOptions::new().connect(&dsn).await.unwrap();
        let name = format!("smsc_multipart_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await
            .unwrap();
        let (base, _) = dsn.rsplit_once('/').unwrap();
        let pool = PgPoolOptions::new()
            .after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::query("SET search_path TO smsc, public")
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&format!("{base}/{name}"))
            .await
            .unwrap();
        sqlx::query("CREATE SCHEMA smsc")
            .execute(&pool)
            .await
            .unwrap();
        Self { admin, pool, name }
    }
    fn repository(&self) -> PostgresSmscRepository {
        PostgresSmscRepository::new(self.pool.clone())
    }
    async fn close(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {}", self.name))
            .execute(&self.admin)
            .await
            .unwrap();
        self.admin.close().await;
    }
}
fn part(reference: u16, sequence: u8, text: &str) -> ReassemblyPart {
    ReassemblyPart {
        source: "1000".into(),
        destination: "1001".into(),
        concat: ConcatInfo {
            reference,
            total: 3,
            sequence,
        },
        text: text.into(),
        raw_user_data: None,
        teleservice_id: Some(TELESERVICE_WEMT),
        metadata: SmsMetadata {
            mo_encoding: Some(MsgEncoding::Unicode.code()),
            ..Default::default()
        },
        originating_subscriber_id: None,
        from_interconnect: false,
        received_at: Utc::now(),
    }
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn reassembly_survives_reconnect_reorders_and_deduplicates_parts() {
    let db = Database::new().await;
    let first = part(17, 1, "Zażółć ");
    let last = part(17, 3, " 😀");
    assert!(
        db.repository()
            .accept_part(last.clone())
            .await
            .unwrap()
            .submission
            .is_none()
    );
    assert!(!db.repository().accept_part(last).await.unwrap().accepted);
    db.repository().accept_part(first.clone()).await.unwrap();
    let complete = db
        .repository()
        .accept_part(part(17, 2, "你好"))
        .await
        .unwrap()
        .submission
        .unwrap();
    assert_eq!(complete.text, "Zażółć 你好 😀");
    assert_eq!(complete.state, SmsState::Accepted);
    assert!(!complete.metadata.options.header_ind);
    let repeated = db.repository().accept_part(first).await.unwrap();
    assert!(!repeated.accepted);
    assert_eq!(repeated.sms_id, complete.sms_id);
    assert!(
        db.repository()
            .flush_reassembly(Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn incomplete_text_marks_missing_parts_and_binary_is_not_delivered_corrupt() {
    let db = Database::new().await;
    let mut text = part(18, 2, "middle");
    text.received_at -= Duration::minutes(5);
    db.repository().accept_part(text).await.unwrap();
    let mut binary = part(19, 1, "");
    binary.raw_user_data = Some(vec![0, 255]);
    binary.metadata.options.delivery_ack_requested = true;
    binary.metadata.options.origin_message_id = Some(42);
    binary.received_at -= Duration::minutes(5);
    db.repository().accept_part(binary).await.unwrap();
    let flushed = db
        .repository()
        .flush_reassembly(Utc::now() - Duration::minutes(3))
        .await
        .unwrap();
    assert_eq!(flushed.len(), 2);
    assert!(
        flushed.iter().any(
            |message| message.text == "[...]middle[...]" && message.state == SmsState::Accepted
        )
    );
    assert!(
        flushed
            .iter()
            .any(|message| message.raw_user_data.is_some() && message.state == SmsState::Failed)
    );
    assert!(
        db.repository()
            .flush_reassembly(Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    let (messages, _) = db
        .repository()
        .list_submissions(10, 0, None, None, None, None, None)
        .await
        .unwrap();
    let reports: Vec<_> = messages
        .iter()
        .filter(|message| message.metadata.mt_message_type == 4)
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].destination_number.as_deref(), Some("1000"));
    assert_eq!(reports[0].metadata.options.origin_message_id, Some(42));
    assert_eq!(
        reports[0]
            .metadata
            .options
            .message_status
            .unwrap()
            .error_class,
        3
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn retry_progress_and_delivery_reports_commit_once() {
    let db = Database::new().await;
    let repo = db.repository();
    let mut metadata = SmsMetadata {
        mt_segments_total: Some(3),
        ..Default::default()
    };
    metadata.options.delivery_ack_requested = true;
    metadata.options.origin_message_id = Some(42);
    let message = repo
        .create_submission(
            "1000",
            SmsDestination::PhoneNumber("1001".into()),
            "long message",
            None,
            None,
            CreateSubmissionOptions {
                metadata: Some(&metadata),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let attempt = repo
        .claim_delivery(message.sms_id, None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        repo.record_segment_progress(message.sms_id, attempt.sms_delivery_attempt_id, 1)
            .await
            .unwrap()
    );
    assert!(
        !repo
            .record_segment_progress(message.sms_id, attempt.sms_delivery_attempt_id, 1)
            .await
            .unwrap()
    );
    assert_eq!(
        db.repository()
            .get_submission(message.sms_id)
            .await
            .unwrap()
            .unwrap()
            .metadata
            .mt_segments_done,
        1
    );

    assert!(
        repo.finish_delivery_progress(
            message.sms_id,
            attempt.sms_delivery_attempt_id,
            DeliveryCompletion::Delivered,
            1
        )
        .await
        .is_err()
    );
    assert!(
        repo.finish_delivery_progress(
            message.sms_id,
            attempt.sms_delivery_attempt_id,
            DeliveryCompletion::Retry(None),
            1
        )
        .await
        .unwrap()
    );
    let retry = db
        .repository()
        .claim_delivery(message.sms_id, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        repo.get_submission(message.sms_id)
            .await
            .unwrap()
            .unwrap()
            .metadata
            .mt_segments_done,
        1
    );
    assert!(
        !repo
            .finish_delivery_progress(
                message.sms_id,
                attempt.sms_delivery_attempt_id,
                DeliveryCompletion::Delivered,
                2
            )
            .await
            .unwrap()
    );
    assert!(
        repo.finish_delivery_progress(
            message.sms_id,
            retry.sms_delivery_attempt_id,
            DeliveryCompletion::Delivered,
            2
        )
        .await
        .unwrap()
    );
    assert!(
        !repo
            .finish_delivery_progress(
                message.sms_id,
                retry.sms_delivery_attempt_id,
                DeliveryCompletion::Delivered,
                2
            )
            .await
            .unwrap()
    );
    let stored = repo.get_submission(message.sms_id).await.unwrap().unwrap();
    assert_eq!(
        (stored.state, stored.metadata.mt_segments_done),
        (SmsState::Delivered, 3)
    );
    let reports: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT metadata FROM smsc.sms_submissions WHERE metadata->>'ack_of_sms_id'=$1",
    )
    .bind(message.sms_id.to_string())
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["options"]["origin_message_id"], 42);
    assert_eq!(reports[0]["options"]["message_status"]["code"], 2);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn deferred_messages_wait_and_expiry_reports_once() {
    let db = Database::new().await;
    let repo = db.repository();
    let mut metadata = SmsMetadata {
        not_before: Some(Utc::now() + Duration::minutes(1)),
        expires_at: Some(Utc::now() + Duration::minutes(2)),
        ..Default::default()
    };
    metadata.options.delivery_ack_requested = true;
    metadata.options.origin_message_id = Some(43);
    let message = repo
        .create_submission(
            "1000",
            SmsDestination::PhoneNumber("1001".into()),
            "scheduled",
            None,
            None,
            CreateSubmissionOptions {
                metadata: Some(&metadata),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        repo.claim_delivery(message.sms_id, None)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        repo.expire_due(Utc::now() + Duration::minutes(3))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        repo.expire_due(Utc::now() + Duration::minutes(3))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        repo.get_submission(message.sms_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        SmsState::Expired
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn mo_wap_is_stored_without_dispatch_and_scpt_results_are_readable() {
    use cdma_common::sms::{BearerData, MessageType, bearer::CategoryProgramResult};
    use cdma_smsc::{
        proto::{MoSmsFingerprint, SubmitMoRequest, smsc_service_server::SmscService},
        service::SmscServiceImpl,
    };
    use std::sync::Arc;
    let db = Database::new().await;
    let repository = Arc::new(db.repository());
    let service = SmscServiceImpl::new(repository.clone());
    let request = SubmitMoRequest {
        originating_number: "1000".into(),
        destination_number: "".into(),
        text: "".into(),
        teleservice_id: Some(u32::from(cdma_common::sms::TELESERVICE_WAP)),
        raw_user_data: Some(vec![0, 1, 0, 0, 0, 0, 0, 9]),
        fingerprint: Some(MoSmsFingerprint {
            teleservice_id: u32::from(cdma_common::sms::TELESERVICE_WAP),
            message_type: 2,
            message_id: 7,
        }),
        bearer_message_type: 2,
        ..Default::default()
    };
    let explicit_expiry = Utc::now() + Duration::minutes(10);
    let explicit = service
        .submit_mo(tonic::Request::new(SubmitMoRequest {
            options: Some(cdma_smsc::proto::BearerOptions {
                expires_at: Some(prost_types::Timestamp {
                    seconds: explicit_expiry.timestamp(),
                    nanos: explicit_expiry.timestamp_subsec_nanos() as i32,
                }),
                ..Default::default()
            }),
            fingerprint: Some(MoSmsFingerprint {
                message_id: 9,
                ..request.fingerprint.clone().unwrap()
            }),
            ..request.clone()
        }))
        .await
        .unwrap()
        .into_inner();
    let explicit = repository
        .get_submission(Uuid::parse_str(&explicit.sms_id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(explicit.metadata.expires_at, Some(explicit_expiry));
    let result = service
        .submit_mo(tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner();
    let id = Uuid::parse_str(&result.sms_id).unwrap();
    let stored = repository.get_submission(id).await.unwrap().unwrap();
    assert!(stored.metadata.store_only);
    assert!(stored.metadata.expires_at.is_some());
    assert_eq!(stored.raw_user_data, Some(vec![0, 1, 0, 0, 0, 0, 0, 9]));
    assert!(repository.claim_delivery(id, None).await.unwrap().is_none());
    assert_eq!(
        repository
            .expire_due(Utc::now() + Duration::minutes(2))
            .await
            .unwrap()
            .len(),
        1
    );
    let bearer = BearerData {
        message_type: Some(MessageType::Submit),
        message_id: 8,
        category_program_results: vec![CategoryProgramResult {
            category: 0x1001,
            result: 0,
        }],
        ..Default::default()
    };
    let result = service
        .submit_mo(tonic::Request::new(SubmitMoRequest {
            originating_number: "1000".into(),
            fingerprint: Some(MoSmsFingerprint {
                teleservice_id: u32::from(cdma_common::sms::TELESERVICE_SCPT),
                message_type: 2,
                message_id: 8,
            }),
            bearer_message_type: 2,
            raw_bearer_data: bearer.encode().unwrap(),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    let result = repository
        .get_submission(Uuid::parse_str(&result.sms_id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.text, "category 0x1001: success");
    assert!(result.metadata.store_only);
    assert!(result.failure_reason.is_none());
    db.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn reusing_a_reference_with_a_new_part_count_flushes_the_incomplete_set() {
    let db = Database::new().await;
    db.repository()
        .accept_part(part(51, 1, "Old"))
        .await
        .unwrap();
    let mut first = part(51, 1, "New ");
    first.concat.total = 2;
    assert!(
        db.repository()
            .accept_part(first.clone())
            .await
            .unwrap()
            .accepted
    );
    let (stored, _) = db
        .repository()
        .list_submissions(10, 0, None, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].text, "Old[...][...]");
    let mut last = part(51, 2, "message");
    last.concat.total = 2;
    let new = db
        .repository()
        .accept_part(last)
        .await
        .unwrap()
        .submission
        .unwrap();
    assert_eq!(new.text, "New message");
    assert_ne!(new.sms_id, stored[0].sms_id);
    let duplicate = db.repository().accept_part(first).await.unwrap();
    assert!(!duplicate.accepted);
    assert_eq!(duplicate.sms_id, new.sms_id);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn committed_sms_lifecycle_events_include_progress_and_terminal_outcomes() {
    use cdma_events::proto::{SmsEventKind, network_event::Body};
    let db = Database::new().await;
    let publisher = cdma_events::EventPublisher::in_memory(32);
    let repository = db.repository().with_events(publisher.clone());
    let metadata = SmsMetadata {
        mt_segments_total: Some(2),
        ..Default::default()
    };
    let message = repository
        .create_submission(
            "1000",
            SmsDestination::PhoneNumber("1001".into()),
            "message",
            None,
            None,
            CreateSubmissionOptions {
                metadata: Some(&metadata),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let attempt = repository
        .claim_delivery(message.sms_id, None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        repository
            .record_segment_progress(message.sms_id, attempt.sms_delivery_attempt_id, 1)
            .await
            .unwrap()
    );
    assert!(
        !repository
            .record_segment_progress(message.sms_id, attempt.sms_delivery_attempt_id, 1)
            .await
            .unwrap()
    );
    assert!(
        repository
            .finish_delivery_progress(
                message.sms_id,
                attempt.sms_delivery_attempt_id,
                DeliveryCompletion::Delivered,
                2
            )
            .await
            .unwrap()
    );
    assert!(
        !repository
            .finish_delivery_progress(
                message.sms_id,
                attempt.sms_delivery_attempt_id,
                DeliveryCompletion::Delivered,
                2
            )
            .await
            .unwrap()
    );
    let events: Vec<_> = publisher
        .drain_published()
        .into_iter()
        .map(|event| {
            let Some(Body::Smsc(event)) = event.body else {
                panic!("SMSC event body")
            };
            event
        })
        .collect();
    assert_eq!(
        events.iter().map(|event| event.kind()).collect::<Vec<_>>(),
        [
            SmsEventKind::Accepted,
            SmsEventKind::SegmentDelivered,
            SmsEventKind::SegmentDelivered,
            SmsEventKind::Delivered
        ]
    );
    assert_eq!(events[1].segment, 1);
    assert_eq!(events[2].segment, 2);
    assert_eq!(events[3].segment, 2);
    assert!(
        events
            .iter()
            .all(|event| event.sms_id == message.sms_id.to_string())
    );

    let mut binary = part(99, 1, "");
    binary.raw_user_data = Some(vec![0, 255]);
    binary.received_at -= Duration::minutes(5);
    repository.accept_part(binary).await.unwrap();
    repository
        .flush_reassembly(Utc::now() - Duration::minutes(3))
        .await
        .unwrap();
    let kinds: Vec<_> = publisher
        .drain_published()
        .into_iter()
        .filter_map(|event| match event.body {
            Some(Body::Smsc(event)) => Some(event.kind()),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, [SmsEventKind::Reassembled, SmsEventKind::Failed]);
    db.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn populated_database_upgrades_from_previous_migrations_without_losing_messages() {
    use sqlx::migrate::Migrate;
    let db = Database::empty().await;
    let mut connection = db.pool.acquire().await.unwrap();
    connection.ensure_migrations_table().await.unwrap();
    for migration in sqlx::migrate!("./migrations")
        .iter()
        .filter(|migration| migration.version <= 7)
    {
        connection.apply(migration).await.unwrap();
    }
    let sms_id = Uuid::new_v4();
    let attempt_id = Uuid::new_v4();
    sqlx::query("INSERT INTO smsc.sms_submissions (sms_id,originating_number,destination_number,text) VALUES ($1,'1000','1001','existing message')")
        .bind(sms_id).execute(&mut *connection).await.unwrap();
    sqlx::query("INSERT INTO smsc.sms_delivery_attempts (sms_delivery_attempt_id,sms_id,state,target_subscriber_id) VALUES ($1,$2,'failed',$3)")
        .bind(attempt_id).bind(sms_id).bind(Uuid::new_v4()).execute(&mut *connection).await.unwrap();
    drop(connection);
    db.repository().run_migrations().await.unwrap();
    let message = db
        .repository()
        .get_submission(sms_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.text, "existing message");
    assert_eq!(message.metadata, SmsMetadata::default());
    let delivered: i32 = sqlx::query_scalar("SELECT segments_delivered FROM smsc.sms_delivery_attempts WHERE sms_delivery_attempt_id=$1")
        .bind(attempt_id).fetch_one(&db.pool).await.unwrap();
    assert_eq!(delivered, 0);
    assert_eq!(
        db.repository()
            .get_delivery_attempts(sms_id)
            .await
            .unwrap()
            .len(),
        1
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn handset_user_and_read_acknowledgments_match_the_originators_submit_id() {
    use cdma_common::sms::{BearerData, MessageType};
    use cdma_smsc::{
        proto::{MoSmsFingerprint, SubmitMoRequest, smsc_service_server::SmscService},
        service::SmscServiceImpl,
    };
    use std::sync::Arc;
    let db = Database::new().await;
    let repository = Arc::new(db.repository());
    let mut metadata = SmsMetadata::default();
    metadata.options.user_ack_requested = true;
    metadata.options.read_ack_requested = true;
    let original = repository
        .create_submission(
            "1000",
            SmsDestination::PhoneNumber("1001".into()),
            "你好 😀",
            None,
            None,
            CreateSubmissionOptions {
                metadata: Some(&metadata),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let built = cdma_smsc::mt_build::build_mt_segments(&original, &Default::default()).unwrap();
    let delivered_id = built.segments[0].message_id;
    let submitted_id = delivered_id.wrapping_add(1);
    metadata.options.origin_message_id = Some(submitted_id);
    metadata.mt_encoding = built.encoding.map(|encoding| encoding.code());
    metadata.mt_segments_total = Some(1);
    metadata.mt_segments = built.segments;
    repository
        .save_metadata(original.sms_id, &metadata)
        .await
        .unwrap();
    assert_eq!(
        repository
            .original_submit_id("1000", "1002", None, delivered_id, MessageType::ReadAck)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        repository
            .original_submit_id(
                "different sender",
                "1001",
                None,
                delivered_id,
                MessageType::ReadAck
            )
            .await
            .unwrap(),
        None
    );
    let service = SmscServiceImpl::new(repository.clone());
    for kind in [MessageType::UserAck, MessageType::ReadAck] {
        let bearer = BearerData {
            message_type: Some(kind),
            message_id: delivered_id,
            user_response_code: Some(7),
            ..Default::default()
        };
        let result = service
            .submit_mo(tonic::Request::new(SubmitMoRequest {
                originating_number: "1001".into(),
                destination_number: "1000".into(),
                bearer_message_type: kind as u32,
                raw_bearer_data: bearer.encode().unwrap(),
                fingerprint: Some(MoSmsFingerprint {
                    teleservice_id: u32::from(cdma_common::sms::TELESERVICE_WMT),
                    message_type: kind as u32,
                    message_id: u32::from(delivered_id),
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        let ack = repository
            .get_submission(Uuid::parse_str(&result.sms_id).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack.metadata.options.origin_message_id, Some(submitted_id));
        assert_eq!(ack.metadata.mt_message_type, kind as u8);
        let built = cdma_smsc::mt_build::build_mt_segments(&ack, &Default::default()).unwrap();
        let returned = BearerData::decode(&built.segments[0].bearer_data).unwrap();
        assert_eq!(returned.message_type, Some(kind));
        assert_eq!(returned.message_id, submitted_id);
        assert_eq!(returned.user_response_code, Some(7));
    }
    db.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn mt_preview_and_submission_use_the_same_message_overrides() {
    use cdma_smsc::{
        config::{ConcatPolicy, TextEncoding, TextOptions},
        delivery::DeliveryHub,
        dispatcher::Dispatcher,
        proto::{
            BearerOptions, PreviewMtEncodingRequest, SmsConcatMethod, SmsTextEncoding,
            SmsUnencodablePolicy, SubmitMtRequest, smsc_service_server::SmscService,
            submit_mt_request::Destination,
        },
        routing::Router,
        service::SmscServiceImpl,
    };
    use std::sync::Arc;
    let db = Database::new().await;
    let repository = Arc::new(db.repository());
    let settings = TextOptions {
        encoding: TextEncoding::Ascii,
        concat: ConcatPolicy::Off,
        ..Default::default()
    };
    let hlr = Arc::new(
        cdma_hlr::repository::GrpcHlrRepository::connect_lazy("http://127.0.0.1:1").unwrap(),
    );
    let dispatcher = Arc::new(
        Dispatcher::new(repository.clone(), Router::new(hlr), DeliveryHub::new())
            .with_settings(settings.clone()),
    );
    let service = SmscServiceImpl::with_dispatcher(repository.clone(), dispatcher);
    let text = "你好😀".repeat(25);
    let options = BearerOptions {
        text_encoding: Some(SmsTextEncoding::Unicode as i32),
        concat: Some(SmsConcatMethod::Header as i32),
        unencodable: Some(SmsUnencodablePolicy::Reject as i32),
        ..Default::default()
    };
    let preview_request = PreviewMtEncodingRequest {
        text: text.clone(),
        originating_number: "1000".into(),
        options: Some(options.clone()),
    };
    let preview = service
        .preview_mt_encoding(tonic::Request::new(preview_request.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(preview.encoding, u32::from(MsgEncoding::Unicode.code()));
    assert_eq!(preview.segments, 2);
    assert!(!preview.degraded);
    let result = service
        .submit_mt(tonic::Request::new(SubmitMtRequest {
            originating_number: "1000".into(),
            destination: Some(Destination::Imsi("310000000001234".into())),
            text: text.clone(),
            options: Some(options),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    let stored = repository
        .get_submission(Uuid::parse_str(&result.sms_id).unwrap())
        .await
        .unwrap()
        .unwrap();
    let built = cdma_smsc::mt_build::build_mt_segments(&stored, &settings).unwrap();
    assert_eq!(built.encoding.unwrap().code(), preview.encoding as u8);
    assert_eq!(built.segments.len(), preview.segments as usize);
    assert_eq!(
        stored.metadata.options.text_encoding,
        Some(TextEncoding::Unicode)
    );
    assert_eq!(stored.metadata.options.concat, Some(ConcatPolicy::Header));
    let error = service
        .preview_mt_encoding(tonic::Request::new(PreviewMtEncodingRequest {
            options: None,
            ..preview_request.clone()
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    let replaced = service
        .preview_mt_encoding(tonic::Request::new(PreviewMtEncodingRequest {
            text: "café 你好".into(),
            originating_number: "1000".into(),
            options: Some(BearerOptions {
                text_encoding: Some(SmsTextEncoding::Latin as i32),
                unencodable: Some(SmsUnencodablePolicy::Replace as i32),
                ..Default::default()
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(replaced.encoding, u32::from(MsgEncoding::Latin.code()));
    assert!(replaced.degraded);
    let profile_table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('smsc.sms_handset_profiles')::text")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(profile_table.is_none());
    db.close().await;
}
