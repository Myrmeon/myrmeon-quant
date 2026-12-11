-- myrmeon-identity-index/1 down migration (explicit rollback; never run automatically).
--
-- The identity index is additive and disposable: dropping it restores exactly the
-- pre-06b behaviour (Journal append + full replay), because journal_events and
-- journal_streams are the authority and were never modified by the index.
--
-- This migration never deletes Journal physical history, economic events, audit rows
-- or retention artifacts. After rollback, eviction/execution paths that would require
-- identity coverage stay disabled (fail closed) and the legacy full-replay reference
-- path remains valid.

DROP VIEW IF EXISTS myrmeon_journal.identity_coverage;
DROP TABLE IF EXISTS myrmeon_journal.identity_rows;
DROP TABLE IF EXISTS myrmeon_journal.identity_watermarks;
DROP TABLE IF EXISTS myrmeon_journal.identity_meta;
