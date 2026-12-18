# P1 M3 loopback acceptance tooling

Test-only harness for the Polymarket P1 execution upgrade. It never reads a real
profile, credential, account, exchange or production database. Every live lane
uses a fresh temporary profile, a fresh isolated PostgreSQL cluster/database and
a numeric-loopback synthetic peer (HTTPS CLOB + Polygon RPC + optional raw user
WSS). Scratch directories live outside `--out` and are removed at process exit
(unless `--keep-scratch` is passed).

The M3 minimum is implemented now:

| Case | What runs | Status today |
|---|---|---|
| `R1` | Derive all 8 ceilings/expected peer posts from `tools/fixtures/resource-cases.json` (including 999/10, stale balance, failed observation, equal-by-coincidence and the 9.58 unsafe path) | model rows `DERIVED` (9) **plus** required live row `live_resource_boundary` = `NOT_IMPLEMENTED` |
| `T07a` | Offline isolated consumer replay of the four reduced C3 facts in `tools/fixtures/c3-events.json`: original restart after 7, replay restart after 12, duplicate/reverse delivery and late fill | model rows `OFFLINE_PASS` (8) **plus** required live row `live_pending_recovery` = `NOT_IMPLEMENTED` |
| `P` / `PREWAKE` | Focused early-REST-wakeup probe: GTC BUY 10 @0.50, new fill 6 at t0, still 4 resting. Measures actual new-fill order/trades/receipt queries and verified `FILL_APPLIED`, for private stream off vs on | `/p1-tooling-final-P`: 3 phases × off/on all `OBSERVED_PASS` (on first new-fill query ~4.5-4.7 ms vs poll due 284-1816 ms); stale-REST and CONFIRMED variants also observed (`p1-tooling-final-stale`, `p1-tooling-final-confirmed`). Pre-H1 builds get on-lane `PENDING` |

`T01`–`T06`, `T08` are accepted CLI names but are recorded as
`NOT_IMPLEMENTED` by this minimal harness. They will be exercised by the one
integrated acceptance after the runtime accepts the formal pass; P is a paired
measurement, not a separate permanent gate or a hint-only claim.

### Coverage classification (E07/E09)

The manifest checks `coverage` over exact `(case_id, variant)` pairs and never
over summary rows alone:

* `model_only_cases` — cases whose model-derived rows are required but which are
  not live evidence (`R1`, `T07a`).
* `required_live_cases` — cases that require at least one real observed row
  (`R0`, `R1`, `T01`–`T08`, `T07a`, `P`).
* `missing_live` — required cases that still have no `OBSERVED_PASS` live row.
  `R1`/`T07a` carry an explicit required `live_*` row that is currently
  `NOT_IMPLEMENTED`, so they stay listed here until a real loopback exists.
* `invalid_statuses` — a model-only row carrying `OBSERVED_*`, or a live row
  carrying `DERIVED`/`OFFLINE_PASS`, is invalid masquerading and makes
  `rows_complete` false.

`--require-observed` returns exit 2 whenever `missing_live` is non-empty. Because
R1/T07a now carry an explicit live row, `--cases R1,T07a` alone exits 2 (a model
row is not a live pass). `--cases all` includes `R0` and ten
`NOT_IMPLEMENTED` live rows.

## Run

```powershell
$py = (Get-Command python).Source
$src = (Get-Location).Path
$bins = Join-Path $src 'target-controlled/release'
$pg = Split-Path (Get-Command initdb).Source
$out = Join-Path $env:TEMP ('p1-loopback-' + [guid]::NewGuid().ToString('N'))

# Static minimum, no binaries or PG:
& $py -B -u "$src\tools\check_p1_loopback.py" --out $out --cases R1,T07a

# Focused probe (one shared PG cluster, fresh DB per lane; default phase after_poll):
& $py -B -u "$src\tools\check_p1_loopback.py" `
  --bins $bins --pg-bin $pg --out $out `
  --cases P --mode paired --phases after_poll --samples 1 --seed 2319 --poll-ms 2000

# Broader probe (3 poll phases, several orders per lane; no database per order):
& $py -B -u "$src\tools\check_p1_loopback.py" `
  --bins $bins --pg-bin $pg --out $out `
  --cases P --mode paired --phases after_poll,mid,near_next --samples 8 --poll-ms 2000

# Pure unit checks (no PG, no binaries):
& $py -B "$src\tests\check_p1_tooling.py"
& $py -B "$src\tests\check_r1_tooling.py"   # legacy peer regression
```

