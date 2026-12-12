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

Check `list_prediction_segments` with the capture ID for each window's exit code and per-outcome diagnostics. `recording_duration_ns` measures Reader elapsed time. `usable_duration_ns` sums the durations of independently replayable intervals. It does not establish uninterrupted coverage. A partial or failed outcome produces a nonzero recording command exit, while verified intervals remain selectable. A refused connection can produce both `CONNECTION_REFUSED` and an empty, sealed archive with `NO_DATA`. The original Reader error remains local in `reader.stderr.log`.

The scanner distinguishes an adjacent identical normalized event (`EXACT_EVENT_RETRANSMISSION`) from a repeated identity with different receipt metadata (`REPEATED_EVENT_IDENTITY`) and different market content under the same identity (`EVENT_IDENTITY_CONFLICT`). All three interrupt a segment. Dropping a raw row would break the native projection's sequence proof. After a crossed book or reconnect, wait for a complete, uncrossed snapshot and record through the requested warmup and execution window.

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

## Workbench and MCP

Use New backtest → Custom → Polymarket book segments. Enter a unique capture ID, public Gamma market ID, optional exact outcome, duration in seconds (1–86400) and depth (1–20). For successive UTC quarter-hour contracts use `btc-15m` or `eth-15m`. The Agent equivalents require research and data scope.

1. Start `record_prediction_books` with e.g. `{"capture_id":"btc-study-1","market":"btc-15m","outcome":"Up","seconds":1800,"depth":1}`. Reusing the ID with the same inputs checks status. At most four recordings per principal run at once. Each contract gets a separate Reader interval. Resolution, reconnect and projection can leave gaps. Inspect actual coverage even when the job exits normally.
2. Check `list_prediction_segments` with the capture ID. Omit the ID for job discovery. Filter by `market_id`, `outcome`, `start_ns`, `end_ns` and continue via `next_offset`. The filter returns intersecting segments. Exclusions give the gap reason. Exchange occurrence, Reader receipt and availability are distinct. PendulumFlow receipt is the collector clock. The archive retrieval timestamp is separate and can be unknown for legacy imports. Merged deltas remain partial. An operator can place an existing complete import directory including its relative data files and capture-result.json under the principal's state directory in `prediction-captures/CAPTURE_ID`.
3. Use `select_prediction_segment` with `capture_id` and `segment_key`. It checks local digests, decodes feeds and returns immutable dataset selections, bindings, quality and the visible window. Select a positive-duration window in the desktop. Use only the selected segment. A gap requires a fresh complete book. Independent snapshots permit matching only at snapshot times. Minute and trade samples support estimates without execution claims.
4. Compose and validate a strategy with these exact bindings and the selected outcome. The desktop fills in the scope and window. Review the program and triggers. Register a simulation target using venue `polymarket`, product `PREDICTION_CLAIM`, base equal to the exact instrument, quote `pUSD`, and the historical fee coefficient expressed in basis points for that contract. Use a fresh target ID if the terms change. Supply `prediction_settlement` only with a verified payout, the UTC availability in nanoseconds and supporting evidence. Otherwise leave all three blank.
5. Call `submit_backtest` with the strategy reference, target, pinned datasets, capital, window and unique command ID. Keep the receipt. Reconcile a lost reply via `get_local_activity` by command ID. Reuse only the original command and identical payload. Check `get_task`, `result_may_be_presented_as_complete` and `read_backtest_result`, including fees, fills, coverage and prediction settlement. The desktop owns this outbox for desktop submissions.

## Holdout and transaction costs

Run `holdout.py freeze rules.json lock.json` before examining validation outcomes. Retain the commitment in the discovery report. Run `holdout.py evaluate lock.json results.json --markets markets.json` once per fresh output. This external study uses a 100 pUSD account per scenario. Pin the lock and results as evidence and [register the study](../../../docs/research-workflow.md#independent-experiments). The lock detects edits to the rules and implementation. A locally created timestamp alone cannot prove when a researcher first saw the data.

Rules use UTC nanoseconds, half-open discovery and holdout ranges, minimum signal price, pullback and maximum book age. For example:

```json
{"discovery":[0,900000000000],"holdout":[900000000000,1800000000000],"minimum":"0.50","pullback":"0.05","max_age_ns":2000000000}
```

Supply a JSON array with one record per unique market ID and a preselected outcome. Each needs `id`, `instrument`, `open_ns`, `fee_rate` (decimal coefficient), `mode` (`continuous` or `snapshots`) and `history` (the complete channel rows returned by read_market_history for that outcome and segment). Supply applicable `min_qty` and `min_notional`. Use exact decimal strings. Optional `observations` provide independent visible signal prices with price, occurred_at_ns, received_at_ns and available_at_ns. Otherwise the tool uses visible trades. A confirmed `settlement` needs payout, evidence and available_at_ns at or after expiry. Pending cost remains committed.

The median price of the chosen outcome in the last 30 visible seconds before minute 5 must be 0.55–0.75. By minute 7 it must have fallen by at least the frozen pullback and remain between the minimum and 0.80. Both entry times use that same signal. Compare minutes 7/8, delays 2/10 seconds, five shares or at most 5% of available cash including fees, and observed asks or +0.01 per share. Execution walks available asks once at arrival. Unfilled depth is discarded. The paired cohort requires a visible ask at both arrivals and is descriptive only. The all-signal cohort drives the unrestricted account comparison. The binary break-even rate is cost per settled share, win rate counts profitable settled orders, and realized drawdown carries unsettled purchases at cost. This external sensitivity calculation does not reproduce native exchange rounding or mark-to-market equity.
