# Operator actions and controlled retirement

The [personal trading page](manual-live.md) manages its own submitted
Polymarket, Binance Spot and one-way USD-M contracts. The entry supports one strategy on a dedicated static
grant. The operator selects a receipt and refreshes status before changing it.
The bridge checks the recorded files and contract scope. The native service
checks its existing control identity, generation and order ownership.
Agents can write proposed changes. The desktop requests status first, checks the referenced revisions and shows the selected action for personal confirmation. The service rechecks the revision on execution. The user's direct emergency stop remains independent.

| Action | What happens |
|---|---|
| Status | Read sending and recovery state, restrictions, order identities, held and reserved amounts, unknowns and Journal progress. An unavailable service cannot prove a flat account. |
| Stop opening risk | Block new exposure at admission and queued dispatch. Proven reductions remain subject to authority. Existing opening orders can still fill. |
| Cancel one order | Select one identified working GTC or GTD from this contract. The command pins the order revision. Wait for verified persistence before dispatch. A request alone releases no inventory. |
| Close and stop | For a continuous strategy with approved wind_down, enter DRAINING and run approved reductions within the configured limits. Stop sending only when economic and order responsibilities are clear and a matching account observation is available. |
| Emergency stop | Close the sending gate, including new protective orders and cancellation requests. Continue to reconcile late reports. Existing venue orders and positions can remain. |

Reduction persists through recovery. None of these actions grants new authority,
automatically cancels every open order or re-enables sending. For outstanding
orders use the scoped action and verify the result. An approved continuous
contract may additionally opt in to cancel_opening during Close and stop.
The status distinguishes STOP persistence from order and economic clearance.
The supervisor and accounting processes may still be active after sending stops.

## Check several contracts

In My contracts select two to sixteen submitted receipts and use
**Check selected exits**. This reads each service through the existing STATUS
operation. Each row has its own observation time. A failed read remains in
the denominator as unknown. Duplicate service bindings cannot count twice.
The selection is local to the panel. Refresh after a change or reconnect.
To wind down several authorized continuous contracts, use **Review group exit
and stop**. Check each account, strategy, product, instrument, outcome, position,
expiry and protection handoff. Review is read-only. A single **Confirm group
exit and stop** applies to this selection once. The preview expires after two
minutes. The panel must stay open during coordination.

1. Recheck every identity, revision, account observation and authorization.
   Unknown orders, incomplete recovery, unsupported exits or missing evidence
   block a new exit. Existing durable managed exits are skipped.
2. Request **Stop opening** where needed. Wait for each Service to confirm its
   restriction in the Journal. A pending leg gets a bounded status poll.
   Previously approved reduction rules remain active. Working orders may fill.
3. Only after all restrictions are confirmed, request **Close and stop** on
   each remaining contract. The native service checks the pinned revision,
   current authority, evidence and durable restriction again at dispatch.
   Handoff can cancel existing protection only under the original contract.
4. Use **Check selected exits** to verify progress. Interrupting the sequence
   only prevents subsequent requests. A failure or lost response ends the
   sequence without retrying a mutation or reversing any restriction. Refresh
   all receipts before a fresh review. A service already draining or verified
   needs no duplicate exit. Stopped contracts without clearance require
   individual investigation.

This coordinates independent services. One service can begin closing while
another subsequently refuses. No cross-service rollback, guaranteed fill,
shared capital transfer or new Agent control is provided. The workbench stores
no reusable group authorization. The existing per-contract command records
and service Journals remain authoritative across restarts.

The service reports `retirement_verified` for a draining contract only when
the sending gates have closed, both the restriction and STOP are durable,
the Journal covers the economic sequence, and current account evidence
matches the restored state. Pending work, unresolved fills, orders, holdings,
reservations or settlement prevent verification. The field is computed on
every read. A standalone emergency stop cannot establish a managed exit.
Older replies without these fields remain unverified. These are separate
observations with no common execution instant or atomic portfolio guarantee.

After restart the service checks the managed STOP record against the replayed
economic STOP sequence, durable Journal prefix, grant generation, command,
scope and reason. A missing or inconsistent record cannot produce verified
status. Recovery still requires complete independent venue and account evidence.
The status check never restores permission to send.

## Declaring an exit

In a continuous manual contract, add a top-level policy such as the following
synthetic test values. They are not platform defaults.

```json
{"wind_down":{"max_attempts":3,"interval_ms":100,"timeout_ms":10000}}
```

Specify all three positive integers. Maximum attempts is bounded at 10,000.
Optional `cancel_opening: true` requests cancellation of eligible single opening
orders under the existing authority, one at a time during the service maintenance
tick. Default false. USD-M requires a matched observation and an unambiguous
non-reducing LIMIT. Linked orders, uncertain cancellations and protective orders
need separate attention under this option. A cancellation is queued only after both durable
acknowledgments. The maintenance tick also checks completion independently
of incoming prices. A fresh strategy event is still required to price an exit.

