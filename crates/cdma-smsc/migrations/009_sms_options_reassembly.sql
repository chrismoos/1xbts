SET search_path = smsc;

ALTER TABLE sms_submissions ADD COLUMN metadata JSONB NOT NULL DEFAULT '{}';
ALTER TABLE sms_delivery_attempts ADD COLUMN segments_delivered INTEGER NOT NULL DEFAULT 0 CHECK (segments_delivered >= 0);
CREATE TABLE sms_reassembly (
    source TEXT NOT NULL,
    destination TEXT NOT NULL,
    concat_ref INTEGER NOT NULL,
    total SMALLINT NOT NULL CHECK (total BETWEEN 1 AND 255),
    sequence SMALLINT NOT NULL CHECK (sequence BETWEEN 1 AND total),
    message JSONB NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (source, destination, concat_ref, sequence)
);
CREATE INDEX sms_reassembly_age ON sms_reassembly (received_at);
CREATE UNIQUE INDEX sms_ack_once ON sms_submissions ((metadata->>'ack_of_sms_id'))
    WHERE metadata->>'ack_of_sms_id' IS NOT NULL;
CREATE TABLE sms_reassembly_completed (
    source TEXT NOT NULL,
    destination TEXT NOT NULL,
    concat_ref INTEGER NOT NULL,
    sequence SMALLINT NOT NULL,
    fingerprint TEXT NOT NULL,
    sms_id UUID NOT NULL REFERENCES sms_submissions(sms_id) ON DELETE CASCADE,
    completed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (source, destination, concat_ref, sequence)
);
CREATE INDEX sms_reassembly_completed_age ON sms_reassembly_completed (completed_at);
