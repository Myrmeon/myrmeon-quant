# Local exit groups

The component plan's PROTECT_POSITION_IOC action evaluates dynamic stop and
take thresholds with the shared bracket selector. It reads the exit quote
for the signed position, holds back entries during a pending exit and latches
a stop across partial fills. The Worker checkpoint carries the stop side.
The existing program format is unchanged.

For native Rust callers, `strategy::exit_orders::Group` evaluates virtual
orders for one owner, instrument and position cycle. Configure close_side
and cap. Supply a reconciled snapshot of the parent fills, the two child
fill totals, signed position, available quantity and clearance for a new order.
Use deduplicated Journal facts and the original group identity on recovery.
Mark clear false while reconciliation is incomplete or an order can still fill.

| Link | Local behavior |
|---|---|
| Oto(leg) | Activate one child up to confirmed parent fills. |
| Oco | The first child fill retires the virtual sibling. A partial fill can leave residual inventory without the sibling's protection. |
| Ouo | Subtract both children's cumulative fills from the shared allocation. Either child can protect the residual. |

Call bracket with fresh executable quote, current stop and take thresholds
and the approved limit. Alternatively call evaluate with two three-valued
signals and the approved limit. The stop wins simultaneous triggers. An
unknown stop blocks a competing take. The group emits at most one IOC
proposal per evaluation. Exhausted only describes the allocation.

## Service integration

On a private manual wind-down, the Service admits an authorized native
reduction against the actual holding, binds the order to the operator exit
group as an OTO child and records the group snapshot via the economic Journal.
The group tracks cumulative confirmed quantity across attempts. The original
price, order type, risk checks, time limits and authorization remain in force.

For ordinary fixed-instrument PROTECT_POSITION_IOC decisions, the Worker
labels the selected STOP or TAKE leg. The Service checks the full reduction
against the position guard and the admitted order. In the service configuration,
`execution_risk.protection_link` defaults to OUO. Explicit OCO retires the
opposite virtual leg after a confirmed partial fill. With OCO, a partially
filled take-profit can leave the residual without stop protection. A retired
sibling is sealed before handoff. The active group retains its recorded
policy through recovery. If quantity or direction changes beyond the recorded
residual, the next eligible order begins a new group. Equal-sized unseen
round trips cannot be inferred from a position snapshot.

Both paths wait for the verified Journal prefix before release. The Service
reads cumulative, deduplicated fills from the OMS. Unknown or incomplete
terminal evidence keeps the attempt pending. On restart the Service rechecks
the pending order against restored OMS facts and never rebuilds the transient
send queue. A missing projection tail can be recovered from a durable fill.
These local groups require the updated Worker and Service. Legacy Workers
without a leg marker retain their own dispatch protocol. Continuous Capital
contracts keep the original Worker session and placement lease through the
Journal wait. Release checks both again and passes the same lease to the
Gateway for the first-write fence. A replaced or revoked lease seals the
queued order as unsent. Recovery never reissues it with a new lease.

Single contracts including Capital Single bind one fixed action and reject
these marker-bearing proposals with PROTECTION_REQUIRES_CONTINUOUS_CONTRACT.
The buy-only interval route returns PROTECTION_INTERVAL_BUY_ONLY. Neither
route consumes an attempt for the invalid proposal. Invalid markers and
nonmatching IOC reductions return PROTECTION_GUARD_MISMATCH. An exit marker
does not authorize a second action or a new side. The service policy does not
change the historical Replay configuration. Use exit_group below for explicit
link comparisons. These mechanisms do not emulate a venue-native bracket
that continues to execute when this computer is offline.

For callers using the standalone Rust API, bind identity, reserve atomically,
enforce reduce-only in the execution path and prevent repeated dispatch
before reconciliation. No additional venue orders are submitted by the
module. It does not cancel or amend exchange-hosted siblings. The generic
link options do not add a new manifest action or automatic event subscription.
Venue-native order lists still require adapter-specific validation.

## Replaying a group

`GroupReplay::new` takes a distinct identity digest for each owner, strategy
revision, group and inventory cycle, the execution scope and the group policy.
Feed `apply(identity, sequence, event)` a committed per-group stream numbered
from one. Preserve the mapping from the source Journal to this sequence.
Gaps fail without advancing. Previously committed sequence numbers are inert.

1. Parent records cumulative confirmed entry quantity.
2. Decision supplies current settled quantity, free inventory, evidence
   clearance, stop and take truth values, and the approved limit. A reduction
   creates a pending attempt keyed by the group identity and decision sequence.
3. Report carries that attempt number and its cumulative confirmed fills.
   Only mark terminal when all fills are accounted for and no further liability
   remains on that attempt. Partial and unknown outcomes keep the gate closed.

Persist `snapshot().canonical_bytes()` and its trusted Journal digest before
dispatch. Parse using Json::parse and call GroupReplay::restore with the
expected identity, scope, policy and committed digest. Never trust a digest
read from the same unverified snapshot. Catch up using apply while discarding
historical proposals. A recovered pending attempt requires reconciliation,
even if dispatch may never have started. This API leaves durable storage and
transport to the caller. The tests replay a prefix across repeated restarts.

## Native research command

From the distribution root, run the [synthetic group](../examples/exit-group.synthetic.json)
with the following PowerShell command.

```powershell
Get-Content -Raw examples/exit-group.synthetic.json | ./bin/myrmeon-replay.exe --research
```

Use action exit_group and a unique group_id for each inventory cycle. Select
OTO_STOP, OTO_TAKE, OCO or OUO. The events array accepts up to 4,096 rows
per batch in increasing sequence order within the research request byte limit.
Use decimal strings for quantities and prices. Signed position is in units.
The stop and take fields accept true, false or null for unknown. The parent
and report quantities are cumulative. Reference an attempt by decision seq.

The sample proposes ten units, observes a partial fill of four, blocks a new
proposal while the order remains unresolved, then proposes the remaining six
and reaches EXHAUSTED on the supplied terminal evidence. Decisions only
describe proposals. Fills are input facts for this replay. No simulated
matching or venue dispatch occurs in this command.

For recovery copy snapshot and snapshot_sha256 into a request with the same
group and scope. Preserve the original sequence numbers. A committed prefix
is skipped, and the next event must continue the cursor without a gap.
The supplied digest detects accidental corruption. A caller who controls
both fields can replace them, so these files confer no financial authority.

Run from native with `cargo test --offline --locked -p myrmeon-core --lib exit_orders`
and `cargo test --offline --locked -p myrmeon-runtime --lib exit_group`.
