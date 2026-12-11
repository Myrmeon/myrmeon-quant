-- Apply only to the operator-approved database as the dedicated Journal role.
-- Same idempotent DDL as runtime journal::ensure_schema. Keep historic identifiers.
BEGIN;
CREATE SCHEMA IF NOT EXISTS myrmeon_journal;
CREATE TABLE IF NOT EXISTS myrmeon_journal.journal_events (
    stream_id text NOT NULL,
    epoch bigint NOT NULL,
    sequence bigint NOT NULL,
    event_id text NOT NULL,
    event_type text NOT NULL,
    payload jsonb NOT NULL,
    logical_run text NOT NULL,
    auth_generation bigint NOT NULL,
    financial_revision bigint NOT NULL,
    recorded_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (stream_id, epoch, sequence)
);
CREATE TABLE IF NOT EXISTS myrmeon_journal.journal_streams (
    stream_id text NOT NULL,
    epoch bigint NOT NULL,
    PRIMARY KEY (stream_id, epoch),
    durable_prefix bigint NOT NULL,
    durable_digest text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);
COMMIT;
