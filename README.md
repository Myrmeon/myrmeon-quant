<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/myrmeon-logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/myrmeon-logo.svg">
    <img src="assets/myrmeon-logo.svg" alt="Myrmeon Quant" width="660">
  </picture>
  <h3>AI-Native Quantitative Research &amp; Trading Platform</h3>
  <p><strong>Research · Learn · Backtest · Trade</strong></p>
  <p>
    <strong><a href="https://github.com/linz1900/myrmeon-quant/releases/latest">Download Windows x64</a></strong> ·
    <a href="RELEASE-NOTES.md">Release notes</a> ·
    <a href="#quick-start">Quick Start</a> ·
    <a href="#autonomous-trading-and-capital-management">Autonomous Trading</a> ·
    <a href="#architecture">Architecture</a> ·
    <a href="#local-execution-benchmarks">Performance</a> ·
    <a href="INSTALL.md">Documentation</a> ·
    <a href="README_CN.md">简体中文</a>
  </p>
  <p><strong>Windows x86-64</strong> · MIT License · Local-first</p>
</div>

**Windows x64** · [Compare declarative, Rust and Python strategies in Replay and Paper](docs/custom-strategies.md). [Estimate exit costs](docs/wind-down-design.md), [track linked exits in the Journal](docs/local-order-groups.md) and [simulate coordinated reductions](docs/exit-schedule.md).

Myrmeon also supports [custom observations](docs/custom-observations.md), a [standalone Rust strategy project](examples/custom-strategy/process/src/main.rs) and [desktop order entry and contract import](docs/manual-live.md). Build the strategy separately and bind its executable by digest. The independent process uses the same native risk checks and ledger.

**2.3.0** combines research, Paper and personal Live in one desktop. After account and PostgreSQL setup, open Live trading to enter an order, import a contract or review an Agent proposal. Trade directly without switching Windows accounts or running an Agent. Agent requests for Live orders and changes are drafts. Once you confirm, the native engine runs independently. [Workflow and limits](docs/manual-live.md)

Activating a new personal account sends no order. Confirm each ticket separately. Withdraw a waiting request or cancel a working order by its original ID. After a disconnect, check that ID before submitting anything else.

