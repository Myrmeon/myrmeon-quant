# Native exit scheduling

The core [exit_schedule module](../native/myrmeon-core/src/exit_schedule.rs) sizes
reductions from reconciled positions. It is a deterministic Rust library API.
It has no connection to an account, no authority to submit orders and no timer
of its own. The manual wind_down JSON does not yet accept these settings.

## Time and sizing

Single-instrument strategies can also use a numeric EXIT_SLICE operand
in the component plan. It uses the same Rust sizing code at decision time.
The following synthetic operand uses a signed initial position of two units.

```json
{"kind":"EXIT_SLICE","algorithm":{"kind":"TWAP","slices":2},
 "start_ns":1000000000,"deadline_ns":5000000000,"interval_ns":1500000000,
 "initial":"2","lot":"1","clip":"1","register":"last"}
```

Use absolute nanoseconds and a dedicated zero-initialized register.
Gate both the action and a SET_STATE assignment with the same positive
quantity predicate and any additional eligibility checks. Assign ECONOMIC
DECISION_TIME_SECONDS to last. The register records a proposal, even when
an order fails later. Its resolution can extend the wait by up to 9 ns.
Use position minus the quantity for a long target or position plus it for
a short. A direct closing order uses the unsigned quantity. The operand
cannot enforce order direction. Retain the existing reduction guards.
Working or unproven exposure and cooldown suppress new clips. Unknown
register state requires recovery. Use a separate schedule per inventory cycle.
No new signal is priced during feed silence. VWAP takes predeclared profile
weights and ICEBERG limits the displayed clip locally.

See scheduled_slice_reduces_with_a_checkpointed_clock in
[strategy_extensions.rs](../native/myrmeon-runtime/tests/strategy_extensions.rs).

Use a shared clock for start_ns, deadline_ns, interval_ns and last_attempt_ns.
Start is inclusive and the deadline is exclusive. The first installment is
eligible at start. For each distinct scoped leg supply a signed starting and
current position in raw 1e-8 units, unreserved absolute quantity, lot step,
maximum clip, unresolved order state and latest attempt time. Use a consistent
snapshot across the group. Require fresh position evidence before calling.

| Algorithm | Cumulative release | Ten units with unit lot |
|---|---|---|
| Twap | Equal time installments, rounded down cumulatively | Three intervals give 3, 3, 4 |
| Vwap | Precommitted volume profile per interval, up to 65,536 weights | Weights 1, 3, 1 give 2, 6, 2 |
| Iceberg | One visible clip at a time, replenished after reconciliation and the minimum delay | Clip 4 gives 4, 4, 2 |

VWAP uses a volume forecast fixed before the run. Future realized volume cannot
supply that forecast. Iceberg is local clip sizing. A venue-native hidden order
would require separate venue support. Unfilled amounts may be included in a
later clip. Once the final installment is due the same limits apply to residual
attempts until the deadline.

## Coordinated exits

For 1 to 256 legs call `ExitSchedule::decide(now_ns, &legs)`. For a group,
max_lead bounds each proposed cumulative completion fraction relative to the
slowest confirmed leg in basis points. The cap applies even when only one
proposed child fills. Progress uses absolute closed units divided by starting
units for that leg. This controls relative progress, with no guarantee on cash
exposure, delta or atomic execution. Choose clip sizes and a lead allowance
compatible with every lot step. No additional hedge is opened.

A working or unknown order on any leg returns Reconcile. Resolve outstanding
orders even after expiry. Done requires every requested reduction to be
complete with no unresolved orders. Nonzero targets retain inventory.
Wait covers future installments and cooldown. Residual can indicate trapped
dust, reserved quantity or a lead allowance too small for a lot. Expired retains
the outstanding positions. Duplicate keys, reversal, position growth and
unusable schedules are rejected.

Reduce returns proposals with leg key, side, quantity and slot. The caller
must apply the original approved limit, scope, fees and risk controls, verify
reduce-only eligibility, reserve each order and record the attempt durably
before sending. Serialize proposals for a single schedule. Persist the original
positions and schedule with the normal order journal. Reuse the last committed
attempt on recovery and reconcile all unknowns before asking for new proposals.
Only confirmed fills update position facts.

## Evaluate a snapshot

Use the [synthetic request](../examples/exit-schedule.synthetic.json) with
the candidate Replay executable. The research command accepts stdin and
returns sizing proposals. It cannot send orders or read an account.

