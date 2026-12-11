# Install this Myrmeon edition alongside an earlier installation

Use a separate program directory and a fresh private ConfigRoot for this edition. Follow [Install](../INSTALL.md) to verify the ZIP and initialize the new configuration. Use a fresh dedicated PostgreSQL database for connected Paper and Live. The installer leaves existing databases, credentials, lane state and previous program files in place.

## Keep your research workspace

Select your existing DataRoot to keep Markdown reports, research memory and user-authored Skills. Keep any raw data roots at their current paths. You can pass an existing storage settings file with `-StorageConfig` to the workspace setup and desktop launcher. This selects the file without rewriting it. Alternatively, configure the same roots in the new ConfigRoot.

Keep prior encoded catalogues, grant and approval documents, prepared lanes, strategy checkpoints, Journal records and datasets with the installation that produced them. Use this edition’s configuration examples and register compatible sources in its new research catalogue. A market capture can retain its original bytes and path even when its generated index, archive attestation or strategy state belongs to the previous format. Start new captures and connected lanes with this edition before authorizing them independently.

## Change the program entry points

Set the new program paths on your desktop shortcut, MCP host and supervisor before starting the new deployment. For MCP use the selected Python 3.12 environment and `src/myrmeon/runtime/mcp_server.py` with the new `MYRMEON_*` configuration. Keep the previous launch paths and the previous working environment available for its own records and rollback.

## Stop, roll back or uninstall

When switching an account, record its open orders and unsettled responsibility. Use the operator-approved stop and reconciliation procedure on the active deployment before another deployment can send for that account. For rollback, select the previous program and the configuration and database that belong to it. Reconcile financial responsibility before resuming sending.

The Windows helper uses `scripts/install_release.ps1 -Prefix PREFIX -Status` to inspect versioned installs. `-Rollback` verifies and selects a previous slot. `-Uninstall -Tag TAG` removes that selected program slot. Keep external ConfigRoot, DataRoot, PostgreSQL and host Skills when removing program files.

## Update an installation in the same deployment format

Verify the SHA-256 and extract the new package separately. Use its `scripts/Myrmeon.py` against the installed program from the same deployment format. Preview changes before applying. The updater validates the package, preserves local edits and defers runtime changes while affected processes are active.

```powershell
& $myrPython $newMyrmeon upgrade --program $myrProgram --package $myrZip --sha256 $myrSha
& $myrPython $newMyrmeon upgrade --program $myrProgram --package $myrZip --sha256 $myrSha --apply
```

For the optional host Parent Skill, pass its explicit path with `--parent-skill`. User-edited copies are preserved. The adopted method catalogue remains in the selected DataRoot. [RSI Workspace](../RSI-WORKSPACE.md)
