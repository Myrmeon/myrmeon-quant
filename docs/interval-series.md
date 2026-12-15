# Continuous market data

The interval runner discovers public markets for a configured series. It accepts up to 32 read-only reference aliases. SHADOW produces read-only decisions. PAPER uses a local simulated wallet. Neither mode submits venue orders or changes account permissions.

Build the strategy worker with the interval and polymarket-native features. Run `myrmeon-strategy-worker --interval-series SPEC DIRECTORY SECONDS` with a local JSON specification and a dedicated output directory. See [interval plans](interval.md) and [offline checks](interval-validation.md). Keep private plans, captures and reports outside the repository.

Each market uses one public connection for its requested outcomes. A frame shares a receive timestamp and is applied before the next clock advance. Each outcome retains its own sequence checks, snapshot, levels and replay archive. Archives can contain the same wire frame under distinct instruments. A reconnect requires fresh snapshots for the subscribed outcomes.

An empty verified sell side is NO_ASK. A broken sequence is GAP. STALE indicates an expired observation. All can block decisions that require a valid ask. The configured book_min_delay_ns is a minimum delay after receipt. The clock and confirmation policy can add further waiting. A shadow decision time does not measure order transmission.

The separate `--interval-series-plan` entry checks a lane plan. Public discovery alone cannot authorize execution.

## Timing and freshness

Use `trace_all: true` for a clock-weighted distribution. Otherwise ticks are sampled at state changes and intents. In decision.timing each source carries event, receipt and availability timestamps in UTC nanoseconds. Feed latency is receipt minus the source stamp. Engine processing latency is availability minus receipt, including any staging delay. Event age and local age use the scheduled decision as their endpoint. The pairs array reports absolute differences of source stamps. Missing inputs stay missing. See the source error alongside each measure. A gap marker has no exchange time.

The calculation start and finish bracket feature evaluation. Decision processing includes rule selection and diagnostic construction. Each emitted action records its own order_intent_ns. These online measurements do not enter the replay hash or represent a venue acknowledgment. Binance trade input uses trade time T. The prediction feed uses the timestamp on the book or price_change message, which can cover multiple changes. It cannot identify the network send instant.

In the calendar template, optional freshness.max_event_age_ns maps source aliases to inclusive limits. freshness.skew accepts entries with left, right and max_ns. These checks use the current source points, independent of any lagged features. Failure resets confirmation before an attempt. freshness_variants maps up to 16 comparison names to additional freshness constraints. Each comparison uses the same feature outputs and separate confirmation, priority and attempt state. Only the primary actions can enter the normal Paper path. Comparisons cannot relax primary checks.

## Shadow execution comparisons

In SHADOW mode the optional top-level shadow_execution object takes distinct arrival_delays_ms (0–60000) and slippage_ticks (0–10000) arrays, plus allow_partial_fill (boolean). Maximum 32 delays, 16 impacts and 128 combinations per intent. Optional size_shares must match all fixed-share actions. Order limits and budget semantics are retained. Each case is independently funded to its reservation and uses native fees and asks. It does not share inventory across trials.

LOCAL_VISIBLE uses only the book available strictly before intent time plus delay. Each additional adverse tick raises simulated ask prices before applying the limit. Enable exchange_review_ms (1–60000) for separate EXCHANGE_REVIEW rows. This bounded retrospective view allows later receipts with earlier source timestamps and requires observed progress through arrival. It never changes signals or the local result. Missing coverage, sequence mismatch or interrupted evidence yields UNKNOWN. No book reconstruction proves a real fill.

Run `python tools/research/interval_summary.py OUTPUT.jsonl` on a complete SHADOW stream. The optional `--payouts FILE` accepts independently verified binary payouts by instrument as decimal strings. Reported net returns cover only settled simulated fills and subtract the fee-inclusive amount paid. Compare within each basis. Unsettled positions, unknown coverage and missed opportunities must be reported separately. Tick-level feed statistics weight the observations used at decisions. For message-level statistics use the raw archive, counting shared wire frames once per market and connection generation.


## Public prices in 2.2.0

Run the no-action example from the source root with an interval-enabled Worker and a fresh output directory.

```powershell
& $worker --interval-series examples/interval/public-prices.json $output 900
```

Set `trace_all` to true for every grid point. Otherwise the stream samples transitions and signals. Set `full_windows` to true and request a whole number of periods to warm up until the next boundary and measure full windows. Wall time includes that initial warmup. Check `window_summary` for missing and suppressed decisions. A complete time interval does not guarantee market data coverage.

