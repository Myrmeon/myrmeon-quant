ALTER TABLE myrmeon_journal.journal_events ADD COLUMN IF NOT EXISTS prefix_digest text;
ALTER TABLE myrmeon_journal.journal_streams ADD COLUMN IF NOT EXISTS prefix_digest text;
ALTER TABLE myrmeon_journal.journal_streams ADD COLUMN IF NOT EXISTS chain_version smallint;

CREATE TABLE IF NOT EXISTS myrmeon_journal.journal_history (
    stream_id text PRIMARY KEY,
    chain_version smallint NOT NULL CHECK (chain_version = 1),
    history_generation text NOT NULL CHECK (length(history_generation) = 64),
    base_epoch bigint NOT NULL CHECK (base_epoch >= 0),
    base_prefix bigint NOT NULL CHECK (base_prefix >= 0),
    base_event_id text NOT NULL CHECK (length(base_event_id) = 64),
    base_envelope_digest text NOT NULL CHECK (length(base_envelope_digest) = 64),
    base_prefix_digest text NOT NULL CHECK (length(base_prefix_digest) = 64),
    admitted_at timestamptz NOT NULL DEFAULT now()
);
