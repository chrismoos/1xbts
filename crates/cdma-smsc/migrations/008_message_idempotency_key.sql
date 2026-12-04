ALTER TABLE sms_submissions
    ADD COLUMN message_idempotency_key TEXT
    CHECK (message_idempotency_key IS NULL OR message_idempotency_key <> '');

CREATE UNIQUE INDEX idx_sms_message_idempotency_key
    ON sms_submissions (
        originating_number,
        destination_number,
        destination_esn,
        destination_imsi,
        message_idempotency_key
    ) NULLS NOT DISTINCT
    WHERE message_idempotency_key IS NOT NULL;