| Binding | Clock and data |
|---|---|
| binance-spot/SPOT/{symbol}/INDIVIDUAL_TRADE | T, raw last trade. Optional spot_routes = first_arrival |
| binance-spot/SPOT/{symbol}/QUOTE_LOCAL/{field} | Receipt clock, requires available axis. No exchange age |
| binance-usdm/PERP/{symbol}/TRADE | T, aggregate trade |
| binance-usdm/PERP/{symbol}/MARK or INDEX | Shared mark-price stream, event clock E. A missing index is unavailable. |
| binance-usdm/PERP/{symbol}/QUOTE/{field} | Quote event time |
| okx-spot or bybit-spot, SPOT | TRADE or QUOTE/{field} |
| okx-swap or bybit-linear, PERP | QUOTE/{field} only |

Use the venue's native symbol spelling. Quote fields include BID, ASK, MID and MICROPRICE. The microprice weights the ask by bid size and the bid by ask size. Both sizes must be positive. These public prices never supply execution depth. Public trade samples and snapshot ordinals do not prove upstream completeness. See [OKX](https://www.okx.com/docs-v5/en/) and [Bybit snapshots](https://bybit-exchange.github.io/docs/v5/websocket/public/orderbook).

A redundant Binance trade subscription publishes the first valid ordered copy. It buffers up to 256 out-of-order records for at most 50 ms before marking a gap and rebuilding the affected source. The duplicate comparison cache retains 4096 records. Archive files prefixed with ref- contain per-route receipts. The reference-inputs file contains accepted observations and gap boundaries in engine order. Combine these with matching historical market inputs for offline analysis. Unknown exchange timestamps are excluded from latency statistics.

## Simulated wallet and controlled execution

Optional PAPER-only `paper_scope` requires series_slug, resolution_source, first_ns, expires_at_ns, max_spend_pusd, per_window_pusd, max_price and max_fee_bps. Use decimal strings for amounts and price. Use aligned absolute nanosecond boundaries. Only budget actions qualify. Condition and token identities are pinned before use. Settlement does not restore cumulative spending capacity. This simulation has no credential authority.

Keep the complete output directory when resuming. A missing state in a used directory is an error. An unmatched local reservation expires on normal exit or restart. Report any unsettled claims separately. Pending settlement capacity is 512 positions. Never delete state to resume trading.

The loopback-only interval-series-authority/2 accepts the v1 fields plus an alternate object containing outcome and template. It requires two distinct outcomes with identical clocks, one budget and one strategy. It supports up to 16 pre-resolved pairs. The Worker suppresses simultaneous conflicts. The Service accepts at most one eligible attempt per pair. Version 1 retains pre-resolved Live bindings. Dynamic Live requires its own version 3 confirmation. Public discovery and simulated wallet state confer no Live permission.

### Rolling execution

For a loopback simulation, `interval-series-authority/3` keeps the paired terms and allows 1–288 windows. The expiry must equal the first start plus the period times the count. Set the lane's `controlled_discovery` to an absolute fixture directory containing `<start_ns>.json` documents with Gamma and CLOB objects, or use `PUBLIC_READ_ONLY` for public metadata. Omit `controlled_markets`. The first pair must exist at initial startup. The Service checks later markets in the background from the preceding window. A missing or ineligible market stays unavailable. Check `controlled_discovery_waiting` and `controlled_series_balance` in Service status.

A production-mode lane uses `mode=LIVE`, the official native adapter, `discovery=PUBLIC_READ_ONLY` and `interval-series-authority/3`. Both `controlled_discovery` and `controlled_markets` are forbidden. The operator inspects the original lane and separately approves its full digest with the configured account revision. Neither a projection nor a new listing changes the authorized family, oracle, windows, directions, limits or expiry. Before registration the background observer checks official asset terms, opening balances and orders. Journal confirmation precedes extending the venue and strategy mappings. Keep the original approved lane and the exact opening projection for recovery. Do not substitute a new listing for a saved opening.

With `account_watch`, rolling schedules retain all registered identities, check outstanding orders and cover current, upcoming and economically exposed claims. Expired flat claims outside the opening pair may be excluded. The summary reports the exclusion count separately. Incomplete, stale or changed coverage cannot refresh trust. A large unsettled inventory may exhaust the observation deadline. The 288-window test uses synthetic inputs.

Rolling placements wait for the Journal to acknowledge their approval. A delayed acknowledgment never extends the order deadline or permits a restart to send a past decision.

Use the initial `--interval-series-plan` projection for the Worker. After a matching Journal release, the Service extends the execution mapping and sends the new pair to that Worker. A Reader must supply fresh snapshots for both assets. The Worker carries over matching read-only observations and starts new confirmation and attempt state. Delayed or invalid evidence cannot authorize historical orders.

