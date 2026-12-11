BEGIN;
DROP TABLE IF EXISTS myrmeon_journal.journal_history;
ALTER TABLE myrmeon_journal.journal_streams DROP COLUMN IF EXISTS chain_version;
ALTER TABLE myrmeon_journal.journal_streams DROP COLUMN IF EXISTS prefix_digest;
ALTER TABLE myrmeon_journal.journal_events DROP COLUMN IF EXISTS prefix_digest;
COMMIT;
