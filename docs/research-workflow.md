# Practical research workflows

For a lookup by tool or command, open the [MCP and native command reference](command-reference.md). It lists arguments, scopes and effects.

Start with the local Myrmeon connection in your MCP host. Call `tools/list` for the installed tool names and argument schemas, then `get_local_activity` for this connection's principal and effective scopes. Tool discovery and permission to use a tool are separate. For the server entry point, Python environment and operator-provisioned grants, see [Connect a client](../mcp/README.md#connect-a-client).

A user can ask, “Which recorded BTC order books cover my study period?” Call `list_datasets`, select the matching venue, product, instrument and channel, then call `get_dataset_quality` with the returned dataset ID. Report the observed interval, available depth and gaps. The user supplies the research question; the MCP client selects the tools and passes structured arguments.

## Where a fact comes from

| Question | Owner and path to the agent | Source starting point in a checkout |
| --- | --- | --- |
| What did the market publish, and when could the strategy see it? | The Reader decodes wire messages, maintains the book and publishes cuts. Historical Replay decodes recorded inputs through a separate adapter. | `native/myrmeon-runtime/src/market_adapter.rs`, `native/myrmeon-market-state/`, `native/myrmeon-runtime/src/historical_adapter.rs` |
| Why did a strategy act, wait or stop learning? | The Worker owns live strategy state. The component registry defines the calculation. Replay drives components from its historical event loop. | `native/myrmeon-runtime/src/worker.rs`, `native/myrmeon-core/src/strategy/`, `native/myrmeon-runtime/src/backtest.rs` |
| Did an intent become an order or fill? | Trading Service runs the Economic Core and Gateway. The venue supplies the execution outcome; the economic Journal persists the resulting facts. Paper uses the simulated venue. | `native/myrmeon-core/src/core.rs`, `native/myrmeon-runtime/src/gateway.rs`, `native/myrmeon-runtime/src/journal.rs` |
| Where did a reported return come from? | Replay produces the simulated fills, ledger and valuation series. The local MCP stores the task identity and exposes the report to the client. | `native/myrmeon-runtime/src/backtest.rs`, `native/myrmeon-runtime/src/backtest_report.rs`, `mcp/myrmeon_mcp_reports.py` |

For example, when a signal changes after replay, first compare the recorded inputs and their available times, then the component outputs. When decisions agree but P&L differs, compare fills, fees, positions and the report's valuation basis. These checks locate the first divergent fact.

## Find what you need