Set `recovery.interval_resume` to `CONTROLLED_NEXT_WINDOW` only for a controlled lane with automatic recovery, isolated local Journal and independent account witness and venue tape. Preserve the opening evidence, writer lease, epoch, attempt files and full Journal. Relaunch Service and Worker with the same configuration. The Service verifies the evidence and grants only future windows after reconciliation and Worker readiness. Unresolved orders or incomplete recovery keep sending disabled. Registry recovery requires full replay. Process supervision is external.

The offline fixture `examples/interval/series_controlled.py READER_EXE PG_BIN NEW_DIR --paired --rolling --resume` checks a delayed listing, invalid oracle and automatic reauthorization. Use a different empty directory and replace `--resume` with `--crash` to interrupt a pending second order. Both use a local simulated venue. Use `--before-commit` in place of `--resume` to block the first order inside the isolated PostgreSQL transaction and interrupt the Service before the approval is durable. The peer must receive no placement. If either book loses continuity while a paired order is waiting for acknowledgment or first write, that attempt is fenced. Use `--paired --reader-eof` to test loss of the opposite book. EOF fences the original Reader sessions even when a Journal acknowledgment overtakes the disconnect event.

### Managed outcome Readers and restart policy

On a version 3 rolling lane, omit `series_reader` to keep external Readers. To let the Service subscribe to both outcomes of each registered market, set `series_reader` to `PUBLIC_READ_ONLY` in the original lane. The Service listener must be local. Start the reference Reader separately. After the pinned Worker installs, the Service subscribes to the current and upcoming registered pairs. Each pair shares a single public WebSocket with independent books, sequence checks and archives. A disconnect, a continuity gap or prolonged silence retires the subscription. A replacement needs new snapshots for both outcomes. See the `.readers` directory beside the Service status file for per-epoch archives and retry records.

Live uses one-use operator restart approval by default. To opt into future-window recovery, the operator must explicitly approve the full updated lane digest before the first run. Merge these fields into the existing configuration, retaining the complete recovery block and original risk limits.

```json
{
  "series_reader": "PUBLIC_READ_ONLY",
  "allow_auto_recovery": true,
  "execution_risk": {"account_watch": true},
  "recovery": {"interval_resume": "LIVE_NEXT_WINDOW"}
}
```

