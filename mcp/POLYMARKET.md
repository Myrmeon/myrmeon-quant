# Polymarket outcome markets

The public series runner discovers current and upcoming outcome bindings. Only a separately approved scope can authorize trading. See [interval series](../docs/interval-series.md).

For read-only fixed-time research and isolated arrival-book comparisons see [interval plans](../docs/interval.md). A fixed-share research fill cannot be substituted for a funded market BUY. The Reader tracks NEX market changes per selected outcome, independently of its local publication sequence. Missing sequences or publisher changes require a fresh snapshot. See [fixture coverage](../docs/interval-validation.md).

Use the `data` grant with `discover_polymarket_markets {"limit":20,"closed":false}`, follow the cursor and retain the exact outcome and source. `read_polymarket_book` takes market ID and outcome. `read_polymarket_trades` takes condition ID with optional cursor and limit. Native decimal asset IDs, instrument IDs, venue occurrence time and page acquisition time remain distinct.

For a market or event name, call `discover_polymarket_markets {"query":"Fed Decision in January","closed":false}`. Results are market candidates from Gamma event search. Verify the exact question, market date and outcome before choosing a market ID. To continue, repeat the same query, closed filter and limit with the returned `next_cursor` as `cursor`. A filtered page can be empty while more results remain. [Gamma search API](https://docs.polymarket.com/api-reference/search/search-markets-events-and-profiles)

| Version | Asset resolution and signing |
| --- | --- |
| Gamma V1 ordinary CTF | Decode the JSON string `clobTokenIds`. Ledger is Conditional Tokens. Order domain CTFExchangeV2 version 2. |
| Gamma V1 negative risk | Same outcome tokens with the negative-risk contract path and NegRisk CTFExchangeV2 domain version 2. |
| Gamma V2 | Use decimal string array `positionIds`. PositionManager ledger, ExchangeV3 domain version 3. |

The declared version governs which field is used. Unknown version, invalid field, duplicate ID or outcome mismatch returns `UNAVAILABLE` with a reason. Missing V1 `negRisk` may allow confirmed data research while disabling signing route. Retain the source outcome and conditional-market identity. [Official Polymarket migration](https://docs.polymarket.com/migrate/polymarket-v2/api-integrations.md) · [Official contracts](https://docs.polymarket.com/resources/contracts.md)

Set Reader `wire_protocol=polymarket`, `polymarket_market` to the discovered market object, exact outcome instrument and `wire_public_ws=OFFICIAL` for its public channel. Mixed wire messages route by asset identity. Preserve recorded sequence, unsupported/uncertain trade identity and Raw availability rather than inventing trades. [Market capabilities](../docs/capabilities/Market-data.md)

## Budgets, settlement and native boundaries

Prediction claim FAK buy uses pUSD exposure including fees. For example use this action in a validated `PREDICTION_CLAIM` strategy.

```json
{"kind":"BUY_FAK_BUDGET","total_pusd":{"kind":"CONST","value":"5"},"price_offset_bps":0}
```

This caps spend at 5 pUSD including fees. For a five-share cap from a flat position, use `TARGET_POSITION_IOC` with a constant target of 5. For 5% of the strategy's free quote balance at each decision, use this Replay action.

```json
{"kind":"BUY_FAK_BUDGET","price_offset_bps":0,"total_pusd":{"kind":"CALC","op":"MUL","left":{"kind":"CASH_FREE"},"right":{"kind":"CONST","value":"0.05"}}}
```

With 100 pUSD allocated, the first cap is 5. A visible fill of 5 shares at 0.70 and a fee of 0.0105 leaves 96.4895 after cancellation. The next cap is 4.824475. Pending reservations and unallocated balances are excluded. To keep a separate cash buffer, leave it outside the strategy allocation. Replay rounds the cap down to whole micro-pUSD.

Replay checks the limit against the fresh book at arrival. It consumes remaining asks once, rounds each prediction fee to five decimals and cancels the unfilled remainder. The principal and shares use six decimal places. The default Replay risk minimum is 1 pUSD of principal. Venue assumptions apply separately. Declare `min_notional` for minimum funded principal or `min_qty` for minimum shares at the limit. Neither guarantees a minimum partial fill. Replay rejects `qty_step` or `max_qty` combined with budget buys. To reuse prediction `PLACE_NATIVE` FAK/FOK rules in a simulation, register a `price_tick` and compose a [Backtest-only immediate projection](../docs/interval.md#prediction-immediate-replay) with `prediction_immediate_replay: true` and an explicit `order_deadline_ns`. Each order retains its own TIF. GTC/GTD queue simulation is unavailable. A venue-authorized manifest cannot substitute for this research manifest. The native signing rules below apply separately.

The Core reserves total pUSD, uses the trusted fee upper bound to cap principal and releases the unused remainder on terminal settlement. Improved prices may buy more shares. Sell limits are shares. `buy_budget.total_pusd`, `buy_budget.max_principal_pusd`, `spent_principal`, `filled_qty`, `fees` and fill `gross_quote` show actual quantities, spend and charges. A budget order with `qty=0` represents a pUSD-based cap. Existing share strategies retain their instrument units. Current limits still apply.

The Windows build includes `polymarket-native`. A controlled configuration uses `POLYMARKET_NATIVE_LOOPBACK`, numeric local `addr`, approved `ca_der`, read-only loopback `polygon_rpc_addr` and `claims`. Each claim binds a Gamma object, `asset_id`, `tick_size` and trusted `fee_upper_bps`. The native order signer supports direct EOA, legacy Polymarket Proxy, an official single-owner Safe, and owner-signed UUPS and Beacon Deposit wallets on Polygon 137. Proxy and Safe orders have distinct maker and signer addresses. Deposit orders use the funding wallet as the wire maker and signer and wrap the owner's signature for ERC-1271. CLOB authentication still uses the signer address. Real venue paths require separately verified account, credential revision, sending approval and strategy authorization. Controlled evidence covers ABI encoding for split, merge and redeem. It does not authorize or automatically broadcast those transactions.

`myrmeon-reader --polymarket-claims` reads its supported market request from stdin for native claim operations. `--polymarket-receipt` verifies a supplied witness offline, including Gamma market, asset/order/maker and transaction IDs, receipt, canonical and finalized block headers. It reports matched order shares, pUSD consideration/fees and ERC-20/ERC-1155 flows in millionth units as applicable. Use trusted RPC data. Revert, reorg, unfinalized and unmatched evidence are distinguishable. One wallet transfer may span multiple orders. A local decoded receipt isn't authorization or by itself a booked cash flow. [Native command reference](../docs/command-reference.md) · [Polymarket positions](https://docs.polymarket.com/trading/positions/manage.md)


## Native price protection and spendable inventory

For a native FAK or FOK buy, use a `PLACE_NATIVE` action with `total_pusd` for the fee-inclusive budget and a `price` operand for the maximum per-share price. For an immediate sell, use `quantity` in shares and `price` for the minimum per-share price. The signer enforces the price through the ratio of the signed amounts. Venue precision can leave some budget unused. With a 100 pUSD budget, zero fees and a 0.50 maximum, a full execution at 0.40 yields 250 shares. Use the settled share quantity for inventory.

A CLOB match can precede Polygon finality. The native adapter publishes an economic fill after matching finalized chain evidence to the order. A strategy can sell the new shares once the Core books them as available inventory, subject to existing reservations. A match acknowledgement alone adds no sellable shares.

## Market resolution and collateral operations

The Reader recognizes a matching `market_resolved` event and records `MARKET_RESOLVED_VERIFY_PAYOUT`. This signals that the payout needs verification. Keep trading closure, final payout determination and collateral receipt separate when reporting strategy results.

With the native feature enabled, pass a JSON object containing the Gamma `market` object and the public funding `wallet` to `myrmeon-reader --polymarket-resolution` on stdin. The command reads the wallet balances and payout weights for both outcomes from one finalized Polygon block through the configured read RPC. Use the reported block hash and version to identify the observation. `PAYOUT_DETERMINED` describes the contract result. Any proceeds still depend on redemption and actual receipt.

The configured CTF collateral adapter redeems the wallet's entire condition, including both outcome balances. The PositionManager router takes one outcome and an exact amount. Use `myrmeon-reader --polymarket-redemption-receipt` with the same `market` and `wallet` plus `asset_id` and `tx` to verify the outcome burns, credited collateral and network fee. The command queries Polygon and returns authoritative movement data once the receipt is canonical and finalized. Direct CTF receipts can credit USDC.e. A routed receipt can credit pUSD. [CTF adapter source](https://github.com/Polymarket/ctf-exchange-v2/blob/main/src/adapters/CtfCollateralAdapter.sol) · [PositionManager router](https://github.com/Polymarket/polymarket-v2-external/blob/main/docs/router.md)

A trusted native lane can reconcile a known external transaction with its exact ownership plan in `venue.redemption_reconcile`. Supply `tx`, the full Gamma `market`, a bound `instrument`, and `owners` with `strategy` and decimal `shares`. For multiple outcomes, supply `legs` with the instrument and owner list for every burned outcome. The plan must agree with the finalized receipt and each strategy's free inventory. The Core books per-strategy cost basis and actual collateral once. It leaves PnL unvalued when proceeds require a currency conversion. Network fee evidence retains the payer and exact wei. Receipts with wallet-paid fees finer than the ledger's eight decimal places require reconciliation before automatic posting.

Automatic submission is available in `LIVE_CONTROLLED` for one exact PositionManager outcome with a synthetic EOA and a pinned loopback Polygon peer. The operator's `venue.controlled_redemption` configuration specifies the market, outcome, owner shares, pinned TLS endpoint, wallet identity directory and gas caps. Inventory holds reach the Journal before the Gateway can send. Keep the wallet identity directory with the lane. The reader can inspect CTF, Safe, Proxy and Deposit wallet receipts. Production broadcasting, smart-wallet signing and automatic CTF submission require separate implementation and validation.

## Connect or reuse a funded account


Run `myrmeon-control.exe credentials setup` locally and select Polymarket. Enter existing signer and CLOB key material in the hidden prompts. Provide the site's public funding-wallet address when the window requests it. The product classifies the official wallet from the signer and verified Polygon relationship, then shows both addresses for local confirmation. Choose the existing account action to reuse its bound wallet or rotate credentials without changing identity. [Credentials](../docs/credentials.md)

`credentials read ACCOUNT` uses the typed CLOB signature route for collateral and queries Data API v2 open positions for the funding wallet. Polygon pUSD is read independently by funding address. Look at each result's availability and coverage before drawing a financial conclusion. [Official wallets and authentication](https://docs.polymarket.com/trading/wallets-auth) · [Official Data API v2 migration](https://docs.polymarket.com/migrate/data-api-v1-to-v2)

Gamma market V1 uses the CTF/negative-risk signing domain version 2. Gamma market V2 uses the PositionManager and Exchange signing domain version 3. Both domains use the current CLOB `Order` payload. Legacy CLOB V1 order messages, session-key signing, and arbitrary or multi-owner wallet arrangements are outside the native routes. The Live opening and Gateway checks use the funded account's holdings and existing allowances. [Official CLOB SDK order builder](https://github.com/Polymarket/py-clob-client-v2/blob/9c7c9e89cbbc11528daae90dc66ef65c9380cbdf/py_clob_client_v2/order_utils/exchange_order_builder_v2.py)