| You need | Start here | If the answer is missing |
| --- | --- | --- |
| Market, instrument, channel or field | `list_market_sources`. For a connected Reader use `get_market_snapshot`. | Check the venue, product, instrument, channel, grant and Reader connection. Catalog support alone does not establish that a feed is running. |
| Historical data for a strategy | `list_datasets` → `get_dataset_quality` → `read_market_history`. For an operator-registered downloadable archive, use `prepare_backtest_data`. | Match **every** declared input alias. Inspect coverage, available time, depth, units, provenance and gaps. See [historical catalogs and downloads](../mcp/README.md). |
| A component, expression or learning model | `list_components` and `get_strategy_language`. | Read the installed component's version, parameters, outputs, warmup and recovery requirements. See [Candle](../mcp/CANDLE.md) for trainable models. |
| A backtest or its saved results | `list_backtest_versions` for reusable versions. `submit_backtest` → `get_task` → `read_backtest_result`. | Recover a forgotten task ID with `list_backtest_runs` under the same principal. Read outcome and quality even when the job has finished. Follow result pages to the end. |
| Paper orders, fills, capital or model progress | `get_strategy_versions` and `get_paper_strategy`. For Worker observations select the decisions section and the strategy version. | Check the strategy identity, version, connected Service and permissions. Review exception and quality records when inputs advance but decisions or learning stall. See [Paper lifecycle](../mcp/LIFECYCLE.md) and [fault observations](fault-observations.md). |
| An uncertain command receipt | `get_local_activity` with the original command ID, then `get_task` if a task exists. | Reconnect with the same principal and state directory. Keep the same ID and payload when retrying the same operation. |
| Storage or account configuration | `get_storage_usage` for configured archive roots. Local operators manage venue credentials via `myrmeon-control credentials setup` on Windows. | See [storage management](../mcp/README.md#local-storage-management) or [operator credential instructions](credentials.md). Only the operator enters secret material in the local credential window. |

### Find external historical data

When local recordings or registered datasets leave a material gap, identify the required instruments, time range, depth and event types. Check official venue APIs and archives, independent captures and other sources that can answer the question. Inspect a small sample or coverage manifest for the exact market and dates before committing to a download or purchase. Compare missing intervals, continuity, depth, update frequency, licensing and total acquisition cost.

For Binance research, start with [Binance Data Vision](https://data.binance.vision/) for free official daily or monthly K-line, individual-trade and aggregate-trade archives. Confirm the product, symbol, timestamp unit and checksum against the [official archive documentation](https://github.com/binance/binance-public-data). Myrmeon can register supported Spot and USD-M trade and aggregate-trade ZIPs directly. Verify the native format requirements before using other files from the portal.

For historical Binance L2 data, [CryptoHFTData's Binance archive](https://www.cryptohftdata.com/exchanges/binance) is an independent source of hourly Parquet for Spot and USD-M. Inspect actual snapshot and update coverage, known gaps and the provider's [current access limits](https://www.cryptohftdata.com/pricing). Convert compatible data to Myrmeon's native event schema before registering it for Replay.

When Polymarket research needs historical order books, these are leads to investigate. Verify current access and coverage for the particular market and date window.

| Source | What to inspect |
| --- | --- |
| [PMData](https://pmdata.dev/docs/historical-data-details/polymarket) | L2 snapshots and incremental changes, trades, and separate source and recorder timestamps. |
| [PMXT Archive](https://archive.pmxt.dev/Polymarket/v2) | Historical order book Parquet partitions. Check the relevant archive version and hourly coverage. |
| [Marketlens](https://marketlens.trade/polymarket-dataset) | Order books, trades and resolved outcomes. Public samples provide a starting point for schema and coverage checks. |
| [Vike](https://vike.io/data) | Historical order book and event data, including snapshots, depth changes and trades. Inspect market coverage and the available fields for the selected interval. |

For a prediction market, verify the condition and outcome token mapping for each file. For book replay, verify a usable starting snapshot, depth and continuity of later updates. Keep venue event time, collector receive time and strategy availability time distinct. If receive or availability time is missing, record the limitation and any modeled delay explicitly. Expose outcomes and settlement observations only when they would have been known during the experiment.

Use authorized external tools to acquire, inspect or convert data when needed. Retain the source URL or dataset version, exact files and hashes, relevant license terms and the conversion assumptions. Register supported formats through the existing catalog and input bindings, check the decoded sample with `get_dataset_quality` and `read_market_history`, and use the verified inputs for Replay. If a provider's schema or timing cannot support the intended experiment, report the gap and limit the claims to the data that can be verified. [Register, acquire, inspect and replay history](capabilities/Market-data.md#register-acquire-inspect-and-replay-history)

## Run a research experiment

1. Choose the signal sources and execution target independently. Use recorded data with the required channel and granularity. For Binance Spot, aggregate and individual trade feeds can describe the same executions. Summing their volumes double-counts overlapping trades. For prediction-market instruments and budget order units, see [Polymarket](../mcp/POLYMARKET.md).
2. Pass the bindings, component instances, execution scope and program to `compose_strategy`. An empty instance list is valid for a zero-indicator strategy. Retain the returned request and plan ID. Use `validate_strategy_manifest` to record the validation digest.
3. Call `submit_backtest` with a fresh command ID, the composed request, the catalog target ID and a dataset ID for each source alias. Specify the intended interval and initial capital. Declare any quality exception you deliberately accept and explain how it changes the question being tested.
4. Poll `get_task` by task ID. Inspect the native outcome, data quality and actual time coverage before comparing performance. In `read_backtest_result`, use the advertised field names. For paged output, follow `next_offset` and check the digest on the reassembled bytes. Preserve the dataset identities, strategy digest, window, initial state, fees and execution assumptions with the result.

For a study of prediction, record when each input and label became **available**. A missing venue timestamp is unknown. A fresh book snapshot can restore the current book while historical delta sequences remain incomplete. For an online learner, check inference count, mature labels and optimizer steps on both sides of a gap. Worker liveness alone cannot establish that the model is learning.

Choose a train/test split, walk-forward design or other method appropriate to the study. Identify where parameters were selected, which interval was held out and how many alternatives were tried when those choices affect your claim. A successful replay establishes what happened under its inputs and simulation assumptions. Claims about future performance require separate evidence.

When reporting performance, name the account currency, valuation convention, remaining open positions and fee assumptions. A best-bid mark on inventory is an estimate; the available depth determines the proceeds of an actual sale. Count fills, parent orders and closed trades separately. If you calculate a risk statistic yourself, record the return series, sampling interval and annualization convention. Report an undefined estimate as unavailable. Keep independently funded experiments separate when comparing strategies.

### Before using a result to choose a strategy

| Research question | What to check |
| --- | --- |
| Did both runs see the same book? | Record the venue, product, instrument, channel, source alias, generation and strategy availability time. A sparse delta identifies changed levels. Best bid, spread and depth imbalance require the reconstructed book at that exact event. A later snapshot can restore the current book but cannot establish the missing intervening path. Preserve raw deltas for studies of order flow. |
| What period did I actually study? | Record the requested interval, observable bounds for **each** input, any declared warmup and the first and last events processed for trading. Two observations a week apart establish two observations. Continuous coverage needs additional evidence. Count warmup samples separately. |
| When could this order affect the strategy? | Distinguish intent time, simulated venue arrival, simulated execution and report availability. Price and depth at arrival determine simulated execution. A strategy cannot spend the proceeds of a fill before its report is visible. Check outstanding orders and reservations at the end of the experiment. |
| Can I compare the profits? | For a partial close, identify the closed quantity, its entry cost, exit consideration, allocated entry and exit fees, fee assets and signed funding actually booked. Read the projection's fee and funding conventions before combining numbers. Opening fees still attached to inventory and unrealized P&L belong to different parts of the result. |
| Is the return economically executable under the chosen model? | Check initial and maintenance margin, the first observed breach, remaining positions and whether liquidation or funding cashflows were actually modeled. A funding-rate observation alone does not settle cash. A hypothetical continuation past an unresolved breach is a counterfactual. |
| Can the result be reproduced? | Retain the strategy version, effective parameters, exact input byte hashes, normalized stream identity, processed counts and outcome. A job can finish after a resource limit or on a shorter observed interval than requested. Compare the native evidence before ranking the run. |

When revisiting an old result, keep the original and link any derived result to its identity. Reproject from verified financial facts when only the reporting formula changed. Replay when inputs, visibility, execution timing, margin checks or a threshold used by a rule changed. Retrain from the last unaffected state when a corrected input or label entered a model update. A change to a displayed unit alone needs a metadata correction when the decision and training values are demonstrably identical.

### Trading costs and execution realism

Choose the assumptions that answer the research question. Zero fees and zero latency can isolate the predictive value of a signal. Label such a run as frictionless and keep its return separate from an estimate of attainable trading performance.

- Record three sources separately: the venue's instrument and fee rules, the account's actual fee tier or rebates, and the assumptions deliberately supplied for this simulation. A generic fee rate in a replay cannot establish an account's maker or taker rate.
- Inspect the simulated fills before adding a cost. A marketable buy that sweeps two ask levels already incurs the spread relative to the mid and the price difference across those levels. Charging those same amounts again understates the result. Competing orders, market impact and a maker's queue position require their own evidence or an explicit assumption.
- When execution matters, compare scenarios suited to the strategy. For example, keep inputs, initial balances and strategy fixed, then vary fees, the order's travel time or the delay before a fill becomes visible. Compare which orders filled, the quantities, fees, cash, open positions and subsequent decisions. Applying a fee or slippage adjustment to a completed P&L series is a sensitivity estimate. Only rerunning execution can show whether cash, margin, liquidity and later decisions still permit the same trades.
- With perpetuals, distinguish an observed funding rate from an actual signed funding cashflow. Report the model used for margin, the available marks and any first maintenance breach. Document the valuation and liquidation assumptions for remaining inventory or positions.
- Keep the effective fees, fee assets, delays, fill model, shared or independent liquidity, valuation basis and data limitations with each result. For a model the installed product does not supply, an Agent may use external code or its own research method. Link those assumptions and results to the native run and identify which outcomes the external calculation produced.

See the [research and execution parameter reference](research-parameters.md) for parameter owners, native defaults, configuration paths, and how to check the observable effect in the installed version.

### Reusing historical results from candidate d742502

The independent audit reproduced platform defects that can reverse a strategy ranking. Keep affected results marked for correction. A `COMPLETE` outcome records the engine's assessment of that run.

- Binance sparse depth updates produced incorrect absolute best prices, depth and imbalance in components. Component-plan Replay also ignored configured send and fill-visibility delays. Signals or executions that depend on these paths need a replay after correction.
- Invalid Spot asset mappings produced returns on idle cash. Spot realized P&L used inconsistent fee treatment, and Perp realized P&L could read zero after a profitable or losing close. For a completed run with sound identities and fills, the existing fills, fees and positions can support a corrected report.
- Perp margin and liquidation assumptions, legacy EMA research windows, B13 instrument and trading-grid bindings, and malformed Replay options have produced misleading outcomes. Establish which entry point and settings generated the result before reusing it.
- Candle price predictions could be labeled as ratios. Check the target's actual unit before interpreting coefficients or thresholds. Some native reports also need independent confirmation of input hashes and processed time bounds.

Funding observations, prediction-market resolution and freely available cash represent different facts. Check for actual funding or payout entries before counting those amounts as portfolio returns.

## Move an approved version to Paper

Use the validated request and its operator-issued approval in `submit_strategy_plan`. Read the installed version and actual Worker status. If the initial wait ended before readiness, follow the `request_paper_activation` procedure. Use `get_paper_strategy` to distinguish a proposal, an accepted order and an actual simulated fill. Keep the scoped STOP receipt when replacing a version. The exact approval, identity and reconnect fields are in [the lifecycle guide](../mcp/LIFECYCLE.md).

Research access, Paper deployment, venue account verification and real sending have separate grants or controls. When one is missing, report the operation, principal, resource and returned reason to the operator. Existing orders, fills, positions and unknown execution outcomes retain their economic responsibilities across a strategy stop or version change.

## Independent experiments

Use **Strategy center → Backtests & experiments**. All, Native backtest and External simulation share a paginated timeline. A native row opens its task. An external row shows the hypothesis, inputs, parameters, metrics, integrity checks and a link to the pinned Markdown. A report can link several experiments. Only actual task IDs in the report front matter or validated registration link to native receipts.

To migrate an existing study, leave the original report unchanged. Place a copy of its evidence under the same external `research-reports` root. Compute SHA-256 on file bytes. Call `register_research_experiment` with `preview: true` first. Check the proposed record and all verification states. Repeat with preview omitted to persist the exact payload. This example uses placeholders for the hashes.

```json
{
  "preview": true,
  "market": "Polymarket", "contract": "market-id / outcome-token", "direction": "Up",
  "status": "COMPLETE", "hypothesis": "Does a pullback remain profitable after fees?",
  "parameter_version": "v1", "parameters": {"minute": 7, "pullback": "0.05"},
  "window": {"start_utc": "2026-01-01T00:00:00Z", "end_utc": "2026-01-02T00:00:00Z"},
  "sources": [{"id": "public archive shard identifier", "sha256": "<input SHA-256>"}],
  "execution": "Trade-price estimate without visible book depth",
  "initial_capital": "100 pUSD", "fees": "historical coefficient per contract",
  "slippage": "0.01 pUSD per share", "latency": "2 seconds",
  "sample_size": 0, "metrics": {}, "result": "No eligible signals",
  "report": {"id": "prediction/study.md", "sha256": "<Markdown SHA-256>"},
  "evidence": [{"id": "prediction/evidence.zip", "sha256": "<evidence SHA-256>"}],
  "task_ids": []
}
```

Use UTC half-open intervals. Declare source IDs and hashes from the original acquisition. The server verifies local report and evidence bytes, not the content of third-party archives identified only by source metadata. Keep parameters and metrics compact (64 KiB total payload). Put full curves and raw results in the evidence. Do not include credentials. Failed, skipped or missing-data attempts use `FAILED`, `SKIPPED` or `MISSING_DATA` and a short documented reason. A stand-alone script or Replay run remains external.

Read back `read_research_experiment` with the returned `experiment_id`, then use `list_research_experiments` with `report_id` and verify the identical ID. The default list is external. Use `source: "ALL"` or `"NATIVE"` and pass the returned `before` object unchanged for the next page. Retry an identical registration to recover it. Include `parent_id` when revising a rule or window. Retain prior revisions and identify post-hoc changes. A missing file or digest mismatch invalidates that reference. Preserve the record and recover the original bytes or issue a revision.

See [recording and validation](../tools/research/polymarket/README.md#workbench-and-mcp) for the public Reader and held-out cost comparisons.

## Paired execution estimates

Use [frozen prediction studies](../tools/research/polymarket/README.md#frozen-prediction-studies) to replay each cash path independently and compare common signals separately. Inspect sampling bias, unsettled costs and skipped opportunities before attributing performance. Keep native results, later-book estimates, trade proxies and archive midpoints distinct.