```powershell
Get-Content -Raw examples/exit-schedule.synthetic.json | myrmeon-replay --research
```

The JSON adapter takes decimal strings in whole asset units. Enter signed
initial, current and target positions, positive lot and clip, absolute
nonnegative free quantity and CLEAR, WORKING or UNKNOWN orders per leg.
Supply last_attempt_ns once an attempt has been committed. A target of
zero means full retirement. A nonzero target must retain the original
direction and reduce its magnitude. The caller maintains the same initial
and target across snapshots. The schedule uses only the amount being closed
to compute progress. DONE here means the requested targets have been reached.

The sample plans a sell of two and a buy of three in the first slot.
Replace algorithm with `{"kind":"ICEBERG"}` or
`{"kind":"VWAP","profile":[1,3,2,2]}` for other release policies.
Review status, reason and proposals. A proposal supplies side, quantity,
slot, scope key and reduce_only. Bind it to a separately approved execution
policy with a price constraint before simulation. Do not feed a proposal
back as a confirmed fill.

## Offline multi-frame matching

Replace now_ns in the [sample](../examples/exit-schedule.synthetic.json)
with a simulation object to drive every slice through SimulatedBook. Each
frame supplies the same decision and arrival time with full absolute depth
per market. The following PowerShell example runs four intervals.

```powershell
$plan = Get-Content -Raw examples/exit-schedule.synthetic.json | ConvertFrom-Json -AsHashtable
$null = $plan.Remove("now_ns")
$plan.simulation = @{
  quote = "USD"
  markets = @{
    "demo-a/spot" = @{market_id="a"; product="SPOT"; order_type="LIMIT_IOC"; limit="99"; taker_bps=10}
    "demo-b/perp" = @{market_id="b"; product="LINEAR_PERP"; order_type="LIMIT_IOC"; limit="101"; taker_bps=10}
  }
  frames = @(foreach ($i in 1..4) {
    @{now_ns=1000000000L*$i; books=@{
      a=@{bids=@(@{price="100";qty="8"}); asks=@()}
      b=@{bids=@(); asks=@(@{price="101";qty="12"})}
    }}
  })
}
$plan | ConvertTo-Json -Depth 15 -Compress | myrmeon-replay --research
```

The expected final positions are 2 and -2. Signed changes are -8 and +12.
Total simulated quote fees are 2.012. Each order records fills by price
and IOC remainder. Repeated depth retains prior consumption. Supply complete
strictly ordered frames and distinct market identifiers to avoid double use
of a shared pool. Only long spot and linear perpetual quantities in base
units with common quote currency and explicit taker fees are supported.
Funding, margin, latency, FX, account ledgers and settlement are outside
this simulation. Unresolved prior orders keep the group in RECONCILE.
An incomplete run returns actual residuals without credit for planned orders.

## Persistent isolated Paper accounts

Build with `cargo build -p myrmeon-runtime --bin myrmeon-paper-exit` under native.
Run `myrmeon-paper-exit CONFIG.json DIRECTORY`. Supply one compact JSON
message per input line and read one JSON reply. This process consumes a
continuous stream without loading the full history into memory. A complete
depth frame advances the shared clock and automatically drives all due
reductions. No frame means no new execution. There are no private endpoints,
credentials, trading permissions or existing external account connections.

CONFIG.json has schema `myrmeon-paper-exit/1`, plan and accounts. Use the
simulation request above as plan, omitting both now_ns and simulation.frames.
Give each leg its own simulated account identity and starting balances.
For the sample, the accounts object is

```json
{
  "demo-a/spot":{"account":"sim-a","entry_price":"98","quote_balance":"10"},
  "demo-b/perp":{"account":"sim-b","entry_price":"103","quote_balance":"50"}
}
```

Send `{"sequence":1,"frame":...}` with the original first frame in place
of the ellipsis. Increase sequence by one per accepted frame. Each account
tracks signed position, average entry price, reserved exit units, quote
balance, paid fees and cumulative net realized results for this retirement.
Spot sells add proceeds less fees. Linear perpetual closes book the signed
change from entry less fees. This models fixed starting inventories without
funding, liquidation, margin simulation or opening trades. Negative realized
balances remain visible. Leg snapshots must agree with native fill totals.

For a delayed simulated receipt set defer_confirmation to true on a frame.
An attempted group reserves its requested quantities and the process returns
AWAITING_CONFIRMATION. Send `{"status":true}` to inspect the holds.
Additional frames are blocked until `{"confirm":1}` acknowledges the
pending sequence. Confirmation can only apply the internal matching result.
It cannot set prices or quantities. Resubmit a blocked frame after confirmation.

