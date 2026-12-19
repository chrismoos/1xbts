CREATE TYPE cnir_mode AS ENUM
    ('not_authorized', 'allowed_default', 'restricted_default', 'permanently_restricted');
CREATE TYPE forwarding_condition AS ENUM ('unconditional', 'busy', 'no_answer');
CREATE TYPE origination_restriction AS ENUM ('unrestricted', 'denied', 'single_number');

CREATE TABLE subscriber_service_profile (
    subscriber_id UUID PRIMARY KEY REFERENCES subscribers(subscriber_id) ON DELETE CASCADE,
    call_waiting_authorized BOOLEAN NOT NULL DEFAULT TRUE,
    call_waiting_active BOOLEAN NOT NULL DEFAULT TRUE,
    three_way_calling_authorized BOOLEAN NOT NULL DEFAULT TRUE,
    cnip_authorized BOOLEAN NOT NULL DEFAULT TRUE,
    cnap_authorized BOOLEAN NOT NULL DEFAULT TRUE,
    cnir_mode cnir_mode NOT NULL DEFAULT 'allowed_default',
    do_not_disturb BOOLEAN NOT NULL DEFAULT FALSE,
    termination_denied BOOLEAN NOT NULL DEFAULT FALSE,
    origination_restriction origination_restriction NOT NULL DEFAULT 'unrestricted',
    origination_single_number TEXT NULL
        CHECK (origination_single_number IS NULL OR origination_single_number ~ '^[0-9]{1,32}$'),
    voicemail_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    caller_id_name TEXT NULL
        CHECK (caller_id_name IS NULL OR char_length(caller_id_name) BETWEEN 1 AND 32),
    message_waiting_count SMALLINT NOT NULL DEFAULT 0
        CHECK (message_waiting_count BETWEEN 0 AND 255),
    message_waiting_notified SMALLINT NULL
        CHECK (message_waiting_notified IS NULL OR message_waiting_notified BETWEEN 0 AND 255),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT origination_single_number_set
        CHECK (origination_restriction <> 'single_number' OR origination_single_number IS NOT NULL)
);

CREATE TABLE subscriber_call_forwarding (
    subscriber_id UUID NOT NULL REFERENCES subscribers(subscriber_id) ON DELETE CASCADE,
    condition forwarding_condition NOT NULL,
    authorized BOOLEAN NOT NULL DEFAULT TRUE,
    active BOOLEAN NOT NULL DEFAULT FALSE,
    forward_to TEXT NULL CHECK (forward_to IS NULL OR forward_to ~ '^[0-9]{1,32}$'),
    to_voicemail BOOLEAN NOT NULL DEFAULT FALSE,
    no_answer_seconds SMALLINT NULL
        CHECK (no_answer_seconds IS NULL OR no_answer_seconds BETWEEN 5 AND 120),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (subscriber_id, condition),
    CHECK (NOT active OR to_voicemail OR forward_to IS NOT NULL)
);
