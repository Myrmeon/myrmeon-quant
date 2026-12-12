# Myrmeon 2.1.0 S1 for Windows x64

**[Download Myrmeon 2.1.0 S1 for Windows x64 (ZIP)](https://github.com/Myrmeon/myrmeon-quant/releases/download/v2.1.0-s1/Myrmeon-2.1.0-s1-windows-x86_64.zip)** · [SHA-256](https://github.com/Myrmeon/myrmeon-quant/releases/download/v2.1.0-s1/Myrmeon-2.1.0-s1-windows-x86_64.zip.sha256) · [Installation guide](https://github.com/Myrmeon/myrmeon-quant/blob/v2.1.0-s1/INSTALL.md)

### What’s new since r6

- Start your AI research session with less upfront loading. Explore datasets and past studies on demand.
- Review entries, skipped opportunities and fees alongside the market observations available at each step.
- Align events across a study to compare timing, outcomes and sample coverage. Historical estimates remain distinct from native Replay fills.
- Map CSV, JSON and JSONL columns for custom research. Unsupported chart fields stay in the original evidence.

### Install or upgrade

Use the Windows ZIP above and verify its SHA-256. GitHub’s source archives are for developers. For an existing 2.1.0 installation, keep your workspace and install side by side with tag `s1`. Reopen the desktop and reconnect your agent. [Upgrade and rollback](https://github.com/Myrmeon/myrmeon-quant/blob/v2.1.0-s1/docs/MIGRATION.md)

Validation covered local research, historical Replay and Windows package checks. No real-money trading was tested.

## Platform overview

For installation and operating procedures, use [Start here](START-HERE.md), [Install](INSTALL.md), [upgrade and rollback](docs/MIGRATION.md), and [native order parameters](docs/runtime-options.md#lane-preparation-and-exchange-pacing). The package ships an Agent-managed research workspace and native strategy execution. The native single-execution operation uses an exact reviewed contract and durable Journal handoff. It gives at-most-one submission per prepared lane identity. Candidate verification uses loopback, local Paper and isolated controls. Real-venue qualification remains separate. Strategy Operations is bundled and discoverable through MCP. A reviewed exact Live strategy can carry an optional sending expiry. Shared-host access remains local operator trust.

Binance Spot and USD-M account reads preserve venue decimal strings. Incomplete balance and position lists report field-level diagnostics alongside valid rows.

## Scoped Live capital management

- The operator provisions an exact account, credential revision, instrument scope, asset amount and expiry with `capital grant`. `capital delegate` issues a private native capability for a stable task, optional allocation IDs, and independent management and contract-use permissions. `capital revoke` closes authority under the grant. Native recovery continues to reconcile existing orders and responsibility.
- The Service journals principal allocations, splits, permitted top-ups, profit policy and settlement, and exact contract installation. Agent-facing CLI and MCP use the scoped capability and the current native grant. Operator credentials and the general control file stay in the local operator environment. The Strategy Operations skill documents the scoped workflow.
- Controlled local verification covers Binance Spot, outcome-bound Polymarket, and a dedicated Binance USD-M Futures Wallet. The USD-M operator explicitly accepts whole-wallet margin, fees, funding and liquidation exposure. Strategy principal has its own limit, and new placements require the verified wallet and venue settings. The Spot Wallet is outside this authority. [Capital-managed Live procedure](docs/lane-operations.md#set-up-a-capital-managed-live-owner)
- Managed USD-M settles profits with signed funding income posted separately from realized trading results and fees. Before settlement, the Service requires durable funding history through the settlement cut, a flat book, and matching independent wallet and position observations. [USD-M funding and settlement](docs/lane-operations.md#authorize-a-dedicated-binance-usd-m-account)
- Ordered CPU `online.candle` version 2 is available to exact managed continuous contracts. Controlled Binance Spot verification covers adoption evidence, same-Service Worker continuation, and independently scoped version replacement. The historical model fence stays closed across Service recovery when the independent continuation proof is incomplete. [Managed Candle deployment](docs/lane-operations.md#set-up-a-capital-managed-live-owner)
- After a normal managed restart, the Service can derive strategy-scoped sending authority from the original unexpired grant using a complete independent account and execution witness, matching durable Journal and Writer evidence, and a ready Worker and Reader. Missing evidence, expiry and applicable STOP gates block new sending. [Capital-managed recovery](docs/lane-operations.md#use-an-existing-capital-grant)

`RELEASE-MANIFEST.json` (with the compatibility `PACKAGE-MANIFEST.json`) records the package identity: source-tree digests, build identity and the hashes of the eight native executables. The distribution is built from the public source release with locked Rust dependencies, Windows x64 MSVC, CPU Candle and native Polymarket support. The executables are unsigned.

## Depth and quality recovery fix

- Raw-field freshness reuse no longer survives a source-quality boundary: a blocked/untrusted alias drops its cached facts, generation changes invalidate older facts, Candle pending labels are cleared, and checkpoint restore cannot revive invalidated cache. Unrelated sources keep their own cache.
- Binance public WebSocket initial depth is configurable with documented Spot (5000) and USD-M Perp (1000) REST limits; invalid depths are rejected, and compact publication remains `publish_depth` (default 5, 1–20).
- Real public WebSockets gain non-blocking, low-watermark depth recovery with a single in-flight candidate REST snapshot, documented Spot/USD-M delta bridging, bounded history, cooldown/backoff and 429/418 `Retry-After` handling. Normal WebSocket apply/publish continues during the fetch. A gap, reconnect, timeout, mismatch or overflow discards the candidate; no synthetic delta, gap or duplicate book is published.
- Reader diagnostics separate requested snapshot depth, actual received/internal certified depth, compact publish depth, refresh low watermark and declared required depth. Raw records the real refresh snapshot/takeover including the exact certified ladder, coverage, REST-receipt time and takeover-visible time; Normalized Parquet preserves that maintenance metadata and Replay applies it at the same visible time without emitting a synthetic event, cut or decision. Replay ignores no depth-refresh maintenance record and never treats one as a market event.
- Worker quality recovery uses the strategy's declared binding depth (not the feed adapter's requested capability depth) for snapshot repair, so a sufficient snapshot clears NOT_READY instead of remaining permanently gated; a timestamp-less REST snapshot is ordered after the last visible event instead of at fabricated time zero. Both fixes are conservative: no freshness, continuity, depth or permission requirement is relaxed.

The release includes native market ingestion, strategy workers, Replay, Paper simulation, economic Journaling, supervisory control, a loopback workbench and a scoped stdio MCP server. The first start is empty. User configuration, credentials, database and research data have their own external locations. [Start here](START-HERE.md) · [Requirements](REQUIREMENTS.md) · [Capabilities](CAPABILITIES.md)

## Polymarket accounts since b38bac5

- The native order registry includes the verified Binance Spot, Binance USD-M and Polymarket combinations. USD-M supports explicitly authorized market and `priceMatch` exposure estimates and native whole-side closure. [Order capabilities](docs/capabilities/Strategy-and-learning.md#venue-native-orders)
- Polymarket provides finalized payout and redemption receipt inspection for CTF and PositionManager, plus native Service reconciliation with attributed burns, collateral and fees. The automatic sender is qualified for synthetic EOA PositionManager redemption in a controlled lane. Production broadcasting and smart-wallet transaction signing remain outside that path. [Redemption guide](mcp/POLYMARKET.md#market-resolution-and-collateral-operations)
- Worker rolling statistics, authoritative book fields and official Binance trade archives are available for Replay, strategy decisions and Candle feature inputs. [Rolling research guide](docs/research-rolling.md)
- Binance public WebSockets report the connected route. Account verification can reuse the matching Live Service timing. Testnet credential registration is explicitly unavailable. [Local operator credentials](docs/credentials.md)

- Local credentials setup identifies EOA, official legacy Proxy, official single-owner Safe, and owner-signed UUPS and Beacon Deposit wallets. It separates signer, funding wallet and signature type through setup, verification, reuse and rotation.
- Named account reads report CLOB collateral, Polygon pUSD and public Data API v2 open positions independently. The Gateway signs the selected market route under the existing sending approval and writes through its existing fence.
- The Windows evidence uses local CLOB and Polygon peers and compares wallet derivation, signatures and order payloads with pinned Polymarket SDKs. No actual venue account or on-chain transaction was used.

## Operator workflow changes since 3697239

- `read_recent_market` reads indexed Raw frames from running Readers without asking a Reader or strategy for data. It describes the observed window, freshness, gaps and partial reads. The finalized archive keeps its existing full readback verification.
- A prepared single-execution contract uses its exact lane and artifact identities. A capital-managed single execution uses the exact preflighted contract and the existing task allocation. The native Gateway receives the placement after its Journal prefix is confirmed.
- A delegated first Paper installation completes in one MCP submission. The local replacement review resolves the previous version and latest scoped STOP from trusted Service state.
- An authorized submission starts the Backtest Supervisor on demand. Registered sources are resolved by exact bindings and checksum-pinned archives are materialized automatically when selected.
- STOP assigns a durable command ID. Economic recovery uses the uniquely eligible configured approval and retains the sending gates.
- Live preparation resolves the configured account revision and Worker identity. A saved review binds separate sending authorization to the exact configuration. The optional strategy expiry accepts explicit timezone offsets or `EST` / `EDT` at the CLI.
- Windows updates install a newer package into a new versioned directory with `scripts/install_release.ps1`; the helper verifies hashes against `SHA256SUMS`, preserves versions and supports rollback. Apply updates during an authorized stop/reconcile window.

## Existing release capabilities

- `scripts/Myrmeon.py` prepares a local example without populating the default blank catalog, prepares an isolated native lane, and provides operator commands for supervised startup, status, STOP, shutdown and exact Live authorization inspection.
- An independent Backtest Supervisor accepts durable submissions. MCP clients can disconnect or be terminated after acceptance and reconnect to the same task. Use `get_task` for the actual final outcome and `cancel_backtest` to request cancellation under the owning principal.
- `scripts/Verify-Myrmeon.py` in the source tree exercises the public entry points against an extracted user package. The release ZIP ships the clean-environment check `scripts/smoke.ps1`, which verifies package integrity and reproduces the deterministic backtest sample.
- Sparse Binance depth updates now produce event-specific authoritative book values. Both Replay paths honor virtual arrival and delayed report visibility.
- Spot asset identity is checked before initializing accounts. The common P&L projection reports matched quantity, attributed fees, booked funding, and incomplete remaining values.
- Replay distinguishes requested, observed, warmup and execution windows and hashes the bytes consumed. B13 checks recorded instrument identity and authoritative price/quantity filters.
- Paper maintenance margin persists across recovery. A confirmed breach stops new execution while existing venue responsibilities continue to settle.
- Candle preserves the first invalid numeric outcome, distinguishes transient depth shortfall from incomplete warmup, applies configured resource budgets and uses the declared label's units.

## Qualification and known limits

The package is accepted only after the clean-environment smoke test (`scripts/smoke.ps1`) passes on a fresh extraction: file hashes, the eight native executables and a deterministic sample backtest. That check does not exercise venue connectivity, real orders, the Paper lifecycle or the desktop workbench.

Backtest and Paper execution, including Paper historical reads, have been exercised in controlled environments (see [previous subsystem qualification](docs/capabilities/Baseline-evidence.md)). Real-order qualification and positive Live history verification remain outside the available release evidence. A fresh Windows VM, native Windows PostgreSQL MSI installation, private venue accounts, real funds/orders, CUDA and a new Linux/macOS qualification are also outside it. Public venue access depends on the operator's local network and venue.

Replay and Paper model visible liquidity and IOC/FAK. Venue-specific passive queues, liquidation, automatic historical funding settlement and general prediction-market payout simulation are outside the qualified simulation. [Execution modes](docs/capabilities/Modes-and-operations.md)

This edition uses Myrmeon format names for Journal, strategy and MCP records. Install it alongside earlier deployments with a fresh ConfigRoot and a dedicated empty database for connected lanes. You can keep the selected DataRoot, custom Skills, reports, research memory and raw files in place. [Installing alongside an earlier edition](docs/MIGRATION.md)

## r6 research update

Freeze Polymarket cohorts, audit sampling and compare delay, fee and price scenarios from Backtests and experiments or MCP. Inspect per-signal exclusions, free cash, retained profits and total drawdown. Studies export linked Markdown and JSON evidence. Estimates remain separate from native Replay. Existing research records are preserved.

## r7 · Lightweight Agent startup

Say **Myrmeon** for a short interactive readiness check. The Agent loads core rules and the adopted Parent, checks current work and authorized alerts, and waits. Ask to explore a market, inspect a dataset, resume a study or open the desktop when needed. Existing research and trading permissions stay in place. [Upgrading the host entry](docs/MIGRATION.md#agent-entry-upgrade)

## Local preview · Entry review

See what preceded a simulated purchase, why an estimate was skipped and what happened after the signal in [Backtests and experiments](docs/research-workflow.md#reviewing-an-entry). Review verified historical ledger groups separately from native Replay orders and fills. A bare Agent start now offers to open the workbench in the conversation language and waits for an explicit answer.
