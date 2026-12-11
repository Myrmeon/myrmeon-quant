-- myrmeon-identity-index/1 -- additive durable identity index for the existing myrmeon_journal
-- Journal database (R9 contract §06b, design/inputs/ISSUE4-IDENTITY.md).
--
-- This file is the single source of truth for the additive schema. The Journal embeds
-- it with include_str! and executes it ONLY when `identity_index.enabled = true`; the
-- disabled (default) path never creates, reads or writes these objects.
--
-- Additive-only contract:
--   * No existing journal table/column/index/primary key is altered.
--   * Every identity object is derived inside the same PostgreSQL transaction as the
--     journal_events + journal_streams append (journal.rs::persist_batch).
--   * Rollback is `DROP VIEW identity_coverage; DROP TABLE identity_watermarks,
--     identity_rows, identity_meta;` (down migration) and never touches journal_events /
--     journal_streams: the Journal remains the authority and full replay is unaffected.
--   * identity_rows.payload_digest is always a full canonical fact/report/proposal/event
--     digest, never a key-only hash (contract §06).
--   * identity_meta is the per-stream coverage row bound to the durable Journal head
--     (generation/anchor/chain). The identity_coverage view publishes that row under the
--     contract name.

CREATE TABLE IF NOT EXISTS myrmeon_journal.identity_meta (
    stream_id            text        PRIMARY KEY,
    index_version        integer     NOT NULL,
    generation           bigint      NOT NULL,
    coverage_epoch       bigint      NOT NULL,
    coverage_sequence    bigint      NOT NULL,
    coverage_event_id    text        NOT NULL,
    coverage_chain       text        NOT NULL,
    row_ordinal          bigint      NOT NULL,
    verified_at          timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS myrmeon_journal.identity_rows (
    stream_id            text        NOT NULL,
    class                text        NOT NULL,
    key_digest           text        NOT NULL,
    payload_digest       text        NOT NULL,
    key_text             text,
    order_ref            text,
    aux                  text,
    event_epoch          bigint      NOT NULL,
    event_sequence       bigint      NOT NULL,
    event_id             text        NOT NULL,
    row_ordinal          bigint      NOT NULL,
    chain_digest         text        NOT NULL,
    PRIMARY KEY (stream_id, class, key_digest)
);

-- Writer / client-namespace high-water rows are upserted in the append transaction.
-- v1 only populates WRITER (actual-writer facts are journaled); the CLIENT_NAMESPACE
-- lifetime remains resident because management opening allocations are not journaled
-- (ISSUE4 R5), so no client-namespace row may be trusted for reuse decisions.
CREATE TABLE IF NOT EXISTS myrmeon_journal.identity_watermarks (
    stream_id            text        NOT NULL,
    kind                 text        NOT NULL,
    owner                text        NOT NULL,
    high_water           bigint      NOT NULL,
    PRIMARY KEY (stream_id, kind, owner)
);

-- Contract-name coverage view over identity_meta (no duplicate state).
CREATE OR REPLACE VIEW myrmeon_journal.identity_coverage AS
    SELECT stream_id, index_version, generation, coverage_epoch, coverage_sequence,
           coverage_event_id, coverage_chain, row_ordinal, verified_at
    FROM myrmeon_journal.identity_meta;
