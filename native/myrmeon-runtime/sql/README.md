# Journal database migrations

The Journal initializes its tables in the configured PostgreSQL database. The schema name `myrmeon_journal` is shared by the Journal writer, recovery readers and the order-history view. The installation guide explains database provisioning and the migration guide explains which state to preserve when upgrading. [Install](../../../INSTALL.md) · [Migration](../../../docs/MIGRATION.md)

The SQL files in this directory extend the Journal schema for two optional features:

| Feature | Files | Purpose |
| --- | --- | --- |
| Durable identity index | `myrmeon-identity-index-1.up.sql` and `myrmeon-identity-index-1.down.sql` | Records identity proofs and coverage tied to the Journal head. The identity metadata, rows, watermarks and coverage view support qualified historical lookup and recovery paths. |
| Rolling Journal prefix | `myrmeon-journal-prefix-1.up.sql` and `myrmeon-journal-prefix-1.down.sql` | Stores a rolling history proof for eligible recovery and historical-order features. |

Both features are disabled by default. Their writes take part in the Journal append transaction when enabled. The authoritative financial events remain in the Journal. [Configuration, dependencies and costs](../../../docs/runtime-options.md)

For existing streams, verify the feature prerequisites and use the Journal's supported rebuild and verification paths with the required ownership and locks. Use a representative database copy to inspect coverage, query plans and append cost before an operational rollout. Manage rollback with the affected writer stopped and dependent recovery or eviction features disabled. Preserve the original Journal and verify the resulting configuration against the recovery requirements. [Operations and recovery](../../../docs/capabilities/Modes-and-operations.md)