The process locks its own directory and synchronizes a digest-chained
DurableLog before each economic reply. Restart with the same plan and
directory to replay the journal and verify result digests. Recovery time
and disk use scale with total accepted frames. Identical retries of the
latest frame or confirmation return status without executing again.
Stale or conflicting frame sequences, altered configuration, another writer
or a torn journal stop the process. Preserve all evidence on errors. The
directory defines the simulation identity. A new directory starts a new
independent experiment.

Run `python tools/check_paper_exit.py PATH_TO_BINARY` from the source
root for a working configuration, a 1,001-frame stream and process crash
tests before and after confirmation. The harness uses temporary directories.

## Isolated multi-process Paper group

Use `python tools/research/paper_exit_group.py CONFIG DIRECTORY --bin-dir BIN`
to drive two to sixteen separate myrmeon-paper-exit processes from one
stream of complete frames. Each child owns one isolated ledger, one distinct
market and one simulated account. CONFIG uses schema paper-group/1,
max_lead_bps and services, a map from short lowercase service names to the
single-leg Paper configurations above. The
[process test](../tools/check_paper_exit_group.py) constructs this file.

Write one JSON object per line with sequence, now_ns and books containing
every market. A round prepares each account independently, persists the
group barrier in SQLite and releases the reserved quantities only after
all children acknowledge preparation. Local settlement is sequential.
The group checks the normalized progress spread before the next round.
It cannot guarantee instantaneous synchronization or bound the individual
fills inside a round. An excessive spread blocks later rounds for inspection.

After interruption restart with the same files. Read `{"status":true}`.
For an unfinished phase send `{"resume":true}` to continue with the saved
frame. A missing or inconsistent ledger blocks progress. The coordinator
can replay the last identical frame without executing it twice. A changed
frame cannot replace a pending round. The optional --step flag pauses after
preparation for fault tests. These children support local Paper only.

## Verification

From native run `cargo test -p myrmeon-core --lib exit_schedule::tests`.
Synthetic books exercise the existing IOC matcher with fees, a partial short
cover, an uncertain leg and expiry. These tests exercise the library and
matcher only. The dedicated Paper harness exercises isolated accounts
under one process. The group harness covers separate native Paper processes.
The separate supervised execution test sends all three scheduled reductions
through the native Binance Spot adapter to a synthetic TLS peer. Each schedule
opens two units, then reduces twice by one. The peer accepts the first sale
and returns an ambiguous response. Reconciliation precedes the next clip.
The frame-driven group coordinator is limited to isolated Paper processes.
The [private workbench](wind-down-design.md#check-several-contracts) can
coordinate existing approved exit policies across native services with one
operator confirmation. Each service retains its own limits, receipts and
reconciliation. Independent execution can leave a partly retired group.

## Two native service processes

Use the following from the source root with a Python installation containing
pg8000, a local PostgreSQL binary directory, the native binaries built with
interval and polymarket-native, and the desktop build dependencies.

```powershell
foreach ($case in 'flat','full','partial') {
    python -B tools/check_supervised_retirement.py --bin-dir $bin --pg-bin $pgBin --scenario $case --check-view
    if ($LASTEXITCODE) { throw "Scenario failed: $case" }
}
python -B tools/check_supervised_retirement.py --bin-dir $bin --pg-bin $pgBin --scenario flat --omit-axis --check-view
```

The harness builds new Spot and one-way USD-M accounts and a temporary
database. Each service has its own Supervisor, Journal, Reader, Worker and
local TLS exchange. With `--check-view` the actual TypeScript controller
receives native responses enriched with synthetic desktop labels via a test
pipe. The harness checks both durable restrictions before the first guarded
exit. It does not launch an installed operator session. It replays an acknowledged command ID and
withholds one set of trade reports after the exchange accepts an order and
returns HTTP 503. The operator view must distinguish one verified exit from
two. With a partial sale, only the confirmed remaining quantity may be sold
on the next attempt. Flat accounts must produce no POST or DELETE.
The flat scenario restarts the Journal and trading service using the isolated
database and the observed empty exchange tape. The negative case omits
the USD-M position axis and requires the service to remain unverified.
The optional view check uses the actual service snapshots and synthetic
desktop receipt labels. It does not exercise a Windows operator sign-in.