The automatic path requires a local Service and Journal, the original writer lineage, complete PostgreSQL replay, independent `recovery.account_witness` and `recovery.venue_tape` evidence, and a fresh matching native account observation. The [native product Supervisor](lane-operations.md#optional-child-process-restart) can relaunch the Service and Worker when explicitly configured. Keep reference data running and supply independent recovery evidence. For an interval Worker set `interval_worker: true` in its Supervisor component and give the Worker configuration its own distinct `ready_file`. The launcher selects the dedicated interval command for the configured mode. The Supervisor does not generate account evidence or change recovery permissions. Keep a fresh account witness covering the restart, within 30 seconds of startup. Check `inspect-live` for the reader and restart policies before approving. Never edit an existing approval or substitute local ledger estimates for venue evidence.

During a running paired series, an unresolved account discrepancy or UNKNOWN order blocks new placements across windows. A prior account match cannot release them. Decisions already waiting for Journal confirmation or the first write are invalidated. Reconciliation must continue, and only a fresh decision can use restored eligibility.

Only the original strategy and program with a valid lease can resume. Outstanding unknown orders, incomplete reconciliation, expired authority, a conflicting account snapshot or STOP block automatic sending. The Worker must be ready and both books must be fresh for a future window. Already started windows are skipped. Check `send_control` and the `SERIES_NEXT_WINDOW_AUTHORIZED` management receipt. A new generation still needs valid account evidence and market tickets before writing. Loopback authorization cannot enable Live.

Append `--auto` to the offline `--paired --rolling --resume` fixture to exercise managed Readers, lost heartbeats, missing snapshots, reconnect, account observation and recovery with synthetic funds. Production execution and an actual account restart remain unverified. To revert, stop new placements and reconcile pending obligations before switching to a compatible program. Preserve the Journal and all recovery evidence.

### Comparing execution assumptions

Run `python tools/research/interval_summary.py STREAM.jsonl` on a complete Shadow stream. Use `trace_all` for timing coverage across emitted clock ticks. The denominator for `observed_row_coverage` includes missing metadata and warmup ticks. A missing venue timestamp contributes no event-age sample.

For each variant, observation basis and slippage setting, `paired_cost` compares the same filled intent IDs against the shortest reported delay. It reports the mean change in fee-inclusive cost per share, equally weighted per matched intent. Partial fills use actual quantities. A one-sided fill is counted separately. No shared fills yields a null difference. Unconfirmed payouts do not contribute to settled P&L.

### Agent and desktop access

With research and data access, pass the JSON object from `examples/interval/public-prices.json` as `spec` to `run_interval_series`, with a fresh `command_id` and an integer `seconds` between 1 and 86400. Use `examples/interval/series-paper.json` for an independent simulated wallet. Check disk capacity before long captures. The runner keeps raw archives and logs in the principal's workspace. It never starts Live. A new command ID creates a new experiment and a new wallet.

Retry the same request unchanged. Pass the returned `run_id` to `read_interval_series` or enter it in the desktop experiment panel under Continuous markets with the same workspace and principal. Read access does not start a job. PENDING_OR_INTERRUPTED means that there is no final receipt. Check the run directory before considering a new run. The launcher does not supervise or automatically restart failed processes.

For simulated wallet output, use `python tools/research/interval_summary.py STREAM.jsonl --paper`. The run fee and spend totals include partial matches. Recorded spend already includes fees. The closing wallet can have unsettled positions even when no funds are reserved. Count only observed settlements. Treat missing evidence as unknown.

### Archive capacity

Set `book_archive` to `jsonl.zst` to write Zstandard-compressed outcome archives, per-route reference records and accepted reference inputs. The default is `jsonl`. Use a streaming decoder supporting concatenated frames. The decision stream remains plain JSONL. Check the end receipt and archive health before treating a run as complete. Size a long capture from measured local disk usage with room for bursts and simultaneous experiments. Compression ratios vary with message volume and batch size.

### Optional independent public snapshots

SHADOW and PAPER default to `stream_only`. Place `book_sources` next to `calendar` to opt in per venue. This example enables independent snapshots for two venues and retains the USD-M streaming default.

```json
{
  "book_sources": {
    "polymarket": {"mode": "freshest", "interval_ms": 500},
    "binance-spot": {"mode": "snapshot_only", "interval_ms": 1000, "timeout_ms": 2000},
    "binance-usdm": {"mode": "stream_only"}
  }
}
```

Use `interval_ms` from 250 to 60000 for snapshot modes. The optional timeout is 100 to 10000 ms with a 2500 ms default. Each polling subscription runs in the background with one request outstanding and backs off on failure. Plan for requests from each active and preloaded market. Do not combine Polymarket snapshot selection with lag-triggered reconnection. Trade subscriptions are unchanged.

In `freshest` mode Binance quotes advance by update ID. Spot quotes lacking an exchange timestamp keep their local clock. Polymarket checks both tokens in a batch against the current market and terms. Each outcome selects depth independently by event time. A REST image can supply a local observation while the stream recovers. It cannot establish sequence continuity. A trial using sampled depth reports unknown for exchange-time review. A stale book remains subject to the plan's age limit. No route guarantees fresh data.

The summary separates selected Polymarket event counts (`book_selections`) from route notices (`book_route_events`). Check `feed_issues`, `book_archives`, timing coverage and missed clocks together. Missing frames and close errors limit replay evidence. A request failure is not proof of a missing trade.

On Windows, add `--supervised` to the offline `--paired --rolling --resume --auto` case. It interrupts only the synthetic Service, verifies that both replacement PIDs report ready and checks the next window against the independent local venue and Journal.

### Worker-only recovery

For managed rolling pairs, include `worker` in the Supervisor restart policy and enable the existing next-window recovery policy and account watch. The Service must remain healthy. The old session must have disconnected. The signed-off strategy, program and current authorization generation must still match. An active Worker cannot be replaced by a second installation.

The surviving Service keeps the same writer epoch, spent budget, inventory, reservations and attempts. It fences queued placements from the lost session. It does not resend an unknown order. Reattachment requires a matching account observation, a durable Journal prefix and no open order obligations. Keep all original attempt files. A replacement uses its own epoch and session suffix. See `SERIES_WORKER_REATTACHED` in the management log.

Previously started windows are skipped even if no trade was recorded. The replacement receives the registered pairs, obtains fresh book snapshots and warms its computation from new inputs. Historical indicator state is not reconstructed from an incomplete stream. A long lookback may delay the first eligible trade. STOP, expired permissions, account uncertainty and the normal order gates continue to apply. If the restart budget expires, investigate the reported cause before intervening.

If the Worker exits again while the Service is still waiting for a recovery grant, the installation may stay blocked. Check the open obligations and restore the Service with fresh evidence before retrying. The Supervisor does not start at system boot.

In the local supervised fixture, append `--worker-only` to interrupt the Worker alone. The test checks unchanged Service PID and Journal epoch, rejection of a competing installation, separate attempt files, two unique venue orders and the closing account balance. No Service recovery witness is synthesized in this case.