One personal service can host reviewed Binance Spot symbols, Polymarket outcomes or fixed one-way USD-M strategy assignments within a product. Strategies share the account ceiling and track allocations separately. Recovery requires independent venue evidence and preserves consumed tickets. [Account reuse and recovery](docs/manual-live.md#reuse-a-personal-account)

**New in 2.2.0** · [Compare public price feeds and execution costs, follow rolling markets in Shadow or Paper](docs/interval-series.md), and [restart selected components after a crash](docs/lane-operations.md#optional-child-process-restart). Automatic restart is optional and grants no trading permissions.

## Why Myrmeon?

> **The goal of this project is to put the research tools of professional quant teams within reach of individual traders.**

Myrmeon Quant is an open-source, local-first platform for quantitative research and algorithmic trading, powered by a **native Rust trading engine**. It brings market data, strategy development, machine learning, backtesting, and live execution together on your own computer.

Work with an AI agent to explore markets, test hypotheses, and develop strategies, or let it pursue a research question independently. When you are ready to trade, you can give it a budget and authorize it to deploy strategies. Your data, accounts, and trading permissions stay under your control.

The aim is simple: **better research, less repetitive engineering.**

Beyond this practical goal, Myrmeon grew out of a broader research question: **How can intelligence find pockets of predictability in financial markets, where uncertainty is the rule rather than the exception?**

Financial markets offer a particularly challenging environment for exploring this question: conditions change, useful signals can disappear, and the outcome of an experiment is often difficult to interpret. One direction worth pursuing is to give AI agents the freedom to explore, learn, and revise their approaches within an environment that provides reliable financial accounting, clear trading permissions, and sufficient execution performance. Instead of prescribing a particular strategy or research method, Myrmeon aims to provide the infrastructure for that exploration.

## What can you do with Myrmeon?

<p align="center">
  <img src="assets/01-research-workflow.svg" alt="Examples of tasks for an AI agent: research BTC order flow, develop an adaptive ETH strategy, backtest and paper trade, manage a 500 USDT trading budget, or research Polymarket for eight hours." width="100%">
</p>

Connect Codex or another compatible local agent through MCP and CLI. Describe your research objective in plain language; the agent can work with the available data and tools within your permissions.

## Quick Start

### Let your AI agent set it up

If you use Codex or another local coding agent, paste in the following prompt:

```text
Install Myrmeon Quant from https://github.com/linz1900/myrmeon-quant.
Read INSTALL.md and AGENTS.md, then install the latest official release.
Set up the desktop app and MCP to use the same local environment,
and run the included example backtest.
Preserve my existing data. Ask me only if you need my permission
or credentials to continue.
Do not enable live trading or use real funds.
```

### Install it yourself

1. Download the Windows x86-64 package from [GitHub Releases](https://github.com/linz1900/myrmeon-quant/releases) and verify its checksum.
2. Follow [INSTALL.md](INSTALL.md) to initialize Myrmeon and launch the desktop app.
3. Connect your agent as described in the installation guide. See [AGENTS.md](AGENTS.md) for how to use the Parent, Context Management, and Strategy Operations Skills.
4. Say **Myrmeon** to enter interactive mode. Ask separately to open the desktop or run the included backtest with synthetic data. You don't need an exchange account or real funds to try it.

You don't need a Rust or frontend development toolchain to use the prebuilt release. Paper and Live trading require a local PostgreSQL Journal. The desktop, MCP server, and CLI share the same installation and user data. See the installation guide for the full requirements.

Use a fresh ConfigRoot for this edition and a fresh dedicated database for connected Paper or Live. You can reuse a compatible Python 3.12 x64 environment and your existing DataRoot, including reports, user-authored Skills, and raw files. [Existing installation guide](docs/MIGRATION.md)

## AI-native research and continuous improvement

**Research should build up knowledge, not just a collection of backtest results.**

<p align="center">
  <img src="assets/02-continuous-improvement.svg" alt="The Parent sets research questions and evaluates findings. After the first round of ongoing research, an independent Meta-Researcher follows the evidence and can flag concerns. Agents reuse shared tools and test changes to their methods." width="100%">
</p>

The **Parent** coordinates research and loads experiment guides and handoff templates on demand. After the first round of ongoing work, hosts that support delegation can launch an independent **Meta-Researcher**. It chooses what to investigate, traces why decisions changed and offers advice without holding up research.

Within a session, the Parent reuses the same Meta-Researcher across tasks when the host and access scope allow. In a new session, an independent agent can follow [local research notes](RSI-WORKSPACE.md#independent-observation-and-reuse) to resume an open question without loading an entire conversation.

Before building a tool, agents check relevant platform capabilities and the shared tool index. Existing workspaces can [compare and adopt the new methods](RSI-WORKSPACE.md#independent-observation-and-reuse) while retaining local revisions.

**Context Management** helps agents resume relevant work. **Strategy Operations** guides deployment and strategy management.

The current RSI framework gives agents a starting point for improving their research methods: they can use experimental feedback to revise their Skills, compare approaches, and retain earlier versions. Supported strategy models can learn incrementally from new market observations while they run.

### Interactive and unattended work

Work interactively with your agent, or give it a goal, scope, and time limit for unattended work. The agent host or scheduler must stay active for ongoing research. Deployed native strategies run independently of the agent, MCP server, and desktop app.

Reports preserve the evidence behind research findings. Your reports, research memory, and custom Skills remain yours and are preserved across supported upgrades. Agents should flag gaps in the evidence, not invent results.

[Agent guide](AGENTS.md) · [RSI charter](RSI-CHARTER.md) · [RSI workspace](RSI-WORKSPACE.md) · [Strategies and learning](docs/capabilities/Strategy-and-learning.md)

## Autonomous trading and capital management

**You set the limits. Your agent decides how to work within them.**

With Capital Pool, you choose the account, markets, capital budget, and expiry date. Give an agent a budget to manage, or earmark funds for individual tasks. Agents can allocate capital and deploy new strategy contracts within your authorization, without asking for approval on every trade.

<p align="center">
  <img src="assets/03-capital-management.svg" alt="Example of a 500 USDT budget: 200 allocated independently, 200 managed jointly, and 100 available for future allocations. A 50 percent reinvestment policy splits 20 USDT of confirmed net profit equally between reinvestment and retained profit." width="100%">
</p>

Agents can place individual trades or run continuous strategies, reinvest all or part of their confirmed net profits, and request additional capital when permitted. Funds can be split among strategies or managed jointly, with parallel execution where the market supports it. The same capital cannot be allocated twice.

Capital Pool is **optional and disabled by default**. If you prefer to approve and deploy each strategy yourself, you do not need a capital pool. See the trading guides below for Live account requirements, permissions, and market-specific rules.

Prepare a managed lane with `Myrmeon.py prepare --capital-management --spec FILE --pg-config PG.json --lane DIR`. The operator issues authority with `Myrmeon.py capital grant --input FILE` and revokes it with `Myrmeon.py capital revoke --input FILE`.

[Capital management and Live setup](docs/lane-operations.md#set-up-a-capital-managed-live-owner) · [Agent permissions](mcp/README.md#connect-an-agent-to-an-operator-issued-capital-grant) · [USD-M wallet requirements](docs/lane-operations.md#authorize-a-dedicated-binance-usd-m-account)

## Supported markets and trading modes

| Market | Market data |
| --- | --- |
| **Binance Spot** | Order book snapshots and updates, quotes, aggregate trades, and individual trades (by subscription) |
| **Binance USD-M perpetuals** | Order books, quotes, aggregate trades, mark and index prices, and funding rates |
| **Polymarket** | Order books, quotes, and trades for individual outcomes, plus public market discovery |

All three markets use the same research and execution infrastructure, with accounting and trading rules appropriate to each market. Data availability and market access depend on the venue and source. See [supported order types](docs/capabilities/Strategy-and-learning.md#venue-native-orders).

| | Backtest | Paper | Live |
| --- | --- | --- | --- |
| **Market data** | Historical | Live or controlled inputs | Live |
| **Execution** | Historical simulation | Simulated exchange | Authorized exchange connections |
| **Capital** | Simulated | Simulated | Real, with explicit authorization |
| **Best for** | Testing an idea | Testing a running strategy without risking money | Trading real funds |

The three modes share core strategy and accounting logic, with different clocks and execution models. View data, strategies, reports, and trading records in the desktop app. Its Live view is read-only. [More about execution modes](docs/capabilities/Modes-and-operations.md)

## Market data and reproducible research

Collect market data without running a strategy. Browse public market snapshots, recent observations, and historical records. Myrmeon supports compressed raw archives, normalized JSONL and Parquet datasets, and imports of existing local datasets or verified remote files.

Experiments retain the information needed to reproduce them: data sources and timing, quality checks, strategy versions, and parameters. Backtests can account for fees, execution delays, bid-ask spreads, visible liquidity, and supported partial fills. Missing data and valuations are flagged rather than silently filled in. Observed funding rates are kept distinct from actual funding payments.

The simulator does not currently model passive order queue priority, market impact caused by your own orders, liquidation, or general historical funding and prediction-market payout settlement. See [market data](docs/capabilities/Market-data.md), [research parameters](docs/research-parameters.md), and [simulation limits](docs/capabilities/Modes-and-operations.md).

### Research before returns

A backtest result is the beginning of an investigation, not the end of one. In one synthetic experiment, a strategy turned 500 USDT into 511 USDT, a return of 2.2%. That entire gain came from a single buy-and-sell round trip under a zero-fee assumption. The result tells us what happened in that experiment, but not whether the signal has predictive value or whether the strategy would be profitable in a real market.

The next questions matter more than the headline return: What drove the profit? Would the result survive realistic transaction costs, different market conditions, and unseen data? How sensitive is it to the choice of parameters and execution assumptions? An agent can investigate these questions through further experiments, compare alternative explanations, and document both positive and negative findings. Even an unsuccessful strategy can contribute useful knowledge to the next research project.

The goal is to build a research process that produces evidence, learns from it, and improves over time — not simply to search for the highest backtest return.

## Architecture

**AI agents do the research and manage strategies. The native engine handles execution.**

<p align="center">
  <img src="assets/04-system-architecture.svg" alt="The research and management layer sits outside the normal native trading path through Reader, Worker, Economic Core, and Gateway. Market archives, Replay, and Journal provide historical data, experiments, and recovery for all three markets." width="100%">
</p>

The Rust engine separates market data collection, strategy computation, order execution, and persistence. Continuous strategies can react to market data without waiting for AI agents or routine management operations. The desktop app uses Tauri and React, and the local MCP integration uses Python.

Financial calculations use fixed-point arithmetic. The included Candle build runs on the CPU. Optional CPU affinity settings and further technical details are documented in [Capabilities](CAPABILITIES.md).

See [runtime options and defaults](docs/runtime-options.md) for optional recovery and runtime features.

## Local execution benchmarks

| Market | Feed interval | Scored orders | p50 | p95 | p99 | Max |
|---|---|---:|---:|---:|---:|---:|
| Binance Spot | 12 ms | 10,032 | 1.445 | 1.645 | 1.971 | 3.832 |
| Binance Spot | 1–5 ms | 23,408 | 1.282 | 1.846 | 2.714 | 6.744 |
| Binance USD-M | 1–5 ms | 10,032 | 1.380 | 1.861 | 2.615 | 10.365 |

Latency in milliseconds, measured on a local 2.1.1 candidate with EMA(3,8), risk controls enabled and warmed TLS connections. Timing starts at market data relay and ends when the simulated venue receives the full order request headers. Feed intervals were fixed at 12 ms or randomized over 1–5 ms. Figures exclude public network latency, exchange acknowledgement and fills.

## Future directions

The current platform lays the groundwork for further research. Three directions stand out:

- **Higher trading performance.** Reduce latency, improve throughput, and make execution more consistent on personal computing hardware.
- **More flexible machine learning components.** Support a wider range of models and learning methods, and make them easier to integrate, combine, and extend within trading strategies.
- **Recursive self-improvement (RSI) in financial markets.** Explore how to structure and evaluate RSI in an exceptionally unstable research environment, where market regimes change and feedback is noisy. Investigate which forms of research, learning, and iteration can produce meaningful improvements that hold up as conditions change.

## Availability

The official prebuilt release targets **Windows x86-64**. You can try building from source on Linux or macOS, but neither platform has been fully validated. There are no official packages or announced release dates for either platform. See [GitHub Releases](https://github.com/linz1900/myrmeon-quant/releases).

Backtesting, paper trading, and selected Live and capital-management workflows have been tested in controlled environments. These tests do not cover real private-account qualification, real-money orders, or successful retrieval of live trading history from real accounts. See [release notes and limitations](RELEASE-NOTES.md).

## Documentation & development

| Topic | Where to start |
| --- | --- |
| Installation and updates | [Start here](START-HERE.md) · [Installation](INSTALL.md) · [Requirements](REQUIREMENTS.md) · [Upgrade and rollback](docs/MIGRATION.md) |
| Agents and research | [Agent guide](AGENTS.md) · [RSI workspace](RSI-WORKSPACE.md) · [MCP](mcp/README.md) · [Research parameters](docs/research-parameters.md) |
| Markets and strategies | [Capabilities](CAPABILITIES.md) · [Market data](docs/capabilities/Market-data.md) · [Strategies and learning](docs/capabilities/Strategy-and-learning.md) |
| Trading operations | [Lane operations](docs/lane-operations.md) · [Credentials](docs/credentials.md) · [Runtime options](docs/runtime-options.md) · [Command reference](docs/command-reference.md) |
| Release and support | [Release notes](RELEASE-NOTES.md) · [Troubleshooting](TROUBLESHOOTING.md) |

Have an idea, found a bug, or want to contribute? Open an issue on GitHub. For bug reports, include the version you're running, the market and mode, and enough sanitized evidence to reproduce the problem. Never share API keys, private keys, account credentials, or personal trading records.

## Risk and licensing

Myrmeon is research and trading software, not investment advice or a promise of returns. Trading involves risk. You are responsible for your strategies, account permissions, and the capital you put at risk.

Myrmeon is released under the [MIT License](LICENSE). Third-party components are distributed under their respective licenses.

## Support the project

If you find Myrmeon useful, give the repository a star. Feedback, research ideas, and contributions are welcome.

To follow new releases, select **Watch → Custom → Releases** on the [GitHub repository](https://github.com/linz1900/myrmeon-quant).

[⭐ Star on GitHub](https://github.com/linz1900/myrmeon-quant) · [View Releases](https://github.com/linz1900/myrmeon-quant/releases) · [Report an issue](https://github.com/linz1900/myrmeon-quant/issues)

---

<div align="center">
  <strong>Myrmeon Quant</strong><br>
  Developer: <a href="https://github.com/linz90">Linz</a> · <a href="mailto:linjim1900@gmail.com">linjim1900@gmail.com</a><br>
  Copyright © 2026 Linz
</div>
