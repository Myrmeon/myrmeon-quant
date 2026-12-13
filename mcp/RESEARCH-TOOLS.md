# Research tools

Resolve packaged paths from the active ProgramRoot. Check the relevant README, dependencies and validation scope before use. Local entries can refer to original artifacts without copying them.

| ID | Purpose | Source |
| --- | --- | --- |
| B001 | Binance Tardis snapshots and Replay | `<ProgramRoot>/tools/research/binance/tardis_snapshot_replay.py` |
| B002 | Polymarket Reader recording | `<ProgramRoot>/tools/research/polymarket/record_reader.py` |
| B003 | External historical book import | `<ProgramRoot>/tools/research/polymarket/import_external.py` |
| B004 | Replay eligible segments | `<ProgramRoot>/tools/research/polymarket/replay_segments.py` |
| B005 | Holdout and cost analysis | `<ProgramRoot>/tools/research/polymarket/holdout.py` |

Use supported MCP and CLI entry points for native computation and experiments. For local additions choose unused IDs such as R001. Keep usage, dependencies, origin, version, limits and validation with the implementation. Independently check shared code in proportion to risk before adoption. Coordinate concurrent additions and retain earlier versions in archive/.
