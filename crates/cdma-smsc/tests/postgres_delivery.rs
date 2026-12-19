use cdma_smsc::model::{DeliveryAttemptState, SmsDestination, SmsState};
use cdma_smsc::repository::{
    CreateSubmissionOptions, DeliveryCompletion, PostgresSmscRepository, SmscRepository,
};
use sqlx::postgres::PgPoolOptions;

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn claims_and_outcomes_are_atomic_across_database_connections() {
    let admin_dsn = std::env::var("SMSC_TEST_DSN").expect("set SMSC_TEST_DSN");
    let admin = PgPoolOptions::new().connect(&admin_dsn).await.unwrap();
    let database = format!("smsc_delivery_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {database}"))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = admin_dsn.rsplit_once('/').expect("a database DSN");
    let dsn = format!("{base}/{database}");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("SET search_path TO smsc, public")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&dsn)
        .await
        .unwrap();
    let repository = PostgresSmscRepository::new(pool.clone());
    repository.run_migrations().await.unwrap();
    let submission = repository
        .create_submission(
            "1000",
            SmsDestination::PhoneNumber("1001".into()),
            "hello",
            None,
            None,
            CreateSubmissionOptions::default(),
        )
        .await
        .unwrap();
    let (first, duplicate) = tokio::join!(
        repository.claim_delivery(submission.sms_id, None),
        repository.claim_delivery(submission.sms_id, None),
    );
    let first = first.unwrap();
    let duplicate = duplicate.unwrap();
    assert_ne!(first.is_some(), duplicate.is_some());
    let attempt = first.or(duplicate).unwrap();
    let attempts = repository
        .get_delivery_attempts(submission.sms_id)
        .await
        .unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].state, DeliveryAttemptState::Paging);
    assert!(
        repository
            .finish_delivery(
                submission.sms_id,
                attempt.sms_delivery_attempt_id,
                DeliveryCompletion::Retry(Some("offline".into()))
            )
            .await
            .unwrap()
    );
    assert_eq!(
        repository
            .get_submission(submission.sms_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        SmsState::Accepted
    );
    assert_eq!(
        repository
            .get_delivery_attempts(submission.sms_id)
            .await
            .unwrap()[0]
            .state,
        DeliveryAttemptState::Failed
    );
    let retry = repository
        .claim_delivery(submission.sms_id, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retry.attempt_number, 2);
    assert!(
        !repository
            .finish_delivery(
                submission.sms_id,
                attempt.sms_delivery_attempt_id,
                DeliveryCompletion::Delivered
            )
            .await
            .unwrap()
    );
    assert_eq!(
        repository
            .get_submission(submission.sms_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        SmsState::Paging
    );
    assert!(
        repository
            .finish_delivery(
                submission.sms_id,
                retry.sms_delivery_attempt_id,
                DeliveryCompletion::Delivered
            )
            .await
            .unwrap()
    );
    assert!(
        !repository
            .finish_delivery(
                submission.sms_id,
                retry.sms_delivery_attempt_id,
                DeliveryCompletion::Retry(None)
            )
            .await
            .unwrap()
    );
    assert_eq!(
        repository
            .get_submission(submission.sms_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        SmsState::Delivered
    );
    let legacy = repository
        .create_submission(
            "1000",
            SmsDestination::PhoneNumber("1001".into()),
            "legacy retry",
            None,
            None,
            CreateSubmissionOptions::default(),
        )
        .await
        .unwrap();
    repository
        .claim_delivery(legacy.sms_id, None)
        .await
        .unwrap()
        .unwrap();
    repository
        .update_submission_state(legacy.sms_id, SmsState::Accepted, None)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../migrations/007_complete_retryable_attempts.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        repository
            .get_submission(legacy.sms_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        SmsState::Accepted
    );
    assert_eq!(
        repository
            .get_delivery_attempts(legacy.sms_id)
            .await
            .unwrap()[0]
            .state,
        DeliveryAttemptState::Failed
    );
    const SUBMIT_MESSAGE_TYPE: u8 = 0x02;
    let fingerprint = cdma_smsc::model::MoSmsFingerprint {
        teleservice_id: cdma_common::sms::TELESERVICE_WMT,
        message_type: SUBMIT_MESSAGE_TYPE,
        message_id: 7,
    };
    let (first_mo, repeated_mo) = tokio::join!(
        repository.create_or_get_recent_mo_submission(
            "1000",
            "1001",
            "retransmission",
            None,
            None,
            &fingerprint,
            Default::default(),
        ),
        repository.create_or_get_recent_mo_submission(
            "1000",
            "1001",
            "retransmission",
            None,
            None,
            &fingerprint,
            Default::default(),
        ),
    );
    let (first_mo, created) = first_mo.unwrap();
    let (repeated_mo, repeated_created) = repeated_mo.unwrap();
    assert_ne!(created, repeated_created);
    assert_eq!(first_mo.sms_id, repeated_mo.sms_id);
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {database}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
#[ignore = "requires SMSC_TEST_DSN with permission to create a temporary database"]
async fn mt_idempotency_is_atomic_scoped_and_preserves_delivery() {
    use std::sync::Arc;

    use cdma_smsc::proto::{SubmitMtRequest, smsc_service_server::SmscService, submit_mt_request};
    use cdma_smsc::service::SmscServiceImpl;
    use tonic::Request;

    let admin_dsn = std::env::var("SMSC_TEST_DSN").expect("set SMSC_TEST_DSN");
    let admin = PgPoolOptions::new().connect(&admin_dsn).await.unwrap();
    let database = format!("smsc_idempotency_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {database}"))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = admin_dsn.rsplit_once('/').unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("SET search_path TO smsc, public")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&format!("{base}/{database}"))
        .await
        .unwrap();
    let repository = Arc::new(PostgresSmscRepository::new(pool.clone()));
    repository.run_migrations().await.unwrap();
    let service = SmscServiceImpl::new(repository.clone());
    let request = SubmitMtRequest {
        originating_number: "1000".into(),
        destination: Some(submit_mt_request::Destination::Number("5912".into())),
        teleservice_id: Some(0x1004),
        raw_user_data: Some(vec![1, 2, 3]),
        message_idempotency_key: Some("mmsc.example.test-qf1234.1".into()),
        ..Default::default()
    };
    let mut retry_request = request.clone();
    retry_request.raw_user_data = Some(vec![2, 2, 3]);
    let (first, retry) = tokio::join!(
        service.submit_mt(Request::new(request.clone())),
        service.submit_mt(Request::new(retry_request.clone())),
    );
    let sms_id = first.unwrap().into_inner().sms_id;
    assert_eq!(sms_id, retry.unwrap().into_inner().sms_id);
    let sms_id = uuid::Uuid::parse_str(&sms_id).unwrap();
    let original = repository.get_submission(sms_id).await.unwrap().unwrap();
    assert_eq!(
        original.message_idempotency_key,
        request.message_idempotency_key
    );
    let attempt = repository
        .claim_delivery(sms_id, None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        repository
            .finish_delivery(
                sms_id,
                attempt.sms_delivery_attempt_id,
                DeliveryCompletion::Delivered
            )
            .await
            .unwrap()
    );
    let retry = service
        .submit_mt(Request::new(retry_request))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(retry.sms_id, sms_id.to_string());
    let existing = repository.get_submission(sms_id).await.unwrap().unwrap();
    assert_eq!(existing.state, SmsState::Delivered);
    assert_eq!(existing.raw_user_data, original.raw_user_data);
    assert_eq!(existing.created_at, original.created_at);
    assert!(
        repository
            .claim_delivery(sms_id, None)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        repository
            .get_delivery_attempts(sms_id)
            .await
            .unwrap()
            .len(),
        1
    );

    let mut other_sender = request.clone();
    other_sender.originating_number = "1001".into();
    let mut other_recipient = request.clone();
    other_recipient.destination = Some(submit_mt_request::Destination::Number("5913".into()));
    let mut imsi_recipient = request.clone();
    imsi_recipient.destination = Some(submit_mt_request::Destination::Imsi("5912".into()));
    let mut esn_recipient = request.clone();
    esn_recipient.destination = Some(submit_mt_request::Destination::Esn(5912));
    let mut other_key = request.clone();
    other_key.message_idempotency_key = Some("another-transaction".into());
    let mut unkeyed = request.clone();
    unkeyed.message_idempotency_key = None;
    let mut ids = std::collections::HashSet::from([sms_id.to_string()]);
    for different in [
        other_sender,
        other_recipient,
        imsi_recipient,
        esn_recipient,
        other_key,
        unkeyed.clone(),
        unkeyed,
    ] {
        let id = service
            .submit_mt(Request::new(different))
            .await
            .unwrap()
            .into_inner()
            .sms_id;
        assert!(ids.insert(id));
    }
    let mut invalid = request;
    invalid.message_idempotency_key = Some(String::new());
    assert_eq!(
        service
            .submit_mt(Request::new(invalid))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        repository
            .list_submissions(100, 0, None, None, None, None, None)
            .await
            .unwrap()
            .1,
        ids.len() as u32
    );

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {database}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