`--mode single` runs only the on/default lane (or use `--mode paired` for the
same-input off baseline). `--allow-pending` exists for development runs only;
it never hides failures or redaction leaks. `--keep-scratch` keeps the temp
scratch directory outside `--out` for debugging.

Exit codes: `0` all selected rows passed and `rows_complete`; `1` a failure,
redaction leak or incomplete row matrix; `2` a required row is
`PENDING`/`NOT_IMPLEMENTED`/`UNSUPPORTED` (unless `--allow-pending`).
`P1_LOOPBACK_RESULT {...}` is printed for scripts. `--allow-pending` is a
development flag only and is rejected together with `--require-observed` or a
full `all` selection.

## Outputs

* `cases.csv` — template columns: `case_id,variant,input,expected,status,observed,evidence_path,build_id`
* `timings.csv` — per-sample segmented timings, sources, missing fields, retry/query counts
* `manifest.json` — bin SHA-256s, build id, fixture hashes, git ref/commit read from `.git`, seed, argv, clock basis, status counts, artifacts and redaction result
* `manifest.process_identity` — E01: per-lane live PID, process creation time,
  actual image path and SHA-256 (read from `Win32_Process`), matched to the
  hashes taken from `--bins` (and, for the Python peer, the interpreter image
  that actually runs it — a venv launcher resolves to the base interpreter).
  Each lane summary keeps the full `process_identity` block with role, expected
  hash/source and `build_match`. A lane fails when a required live role
  (`supervisor`, `trading-service`, `journal`, `reader`, `peer`) is absent or its
  live image hash does not match this build.
  `manifest.process_identity.build_closure.git_dirty` records whether the run
  came from a clean commit; a dirty worktree hashes match `--bins` files but are
  not a frozen-commit build. `manifest.unmeasured_timings` lists the blank
  timing fields and why (`t_strategy`, `t_inventory`, `t_core_fill`,
  `t_receipt_verified`, `t_worker_notification`, `t_sellable`).
* `proof/<case>.json` — hash-bound findings and check map
* `raw/<case>/...` — `peer.jsonl` request/receipt/hint timestamps, `journal-events.json`,
  `service-status*.json`, `h1.json` (when written), `venue-config.json`, `samples.json`,
  `lane-summary.json`, `p1-control.json`, derived resource rows / replay scenarios
* `scratch` is outside `--out` (temporary) and contains tokens/synthetic credentials; it is never part of the deliverable.

`manifest.artifacts` hashes every deliverable file. `manifest.redaction` checks
synthetic account keys, PG password and control tokens did not leak into `--out`.
Evidence snapshots use the existing `check_r1_acceptance.Evidence` allow-list
(`SAFE_FILES`) plus explicitly sanitised extras; `service.json`/`supervisor.json`
tokens are never copied.

## What the probe actually proves

A H1 WSS hint is only an early-wakeup signal. A sample passes only when all of
these are observed:

1. The peer generated the new fill at t0, independently of any query.
2. A real REST (or receipt-RPC for a CONFIRMED hint) request **returned the new
   fill** — `/data/order` has `size_matched=6`, or `/data/trades` contains the new
   trade id/transaction hash, or `eth_getTransactionReceipt` is non-null.
3. With no source delay, the first new-fill query happened before the normal next
   poll was due (`baseline_next_poll_due_rel_ms`, from last pre-t0 `/data/order`
   completion + `reconciliation_poll_ms`), with a 10% safety margin.
4. Durable `FILL_APPLIED` for 6 exists once; order still has 4 remaining; no
   duplicate fill; no re-post; cancel cleanup leaves CANCELED.
5. For H1-requested lanes: WSS authenticated/subscribed and at least one hint was
   sent. If H1 does not connect, the lane is honestly `PENDING`, not passed.
   If H1 connects but no actual new-fill query is early, the lane fails.

For `--rest-visible-delay-ms > 0` or `--receipt-visible-delay-ms > 0`
(insufficient/exception evidence) the probe passes only if an early query is
observed **and** the verified fill is not booked before the peer/RPC actually
exposes it; the final fill query must still be a real one. A stale-REST hint is
reported as `hint_first_early_wake_only_followup_late` with
`new_fill_query_before_baseline_due=false` — the early query returned the old 0,
no fill was booked, and the verified fill only arrived after the follow-up at
~2.0 s; this is **not** an early-verification speedup claim. A CONFIRMED trade
hint can use the existing receipt verifier and is reported as
`hint_first_early_receipt_fill` with `first_new_fill_source=receipt` (order/trades
may still be stale; only the RPC receipt yields the fill). `--hint-status MATCHED`
sends wake-only trade hints (no transaction hash); `--hint-status CONFIRMED` sends
the valid 32-byte hash which r14 may seed into the existing receipt/RPC
verification path. DELAY controls are independent:
`--hint-delay-ms`, `--rest-visible-delay-ms`, `--receipt-visible-delay-ms`,
`--balance-visible-delay-ms`; fill generation never depends on a query.