Optional `handoff_protection: true` applies only to **Close and stop**.
The default keeps resting exits in place. When enabled the operator's
durable decision pins acknowledged or partially filled exit IDs for this
strategy, instrument and generation. Eligible orders include Spot sell
orders and tracked sell OCO parents, prediction sell GTC/GTD and explicit
one-way reduce-only USD-M orders. The service requests cancellation of
those orders one at a time. It never guesses child IDs or transfers
close-position conditionals, mixed entry lists or unidentified exits.
Orders submitted after the decision are outside this set.

Wait for terminal evidence and fresh account reconciliation before a
local rule can act on the remaining inventory. A fill during cancellation
reduces that inventory. An unknown outcome blocks replacement. This is
a sequential handoff. An interruption after cancellation can leave the
position without venue protection. Stop opening risk keeps resting
protection in place. Emergency stop also prevents sending new cancellations.

The interval cannot exceed the timeout and both are bounded at 86,400,000 ms.
Spot and prediction contracts must declare a native SELL. A perpetual
reduction requires reduce_only and sells to close a long or buys to close
a short. Each exit branch needs a positive test of ECONOMIC
EXIT_REQUESTED equal to 1 or greater than 0. AND and OR can combine that
test with additional requirements such as available inventory and spread.
The validator checks the structure. The selected conditions can still prevent
a sale. See the [synthetic rules](../examples/custom-strategy/contract.py).

An operator request makes EXIT_REQUESTED visible after the Journal confirms
the request. The next eligible strategy event can propose one native reduction.
The service waits for reconciliation and outstanding orders. A newly admitted
exit must wait for verified persistence of the attempt and the order.
The existing authorization and the earlier of the trigger and policy deadlines
still apply. A duplicate decision does not consume a fresh attempt. A distinct
attempt may use its budget even if the order is later rejected. Recovery
reconciles durable orders without recreating the pending send queue.

Partial fills change the actual remaining position. Unknown execution, missing
quotes, working orders, expired authority, timeout and exhausted attempts can
leave residual exposure. Check the receipt and account evidence. The policy
never falls back to an unbounded market sale. A silent feed cannot produce a
new event-driven exit. No automatic re-entry, cross-market hedge, redemption
or blanket order replacement is included in this control.

## Building strategy conditions

Use `{"kind":"EXIT_ESTIMATE","field":"COST","fee_bps":10}` as a numeric
operand. It sweeps visible execution depth for the entire signed position.
FEES applies the supplied quote-fee assumption per level or the prediction
taker curve. IMPACT measures adverse cost from the best quote. COST adds both.
NET_QUOTE is signed proceeds or cover expenditure, excluding cost basis,
margin release and funding. Missing depth, wrong scope or no holding returns
unknown. This projection neither reserves inventory nor guarantees a fill.
For order relationships see [local order groups](local-order-groups.md).
For portfolio sizing see [exit schedules](exit-schedule.md).

Use [declarative rules or registered code](custom-strategies.md) and the
existing graph. POSITION and BASE_FREE distinguish holdings from tradable
inventory. ECONOMIC exposes cost basis, average entry, realized and marked
unrealized P&L, reserved cash, pending and projected quantity, gross open
quantity and execution-scope equity. QUOTE_FEES_PAID is cumulative posted
quote fees for the strategy. SETTLED_FUNDING is signed booked perpetual
funding and is unavailable when attribution is ambiguous or inapplicable.
Neither is an estimate of future exit costs. Avoid double-counting amounts
already included in realized P&L, inventory cost or cash. Execution-scope
equity only values the quoted scope.

The optional ECONOMIC position window starts at the first observed nonzero
position on a decision event. POSITION_INITIAL_QUANTITY is signed.
POSITION_HELD_SECONDS measures observed duration. POSITION_HIGH and POSITION_LOW
track the exit side of the book (long bid or short ask). MAX_UNREALIZED_PNL
and MIN_UNREALIZED_PNL track observed floating results. Resizing on the same
side preserves the window across checkpoints. Observed flat resets it.
Missing observations can invalidate the window. A close and reopening between
observations may be invisible. These fields cannot infer exact fill times.

Use DECISION_TIME_SECONDS, STATE, SET_STATE, MIN, MAX, comparisons and SELECT
to manage activation and stage changes. Reset
position-specific state on observed position transitions. Use confirmed
remaining quantity after a partial sale. Model exit and expiry conditions
can consume the same named inputs as entry. Holding to settlement requires
outcome and payout evidence. A signal, an order submission and an actual
position close represent separate facts.
