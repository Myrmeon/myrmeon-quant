# Manual contract samples

For continuous strategies see [the synthetic rule builder](../custom-strategy/contract.py)
and the [operator contract guide](../../docs/manual-live.md). The account reference
selects an existing account. Never paste credentials into these documents.

polymarket-single.synthetic.json is a synthetic fixture for the candidate
manual-contract/1 interface. It uses fabricated market identifiers, amounts and
an expiry chosen for regression testing. It is not a real trading instruction,
default order size or valid venue market. Do not submit it to a real account.

Paste it to inspect field recognition. The isolated regression substitutes a
synthetic account and uses real native validators. To create an actual contract,
use the user-selected market metadata, account scope, financial limits and
expiry. A continuous contract replaces single_execution with strategy containing
the exact compose_strategy validation request. Keep that request unchanged after
validation. The user's manual confirmation is performed in the private workbench.

The [Spot](binance-spot-exit.synthetic.json) and
[USD-M](binance-perp-exit.synthetic.json) samples are expired by design.
They illustrate wind_down and the native EXIT_REQUESTED predicate. Spot
uses declared inventory. One-way USD-M chooses the reduction side from the
signed position. Both examples only reduce. A fresh flat perpetual account
has nothing to close. A strategy that also opens positions needs its own
reviewed entry rules and a newly composed request.

See the [schema](../../docs/manual-live-contract.schema.json) and
[cancellation and retirement controls](../../docs/wind-down-design.md).
