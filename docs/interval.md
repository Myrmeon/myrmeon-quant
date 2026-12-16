# Interval research plans

The public runner can discover markets and follow Binance Spot trades on a separate clock. See [interval series](interval-series.md).

The default source preview runs a native decision clock without a trading service, credentials, Python strategy calls or an order socket. The separate, explicitly pinned [loopback Paper harness](#controlled-paper) exercises the service path. It emits research evidence. A shadow intent cannot send orders. The optional Replay path below reserves virtual funds only. The existing event-driven IR, manifest v2 and Worker checkpoint formats stay separate.

## Run from a source checkout

Use the pinned Rust toolchain and a populated Cargo cache for offline builds. From the repository root in PowerShell, with the default Cargo target directory, run

```powershell
cargo build --locked --offline --release --manifest-path native/Cargo.toml -p myrmeon-core --features interval --example interval --example list_components --example validate_strategy_manifest
$exe = "native/target/release/examples/interval.exe"
$plan = Get-Content examples/interval/dual.json -Raw | ConvertFrom-Json
$header = $plan | ConvertTo-Json -Depth 64 -Compress
$header | & $exe compile
@($header) + (Get-Content examples/interval/demo.jsonl) | & $exe replay
$plan.sources.x.binding = "another/reference"
$plan.clock.period_ns = 50000000
$header = $plan | ConvertTo-Json -Depth 64 -Compress
@($header) + (Get-Content examples/interval/alternate.jsonl) | & $exe replay
```

Use the matching paths under CARGO_TARGET_DIR if set. On Unix omit .exe. The binding is the declared identity of the supplied source. To use another data stream supply its observations under the corresponding alias. Changing a label alone never opens a feed.

With [dual.json](../examples/interval/dual.json) and [demo.jsonl](../examples/interval/demo.jsonl), the 100 ms plan sees 105 and 102 at 4.0 s. The spread of 3 exceeds the threshold of 2. The 1 s price grid has four values 100, 103, 101, 105. The squared changes sum to 29. The 4.1 s grid confirms a second time and emits one shadow BUY of 10 units with a ceiling of 105. The ask then has age 150 ms. At 4.3 s its age is 350 ms against 250 ms allowed. The ask and spread are STALE, the action is INVALID, and confirmation resets. Switching to the alternate reference tape and 50 ms yields 20 evaluations with a reference of 106, a spread of 4 and confirmation at 4.05 s. The one-second statistic advances on its own grid.

## Input and time

Send one compact JSON plan on line one. Subsequent lines each contain a normalized scalar event. The [example generator](../examples/interval/recipes.py) is an offline fixture utility. The native binary runs the resulting JSON directly.

- Use UTC integer nanoseconds and decimal strings. Identify every stream with a unique alias, binding, role, unit, axis, retention, capacity, age, skew and lateness limits. A target is an observed ask. A read_only alias cannot receive an intent. A session has one explicit half-open interval up to a day. Phase is relative to its start. Use an explicit start and end even for quiet streams.
- Supply the stable merged prefix in (availability, alias, reception sequence, ID) order. Each alias needs increasing reception sequence numbers, including corrections. The caller supplies stable event identities and handles upstream duplicate removal. The engine ignores exact immediate repeats and rejects sequence regressions and conflicting current identities. Use a new plan for a source generation reset.
- In replay, use recorded available_at_ns or configure synthetic_delay_ns on that source and omit available_at_ns. The latter adds delay once to received_at_ns. Occurrence and receipt remain distinct. The strict lt clock freezes before equal-time arrivals. The le clock includes them. Late occurrence corrections can change current as-of queries. Previously emitted ticks stay frozen.
- replay emits every scheduled tick to the end, signals emits only intent and missed ticks. For injected shadow, send ordered events before the next due tick, then a line such as `{"through_ns":4000000000,"now_ns":4000000000}`. Interleave watermarks even in silence. At a strict boundary send equal arrivals after the tick. No implicit closing tick on shadow EOF.
- timer uses a UTC origin and monotonic elapsed time, a bounded stdin queue and an independent clock through session end. It stamps first admission locally. Omit availability, use lt and omit synthetic delay. A delayed producer cannot backdate a message. Over-budget ticks produce MISSED and reset confirmation. This mode requires an upstream event producer. It has no automatic Reader subscription.
- Each event has source, seq, id, occurred_at_ns, received_at_ns and value, or a fault such as GAP. Supply verified snapshots after feed repair. Reject or rebuild when a source has exhausted capacity. WARMUP, MISSING, STALE, GAP, CLOCK_SKEW, DOMAIN, OVERFLOW, CAPACITY and LATE remain distinct. A fault cannot be converted to true by NOT. Only use valid and if for deliberately optional inputs. The target ask must independently be healthy.

## Calculation and persistence

Use topologically sorted single-output nodes. The catalog command lists versioned operations. compile reports units, grid rates, source bindings, action scopes, history requirements and the normalized plan hash. Use up to 64 sources and actions each and 1024 nodes. Supply sufficient retention for lateness and any session-start or nested lookback. Each source stores up to capacity distinct axis times, including the held predecessor. An exhausted source remains blocked until a safe rebuild.

- asof uses event or available axis from the source. Use lt or le and subtract lag_ns from now or start. Optional node max_age_ns tightens the source horizon. Age is measured at the query cutoff. Event-axis twap and integral use a predecessor and piecewise-constant values on [end − width_ns, end), or start_offset_ns relative to session start. The integral unit is input times seconds. A bounded ordered index stores area and coverage prefixes. Late insertions repair the affected suffix.
- adaptive_mean and adaptive_ema take args [grid, period] with count as the maximum whole period (1 to 10000). Use a dimensionless period on the same grid or a constant. Invalid periods return DOMAIN. A mean needs the selected number of complete samples. EMA carries the prior value across period changes. A gap resets the running window. Both advance only with the grid and checkpoint their state.
- resample uses UTC or session phase and a positive step_ns. lag_ns shifts the completed sample cutoff. Use le with exact for unfilled grids. diff takes a positive count of periods. rolling_mean and rolling_sum need all 1–10,000 specified samples. Each grid update contributes once. Use hold to read a grid in a decision expression. The current implementation sums the bounded window for each new sample. It does not rescan the source archive.
- elapsed and remaining are seconds, progress is dimensionless, open is Boolean. Dimensionless quantities use unit 1. Normalize dimensional inputs explicitly before nonlinear transforms. Comparisons and addition require compatible units. Decimal values use eight places with checked signed mantissas and wider intermediates. Multiplication, division and mean truncate toward zero. Transcendental results use finite f64 with ties-to-even conversion. floor and ceil take a positive step in the same unit. if propagates only the selected value and an unknown selector stays unknown.
- Candidates within one group compete across targets. Ties suppress both, attempts and cooldown are shared. Each action declares exactly one positive size (shares or total_pusd), a limit node and a confirmation count. A total_pusd budget has at most six fractional places. Intent keys bind the plan, session, target, group, side, tick and attempt. Full output includes selected observations, visibility timestamps, input digest, values, conditions and counters. Use Engine::checkpoint and Engine::resume with an independently retained input prefix digest. Keep the envelope in trusted storage. Resume validates the schema, checksum, plan and prefix. The caller owns durable writes. No order journal recovery is implied.

## Agent discovery

In a development MCP environment place interval beside list_components. Both get_strategy_language and list_components expose a separate interval catalog, or report it unavailable. Call compose_strategy with only `{"interval": PLAN}`, validate_strategy_manifest with `{"request":{"interval":PLAN}}`, and get_component_plan with the returned plan_id. Use the returned plan in the CLI. Existing research and data scopes apply. The interval catalog is separate from installable Worker components. A saved interval plan cannot be installed through the old manifest path.

## Execution comparison and rollback

quote reads one independent arrival snapshot and BUY request per line. See [Rust tests](../native/myrmeon-core/tests/interval.rs). Specify one of shares or total_pusd, plus a fee model, rate, cash, minimum, tick, impact, order limit, decision and arrival times and book freshness. The core uses SimulatedBook, BuyBudget and prediction_taker_fee. Fixed FOK requires all shares. Budget FOK requires the executable principal after fee provisioning and exact venue-grid rounding. FAK cancels the remainder. Output gives actual levels, quantity, principal, fees, remainder and cash. Each quote is independent. For shared liquidity, reservations and financial replay use the interval backtest below. For a component program using PLACE_NATIVE, see [prediction immediate replay](#prediction-immediate-replay).

To roll back, stop the research producer, preserve the input tape, plan and matching interval checkpoint, then omit the interval build feature and remove its optional executable from the development tool directory. Rebuild old manifests with their matching engine. Never feed interval state into a Worker. Retain NEX gap protection where sequencing is required. Keep affected feeds inactive if reverting to a Reader without that protection. No database rollback or account change is required by these examples.

See [verification and scope](interval-validation.md).

## Registered datasets and a shared simulation account

Use the matching development binaries with the interval feature enabled in **both** crates. From the repository root, with the MCP Python dependencies already installed, run the following controlled example. Replace native/target if CARGO_TARGET_DIR is set.

```powershell
cargo build --locked --offline --manifest-path native/Cargo.toml -p myrmeon-core --features interval --example interval --example list_components --example validate_strategy_manifest
cargo build --locked --offline --manifest-path native/Cargo.toml -p myrmeon-runtime --features interval,polymarket-native --bin myrmeon-reader --bin myrmeon-strategy-worker --bin myrmeon-replay
python examples/interval/account.py native/target/debug/myrmeon-reader.exe native/target/debug/examples/interval.exe
```

[The example](../examples/interval/account.py) builds a temporary catalog using two actual Reader processes on synthetic wire messages. A reference trade in USDT gates a prediction-market order priced in pUSD. The signal compares the reference price with a threshold in its own unit. No currency conversion is implied. The example uses the regular MCP dispatcher with a grant test double. It creates no grant or account.

1. In a development MCP process, point MYRMEON_MCP_COMPONENTS_BIN at the built list_components executable and MYRMEON_MCP_REPLAY_BIN at the matching myrmeon-replay executable. The interval example must be beside list_components. Use get_strategy_language and compose_strategy with the interval plan. Use the plan_id returned by the compiler. The standard strategy deployment path does not accept this research schema.
2. Each plan source binding uses the dataset's exact `venue/product/instrument/channel`. Examples include `binance-spot/SPOT/BTCUSDT/TRADE` and `polymarket/PREDICTION_CLAIM/<instrument>/BOOK`. Use BOOK for a snapshot plus matching updates, paired by producer, instrument, schema and scope. Use BOOK_SNAPSHOT for a snapshot series. Projected values are trade, index, mark, observation close, quote ask or reconstructed book ask. Preserve original timestamps and digests. Omit synthetic_delay_ns on recorded feeds. Use a verified feed with adequate historical coverage. Archive attestation, when present, must pass. A complete decoder report alone cannot certify every upstream message.
3. Call run_interval_backtest with registered dataset IDs. Both interval tools require research and data. The request below illustrates the shape. Supply the actual digest and registered IDs. Optional sha256 and delta_sha256 pin the corresponding dataset contents.

```json
{
  "plan_id": "<saved plan SHA-256>",
  "datasets": [
    {"alias": "x", "dataset_id": "reference-trades"},
    {"alias": "y", "dataset_id": "outcome-snapshots", "delta_dataset_id": "outcome-changes"}
  ]
}
```

Omitting execution returns SIGNALS_ONLY. To simulate, add a top-level execution object like the one below. All numbers are synthetic examples. Replace base with the exact outcome instrument. The target source's unit must equal quote. Set the registered binding freshness explicitly. A freshness of zero permits only the current cut. The stricter of binding freshness and max_age_ns applies to new orders and simulated arrivals.

```json
{
  "target": "y", "base": "<outcome instrument>", "quote": "pUSD",
  "capital": "10", "fee_bps": 500, "send_delay_ns": 10000000,
  "fill_visibility_ns": 150000000, "deadline_ns": 600000000,
  "time_in_force": "FAK", "tick": "0.01", "step": "0.01",
  "min_qty": "1", "min_notional": "0.01", "max_order_notional": "10"
}
```

The single simulated strategy uses fixed capital, up to 16 open orders, an in-flight notional cap equal to capital and a 100% price band. Optional positive max_position_notional and max_account_position_notional require confirmed_position_basis of OUTCOME_FIFO_PUSD or SPOT_REFERENCE as appropriate. Omitted or zero position caps are disabled. The replay applies recorded filters when present and rejects conflicting declarations. Supply the appropriate historical tick, quantity step, minimums and fee rate. The prediction-market taker formula uses per-fill rounding. Spot uses the existing default simulated fee policy.

- Share actions use `"shares":"3"`. FAK may partially fill. FOK checks all visible depth before consuming any. These are simulation semantics only.
- Prediction budget actions use `"total_pusd":"1"` alone, FAK or FOK, and a 0.000001 share step. The ceiling includes fees. Apply minima to the executable principal and its corresponding quantity at the limit before matching. A valid FAK may fill below that minimum. FOK cancels without consuming liquidity if the full executable principal cannot be spent. Do not combine shares with a budget or mix sizing modes in one single-plan account.
- The receipt separates `executable_principal`, `fee_reserve` and `grid_dust`. The account still reserves the authorized total. With zero fees, a 0.70 limit and a 0.01 tick, a 5 pUSD ceiling gives 4.99996 pUSD executable and 0.00004 pUSD rounding dust. The same calculation applies to ordinary prediction budget Replay with a recorded or declared tick. Simulations without tick metadata retain their original precision assumptions. The venue can enforce additional constraints.
- Earlier simulated arrivals and reports run before observations at an equal timestamp. Strict decisions run before equal-time observations. Inclusive decisions run after them. Orders created on a tick are admitted before zero-delay responses from that tick. Beyond coverage, outstanding orders remain uncertain with reservations intact. The entire history must pass the native quality check. A GAP in online input invalidates the dependent book until a new complete snapshot.
- Read `read_interval_result` with `{"run_id":"<result SHA-256>","section":"trace","offset":0,"limit":10}`. Other sections are receipts, orders and fills. Follow next_offset until null. Join trace and risk receipts by intent_id, receipts and orders by decision, then orders and fills by order identity. SHADOW_ONLY describes the graph's candidate. Only the simulation receipt and venue reports establish simulated admission and fills.
- Runs are synchronous and bounded to 4,096 ticks, 16 MiB of serialized tick detail and 2,048 candidate submissions. Per-principal results are written atomically under interval-runs and checked against their content digest on each read. The same run with identical inputs and binary returns the same result ID. The final account is independently rebuilt from the opening state and emitted economic events. A mismatch fails the run. This check does not provide durable mid-run recovery.

### Worker inputs

Use `myrmeon-strategy-worker --interval-recorded` for a recorded injection or `--interval-shadow` for a read-only local timer. The first stdin line is the compact plan JSON. Subsequent lines are individual, unmodified normalized Reader events. Send the merged stream in visibility order, breaking ties by source name and source sequence. Keep a single producer per binding. Conflicting identities fail closed. The shadow clock uses strict visibility, stamps local admission after decoding and never backdates a delayed event. The timer advances through quiet periods. Output is one JSON decision per tick. An upstream consumer must supply the rows. These commands do not start subscriptions, access private accounts or submit orders. To return to the previous event-driven path, omit the optional flags and interval feature. Keep the corresponding saved reports, datasets and plan together.

### Controlled Paper

For an isolated process check, use [paper.py](../examples/interval/paper.py). It supplies a static simulated account and an independent PostgreSQL cluster. Use a new private output directory for each run. The fixture writes temporary database and IPC credentials there. Keep raw configuration and database files private. The script stops its child processes after verification. It does not touch an installed service.

From a source checkout, use the development Python environment with the MCP SDK and pg8000, plus local PostgreSQL binaries. With a populated Cargo cache and the default target directory, run

```powershell
cargo build --locked --offline --manifest-path native/Cargo.toml -p myrmeon-core --features interval --example interval
cargo build --locked --offline --manifest-path native/Cargo.toml -p myrmeon-runtime --features interval,polymarket-native --bin myrmeon-trading-service --bin myrmeon-strategy-worker --bin myrmeon-reader --bin myrmeon-journal --bin myrmeon-sim-venue
python examples/interval/paper.py native/target/debug/myrmeon-reader.exe $PgBin $NewOutputDirectory
python examples/interval/paper.py native/target/debug/myrmeon-reader.exe $PgBin $AnotherNewDirectory --terms
```

The harness starts the Worker with `--interval-paper WORKER_JSON`. Both the Worker and Service files carry the same `interval_paper` object. Use `interval-paper/1` for fixed-share FAK only or `interval-paper/2` for an explicit FAK/FOK choice and either shares or a fee-inclusive budget. Copy the construction in `exercise` for the exact fields. The two Readers publish a reference trade and a prediction book. The Worker subscribes to the declared channels. Supply both snapshot and delta bindings for the execution BOOK. UTC nanoseconds and strict visibility apply. Static price and quantity constraints use decimal strings. Each v1/v2 plan permits a single rule, one immediate buy attempt, one prediction target, at most one million grid points and a positive late budget. Use only isolated, trusted local test programs. The Service checks the installed program identity and bounds. It relies on the Worker to evaluate the graph.

The plan fingerprint identifies the strategy version across restarts. The full configuration additionally pins the transport manifest and schedule. The normal signed market ticket, session, generation, risk and Gateway checks still apply. A newer book, a gap or an expired deadline can invalidate a candidate. The decision grid determines the order creation time. The original cut retains its timestamps. Correlate the graph candidate with PAPER_SUBMITTED by intent_id, then use decision_key to find the receipt and Journal order. PAPER_SUBMITTED only establishes a local IPC write. A venue fill and the corresponding economic event establish simulated execution.

Keep the Worker attempt_file at a stable, private, per-run location. It is created exclusively and synced before submission. An ambiguous attempt blocks automatic retry even if the process died before the write. Reconcile the service history, venue tape, account witness and durable journal before changing runs. A recovered Service stays stopped. Preserve the old files and unresolved orders. For rollback, leave the lane stopped, reconcile it and start any legacy example separately with its own compatible inputs. Do not apply an old checkpoint to this run.

This is a CLI-only engineering check. MCP backtests and read-only shadow commands cannot activate the Paper route. Standing orders, managed capital, Live and private venue connections are unavailable from this entry.

For v2, pin `fee_bps` and `order_deadline_ns` alongside the plan and `time_in_force`. Put the single size field on the plan action. Use `myrmeon-strategy-worker --interval-paper-manifest WORKER_JSON` to inspect the generated manifest. A matching Paper execution authorization must already be present on the isolated Service. Changing the schedule, amount, TIF or fee pin changes the authorization digest. The harness creates a simulation-only grant in its own fixture. The simulator receives v2 terms in a distinct protocol frame. An older venue cannot silently interpret FOK as FAK. Fixed-share immediate BUY is a simulation convention. The current native Polymarket immediate BUY path uses a collateral amount.

### Shared binary portfolio replay

Run the [two-leg fixture](../examples/interval/portfolio.json) from the repository root with an interval-enabled Replay binary.

```powershell
cargo build --locked --offline --manifest-path native/Cargo.toml -p myrmeon-runtime --features interval,polymarket-native --bin myrmeon-replay
Get-Content -Raw examples/interval/portfolio.json | & native/target/debug/myrmeon-replay.exe --research
```

Use `action=interval_portfolio` and `schema=interval-portfolio/1` only for bounded offline research. The caller supplies a verified binary condition, exhaustive mutually exclusive outcome asset IDs, pUSD collateral, a unit payout and complete ask snapshots. The fixture uses synthetic data. No account connection or redemption operation exists here.

- Use one scope per request. Each strategy has a stable ID, integer priority, first-leg capital bound `max_unhedged` and one entry plan. Same-time decisions use the same visible prefix. Lower priority numbers go first, then strategy ID. Accepted orders reserve cash immediately from one shared DomainLedger. They compete for the same remaining depth at arrival. Outstanding orders reserve the full amount and contribute no future payout to admission.
- Supply strictly ordered `tape` rows by availability, source, sequence and identity. Each row contains an interval event and, for valid outcome rows, the full ask ladder. The event value must match the best ask. Set a fault on invalid rows. Use the outcome ID as the source name and bind it to `<venue>/PREDICTION_CLAIM/<asset>/BOOK`. The visibility boundary is strict. Simulated reports are visible upon arrival. Missing or stale evidence at arrival leaves funds reserved and the affected owner uncertain. Replay the same immutable input prefix to reconstruct that state.
- Use `ORDER` for ordinary fixed-share or budget buys. `TARGET` takes a share target and deducts owned shares and known pending buys. Reductions are explicitly unsupported. An optional `MATCH_FIRST` hedge uses the opposite asset, gated on an actual first fill. Its configured shares cap the size. The hedge uses the first fill quantity, checks the per-pair cost ceiling against paid cost plus the full reserve, and stops on rejection, timeout or incomplete matching. Paired plans allow one attempt per leg. Use each plan's clock window and the leg's delay and deadline in nanoseconds. The earlier of window end and exclusive order deadline applies.
- `scenario_pnl` follows the declared outcome order. Before credit it values only matched inventory and deducts principal and fees. `worst_loss` is based on matched positions. `loss_bound_with_reservations` also charges all frozen cash, conservatively including pending hedges. Account `max_loss` applies to this bound. An actual credit replaces the scenario projection with settled cash. The result includes owners, reserved assets, unpaired shares, event identities and a ledger digest.
- To simulate settlement, append facts with stable `id`, `at_ns`, `winner` and `kind` in the order `RESULT`, `REDEEMABLE`, `CREDIT` at or after close. Only CREDIT moves simulated cash and consumes lots. Identical facts are idempotent. Conflicting identities, contradictory outcomes, missing stages or unresolved orders prevent credit. Keep `through_ns` at or after the last supplied fact. Bounds are 32 strategies, 8,192 leg evaluations, 65,536 tape rows and the Replay request size limit.

For MCP, call `run_interval_portfolio` with `spec` equal to the parsed example document. The inline request, including its action, is limited to 2,000,000 UTF-8 bytes. Inspect the returned evidence class, digest, owner balances, reserves, scenario P&L and event count. Pass the returned `run_id`, `section="events"`, an offset and a limit to `read_interval_result`. Both tools require research and data access. These caller-supplied snapshots and resolution facts are simulation inputs. For archive-backed runs with dataset checks, use `run_interval_backtest`.

This entry does not run through Service or create durable exchange orders. [Calendar rollover](interval-rollover.md) is separately available for recorded and injected shadow inputs. Neither entry changes the installed program.

### Prediction immediate replay

For the ordinary component-plan Backtest path, keep the native program unchanged and compose a **separate research manifest**. The [runnable MCP example](../mcp/tests/verify_prediction_immediate_replay.py) includes the complete market binding, inline book, strategy and replay configuration.

1. Register an isolated prediction target with `register_backtest_target`. Use the outcome instrument as base, pUSD as quote, the historical fee coefficient in `fee_bps` and the market's `price_tick`. Optional `min_qty` and `min_notional` apply at submission. A fee-inclusive buy cannot enforce a simultaneous maximum fill quantity or a custom share step.
2. Set `prediction_immediate_replay: true` and a positive `order_deadline_ns` in `compose_strategy`. The projection accepts Polymarket `PLACE_NATIVE` FAK/FOK with a price operand and exactly one size. Use `total_pusd` for BUY and `quantity` for SELL. Keep the original program digest, deadline and Backtest authorization together. A SELL requires sufficient available inventory.
3. Submit the generated request through the normal backtest path. Review the original action, `orders_log[].simulated_native_tif`, venue disposition, fills and booked costs. Each action keeps its own TIF even within one decision. Replay checks the same maker/counter grid as the native adapter. A failed FOK leaves the ladder intact. Unknown coverage never implies a fill.

The opt-in capability `PREDICTION_IMMEDIATE_REPLAY` is exclusive to BACKTEST. The Service and Worker reject it even with a matching digest. There is no projection for a resting queue, GTD expiration or conditional orders. Omit this flag for ordinary strategies. A venue execution grant is separate.

### Scheduled groups on the Paper Service

Use [group_paper.py](../examples/interval/group_paper.py) for the runnable configuration. Set `interval_paper.schema` to `interval-paper/3` on both processes. Pin a single strategy, aggregate `max_loss` in pUSD and 1–32 slots. Each slot contains a unique ID, nonnegative priority (lower first, then ID), `max_unhedged`, V2 binary market metadata and a nested v2 spec. Predeclare every outcome on the simulated venue and the Service. The slots share one economic strategy book and the same fee upper bound and dispatch deadline. Each slot has its own graph and window. Timing windows can cover consecutive contracts with a shared reference subscription.

A dependent slot specifies `after` and `pair_cap` in pUSD per pair. Its shares bound the actual confirmed first-leg quantity. Pairing requires opposite sides of the same verified condition and session. Only a terminal first order with reconciled fills known strictly before the grid can enable the second. An unresolved first leg cannot fund a hedge. The aggregate loss check includes paid amounts and outstanding cash reservations, less only matched holdings of mutually exclusive outcomes. This credit affects scenario loss only. It cannot create spendable pUSD.

`INTERVAL_SETTLED` means the Service has terminal order evidence. Check the Journal separately for durability and resolution records for payouts. Missing final evidence at schedule end gives a bounded wait and `RECONCILIATION_PENDING`. Preserve the attempt file, Journal and venue tape. The Service rejects a fresh installation when the same strategy has unresolved orders, reserves or inventory carried over from an earlier schedule. Reconcile before starting a new run. A configuration change cannot authorize replaying the old attempt.

### Native loopback

[The controlled fixture](../examples/interval/native_controlled.py) uses `interval-controlled/1`, an explicit V2 market, a single fee-inclusive FAK/FOK buy and the pinned `LIVE_CONTROLLED` Service. The CLI reuses the interval Worker entry. The signed order goes through the existing adapter to a local TLS peer with synthetic credentials. The simulator supplies finality evidence locally. A submission event (`CONTROLLED_SUBMITTED`) indicates Worker IPC only. Require independent venue and ledger evidence. No production endpoint or real account is supported by this harness.

Run from the repository root with the test Python dependencies (including pg8000, eth-account and the Polymarket peer dependencies), PostgreSQL binaries and fresh output paths. Keep all fixture output private.

```powershell
cargo build --locked --offline --manifest-path native/Cargo.toml -p myrmeon-runtime --features interval,polymarket-native --bin myrmeon-reader --bin myrmeon-strategy-worker --bin myrmeon-trading-service --bin myrmeon-control --bin myrmeon-sim-venue --bin myrmeon-journal --bin myrmeon-replay
$reader = "native/target/debug/myrmeon-reader.exe"
python examples/interval/group_paper.py $reader $PgBin $NewGroupDirectory
python examples/interval/native_controlled.py $reader $PgBin $NewControlledDirectory
```

To stop the pilot, stop admitting new intents, keep the Service processing reports and confirm its durable cursor, outstanding orders, inventory and balances. Retain evidence for every unresolved exposure. Restore a compatible plan only after reconciliation. The previous event-driven setup needs no interval configuration. Never restore an older book over newer financial events.

## Multi-source interval nodes

Use [public reference bindings](interval-series.md) for the series runner. Operators are lowercase. All numeric outputs retain the interval fixed-point scale. Use asof or same-phase resampling to align the evaluation clock before subtraction. The basis and time_aligned_diff operations subtract their two aligned, same-unit arguments. For an explicit timestamp divergence limit use the freshness skew rule.

* median and weighted_mean exclude unavailable input values only when an explicit positive count permits fewer valid observations. Otherwise all values are required. Supply alternating value and strictly positive dimensionless weight nodes for weighted_mean. Invalid weights invalidate the result. Repeated value-node IDs are rejected. Separate aliases do not prove independent venues.
* valid_source_count counts valid same-unit argument nodes, including zero values. The limit is 64 inputs. rolling_median uses count consecutive grid points, including the current point. An even median averages the middle pair with truncation toward zero.
* source_age and local_age accept input and return seconds from event time and reception time respectively. Age calculation requires a valid observation. For QUOTE_LOCAL use only local_age. Event-age and cross-exchange event skew filters cannot be satisfied by receipt time alone.
* A reference gap clears that source history, dependent frozen and rolling values and their confirmation counters. Existing attempts remain consumed. Rebuild through fresh observations.
