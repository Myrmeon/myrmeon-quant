# Polymarket research utilities

Run these scripts with Python 3.12. Use separate output directories for each study and retain the raw files. These tools use public market data.

| Tool | Example | Output and limits |
| --- | --- | --- |
| `record_reader.py` | `python record_reader.py --program PROGRAM_ROOT --seconds 60 MARKET_ID captures/native-1` | Resolves a Gamma market ID, records all outcomes with native Reader and Raw Writer, and seals observed channels as native Parquet. Add `--outcome "Yes"` to select only that outcome. Requires `zstandard` and a Reader build that supports `capture_duration_ms`. |
| `capture.py` | `python capture.py captures/run-1 MARKET_ID --seconds 60` | Gamma metadata, sampled REST books and recent trade pages. Request and receive times, errors and response hashes are retained. Overlapping trade pages and unobserved intervals need to be accounted for in analysis. |
| `stream.py` | `python stream.py captures/run-1` | Run alongside an active HTTP capture after `metadata.json` appears. Add `websocket-client==1.9.2` to a separate research environment. `stream.jsonl` records frames and local receive times, including subscription and disconnect records. Treat an interrupted window as incomplete. |
| `project_capture.py` | `python project_capture.py --program PROGRAM_ROOT mcp-observations projected` | Converts the MCP receipt layout with `kind`, `market`, and `source` fields. It writes per-outcome native event JSONL and catalog metadata after native decoding. Output is marked partial. |
| `import_external.py` | `python import_external.py --program PROGRAM_ROOT raw projected MARKET_ID` | Projects PendulumFlow v3 snapshots, price-level deltas and trades from `raw/historical-events.jsonl` and saved Gamma metadata. Output retains exchange and recorder times. |

### Native recording

Use a new output directory. The timed native Reader uses the public market channel and can run without a strategy or trading Service. When using source builds with an older installed program, pass `--reader PATH_TO_NEW_READER` and `--replay PATH_TO_MATCHING_REPLAY`. The output retains `market.json`, per-outcome compressed raw archives and `raw-quality.json`. Check `capture-result.json` for source gaps and projection failures. A successful file seal establishes file integrity. Market continuity, available channels and execution depth still depend on the captured evidence. Keep the matching baseline snapshot and delta datasets together for book replay. Choose `--depth` based on the depth your strategy requires. [Polymarket market channel](https://docs.polymarket.com/market-data/realtime-data)

Recording also writes a segment list in `capture-result.json`. Each segment starts with a complete snapshot and reports UTC bounds, duration, depth, snapshot and delta counts, trade counts and trade identity quality. Exclusions report the reason and observed bounds. Disconnects, repeated event identities and unusable books break a segment. A new complete snapshot can start the next segment. Datasets in `research-catalog.json` cover the individual replayable segments.

```text
python record_reader.py --program PROGRAM_ROOT --from-capture ARCHIVE_DIR MARKET_ID SEGMENTS_DIR
python record_reader.py --program PROGRAM_ROOT --run-segment o0-s001 --config BACKTEST_CONFIG.json MARKET_ID SEGMENTS_DIR
```

The first command uses a completed recording and its Reader quality reports. The second takes a native Polymarket backtest config and binds it to the selected outcome, input checksums and time window. It preserves the strategy rules, opening balances, fees and risk settings. Use a template compatible with the selected outcome and channels. The command raises the event limit when needed to accommodate the selected tape and returns the path to the native replay result and the config used.

### PendulumFlow v3 acquisition and import

To select snapshots and trades from an HTTPS shard or a local Parquet file, install DuckDB in the research environment and enable its `httpfs` extension for HTTPS reads. Use a new `raw` directory and specify a bounded window on the recorder's receive clock, with explicit time zones. The input URL is a path on the provider's v3 download host. The archive is published for non-commercial use under CC BY-NC 4.0. [Provider format and terms](https://archive.pendulumflow.com/formats/v3) · [Archive](https://archive.pendulumflow.com/)

```text
python import_external.py --program PROGRAM_ROOT --archive SHARD_URL_OR_LOCAL_FILE --start 2026-09-02T14:03:00Z --end 2026-09-02T14:06:00Z raw projected 4018968
```

Keep `archive-source.json`, the extracted JSONL and the saved Gamma metadata. To reproject that selection into a new output directory, omit `--archive`. New extracts retain all event types within the requested market and receive-time window. The import report counts them and audits `price_change` between full snapshots. It checks every price level and size at each following checkpoint and reports updates without a starting snapshot.

PendulumFlow publishes a merge of multiple capture servers. Its `sequence` is collector-local provenance. Sorting by `timestamp_received` approximates observed arrival order across the merged collectors. The resulting order may differ from each individual exchange WebSocket connection. The native `source_sequence` in this projection is an assigned replay ordinal. Exact matches at later snapshots verify depth at those checkpoints. Between checkpoints, merged updates retain `PARTIAL` status and never provide executable depth to Replay. Use exchange continuity evidence for order execution studies. [PendulumFlow v3 column semantics](https://archive.pendulumflow.com/formats/v3)

Use the same selection and replay commands for either output directory. For the imported example, select outcome zero with `pf-4018968-o0`. Replay accepts the partial inputs for inspection and applies its production data quality gates.

```text
python record_reader.py --program PROGRAM_ROOT --list-segments 4018968 projected
python record_reader.py --program PROGRAM_ROOT --run-segment pf-4018968-o0 --config BACKTEST_CONFIG.json 4018968 projected
```

### Independent Polymarket snapshots

Add `--independent-snapshots` when importing to produce a second segment per outcome from original `book` rows. This path checks each snapshot's market and outcome binding, observation clocks, prices and sizes, unique levels and two-sided uncrossed depth. Receipt times with multiple book rows for the same outcome are excluded. The report lists rejected rows. Each accepted book is evidence at its own availability time. The merged delta and trade projection remains `PARTIAL`.

```text
python import_external.py --program PROGRAM_ROOT --independent-snapshots RAW_DIR SNAPSHOT_STUDY_DIR 4018968
python record_reader.py --program PROGRAM_ROOT --run-segment pf-4018968-o0-snapshots --config BACKTEST_CONFIG.json 4018968 SNAPSHOT_STUDY_DIR
```

The selected segment enables `independent_prediction_snapshots` in native Backtest. It requires one checksum-pinned snapshot feed. Matching reuses the native IOC and fee logic and requires an already visible snapshot with availability time equal to the order arrival time. An arrival between snapshots cannot use cached depth, even when the strategy declares a longer freshness period. A delayed execution report can still value the ledger with the last visible bid. Valuation uses the latest observed snapshot as a mark.

Both entry points write `research-catalog.json` with exact outcome bindings and SHA-256 checksums. Set `MYRMEON_MCP_RESEARCH_CATALOG` to the study catalog or register its entries through the existing Workbench. Keep the study's replay targets in the chosen catalog. Use `get_dataset_quality` and `read_market_history` before Replay. For the older utilities, `capture.py` and `stream.py` retain raw observations, while `project_capture.py` expects MCP receipt JSONL. [Market data](../../../docs/capabilities/Market-data.md)