All relative milliseconds are `(perf_counter_ns event − peer fill_generated perf_ns)/1e6`;
negative means before t0. `timings.csv` also includes `t_post`, `t_ack`,
`t_handoff` (Journal observation times), `t_core_fill`, receipt verification,
`t_cancel`, order/trades/receipt query counts, `first_new_fill_source`
(`order`/`trades`/`receipt`/`none` — the source of the query that actually
returned the new fill), classification and H1 status counters.
`t_strategy` and `t_inventory` are intentionally blank: this personal-line probe
does not measure them, and the strategy callback/inventory gate is pending the
integrated acceptance. `manifest.timing_clock` reports the peer
`wall_ns − perf_ns` offset spread; on this host it is ~0.2 ms, supporting a
same-host QPC basis.

E08 additions: `t_trigger_rel_ms` is the driver's control-write time (`t0` is
still the peer fill generation event); `t_journal_fill_seen_rel_ms` is the first
durable Journal observation of `FILL_APPLIED`; `t_peer_header_logged_rel_ms` and
peer query times are peer-side only. `event_mono_spread_ms` checks the runtime
event `event.mono_time.ticks_ns` against the driver QPC clock for every observed
Journal row (spread of the offset, not an assumed shared boot).
`t_sellable`, `t_worker_notify`, `t_strategy`, `t_inventory`, `t_core_fill` and
`t_receipt_verified` remain blank and are listed in `missing_fields`; the
harness never substitutes a peer or Journal timestamp for them.

## Peer additions (`tools/polymarket_native_peer.py`, all opt-in via `peer.json`)

Legacy fixtures without a `p1` object behave as before. With `"p1": {"wss": true}`
the peer also:

* serves TLS raw user WebSocket at `127.0.0.1:<port>/ws/user` using
  `native/myrmeon-runtime/tests/binance_fixture/localhost.pem`;
  `peer-ready.json` gains `"wss": "127.0.0.1:<port>"`;
* accepts the canonical user subscription `{"auth":{"apiKey","secret","passphrase"},"type":"user"}`
  (JSON comparison, not byte order; loopback secret is the exact configured
  `api_secret` text), replies text `PONG` to text `PING`, handles WS control
  ping/pong/close, and never logs the auth frame or secret;
* watches `p1-control.json` (outside `peer.json`). Actions:
  * `fill`: `{venue_order_id, shares, principal?, fee?, rest_visible_after_ms,
    receipt_visible_after_ms, balance_visible_after_ms, hint, hint_events,
    hint_status, hint_delay_ms, hint_burst, hint_interval_ms}`. The fill is
    appended at t0 independently of requests; REST order/trades, RPC receipt and
    CLOB/chain balance visibility are gated independently;
  * `hint`: send extra order/trade frames for existing fills;
  * `show`: `{venue_order_id, source: "rest"|"receipt"|"balance", tx?}` release one gate;
  * `disconnect`: close subscribed WSS clients.
  * `both_own_fill`: `{maker_order_id, taker_order_id, shares, principal?,
    maker_fee?, taker_fee?, tx?, maker_log_index?, taker_log_index?,
    rest/receipt/balance/chain_visible_after_ms}` — two own orders (opposite
    sides) share one transaction with two `OrderFilled` receipt logs at distinct
    positions (default `0x5`/`0x6`), distinct order hashes and distinct native
    trade ids `137:<tx>:<logIndex>`. Both `/data/trades` rows name the real own
    counterparty instead of a synthetic id. Logged as
    `p1_both_own_fill_generated`.
  * `advance_block`: append a no-change finalized head (fresh hash, same
    balances/fill facts) without rewriting any existing block. Logged as
    `p1_block_advanced`.
* logs `p1_fill_generated` (perf/wall ns, fill tx/trade id, visibility delays),
  `p1_wss_hint_sent`/`skipped`, WSS open/subscribe/ping/pong/auth-failed and
  `p1_visibility_released`; every REST/RPC log row carries `started_perf_ns`,
  `started_wall_ns`, `received_perf_ns`, `received_wall_ns`;
* raw user frames match the docs/r14 contract: order frame includes
  `id, owner, market, asset_id, side, type, order_type, status, original_size,
  size_matched, price, associate_trades, timestamp`; trade frame includes
  `id, taker_order_id, market, asset_id, side, size, price, status, maker_orders
  [{order_id,matched_amount,price,asset_id,side,owner}], transaction_hash?,
  timestamp`. MATCHED hints omit the hash; CONFIRMED includes the 0x+64hex tx.
  The maker leg carries our own venue order id so the wake layer can attribute
  it; the top-level `taker_order_id` is a synthetic counterparty unless
  `p1.taker_is_own` is set.
* `/data/trades` rows now carry the stable `id` (`trade-<sha256(tx) prefix>`) and
  `maker_orders[].order_id/matched_amount` alongside the old
  `taker_order_id`/`transaction_hash`, so r14 can match hint coverage against
  trade rows. Synthetic `owner` is omitted from REST rows and peer logs.
* E05 own-role separation: the default `p1` fill makes the own order the maker
  leg (top-level `taker_order_id` is synthetic); `"taker_is_own": true` makes the
  own order the top-level taker (`taker_order_id == own order id`, WSS
  `trader_side=TAKER`) with a synthetic maker leg; `both_own_fill` makes both
  legs own orders. WSS `trader_side` and maker-leg `owner` follow the actual
  role instead of one fixed value.
* E04 immutable chain cuts: with any `p1` fixture the synthetic Polygon chain
  allocates a new block only when balances/fill facts change; old
  `(number, hash, state)` cuts are never rewritten. `eth_getTransactionReceipt`
  returns all logs for the same transaction anchored to the original block even
  after `advance_block`; repeated reads keep the new head.
* `unsettled`/`receipt` visibility: `eth_getTransactionReceipt` returns null
  until the fill's receipt gate opens; `eth_call` balance and CLOB
  `/balance-allowance` use the balance gate. Existing `allow-finality`,
  `external-deposit.json`, `external_order_fixture`, pagination, `duplicate_fill_rows`,
  `fail-order-queries`, `block_ack`, `cancel_fill`, `initial_fill_shares` are unchanged.

H1 config written by the harness into `service.json -> venue.h1` (r14 contract):

```json
{"enabled": true, "url": "wss://localhost:<port>/ws/user",
 "ca_der": "<repo>/native/myrmeon-runtime/tests/binance_fixture/ca.der",
 "ping_ms": 10000, "pong_timeout_ms": 5000, "connect_timeout_ms": 3000,
 "reconnect_ms": 200, "max_reconnect_ms": 2000, "queue": 256,
 "status_file": "<out>/h1.json"}
```

The off lane removes `venue.h1`. The on lane sets it explicitly; if the binary
ignores the key (pre-H1 build), no WSS connection appears and the lane is
`PENDING`, never passed. `p1_peer_errors` records TLS/auth failures so a real H1
handshake bug is `FAIL`, not silently pending.

## Honest gaps / blockers

* R1 live resource-boundary loopback (`R1.3a/b`) is not claimed; only the
  fixture derivation runs plus an explicit `live_resource_boundary`
  `NOT_IMPLEMENTED` row. It needs a live order builder and account-watch/Gateway
  observation on the candidate.
* T07a's live process-exit/REST-recovery half is not claimed; only the offline
  C3 consumer replay runs plus an explicit `live_pending_recovery`
  `NOT_IMPLEMENTED` row.
* Integrated personal + synthetic-strategy acceptance (including default-ON
  private stream after the formal pass, verification/freeze/recovery and
  `t_strategy`/`t_inventory`) is pending the M1/M2/M4 wiring. Do not read the
  paired `P` probe as a substitute for that single integrated gate.
* T01–T04/T06/T08 minimal scenarios are not yet wired; peer already supports
  delayed REST/receipt/balance, hint bursts, WSS disconnect and restart helpers.
* `R0` and T01–T06/T08 remain `NOT_IMPLEMENTED`; `--mode m4` therefore cannot
  pass and is not claimed.
* E08's in-event sellable/worker-notification timestamps are not emitted by this
  candidate; only trigger, Journal observation, peer visibility and the
  event-clock offset spread are recorded.
* E01 process identity needs a local `Win32_Process` CIM read (PowerShell). On a
  host without it the lane is `FAIL`/unverified, never silently passed.
* No real funds, credentials, production database, installation, STOP or release
  state is touched. Tests are synthetic loopback only.
