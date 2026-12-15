# Research tools

The Windows distribution includes these utilities under `tools/research/`. Run them with the prepared Python 3.12 runtime. Install DuckDB in the research environment when reading PendulumFlow Parquet directly. The release includes Myrmeon's native Reader and Replay executables.

For clocked research see the [Shadow timing and execution summary](../../docs/interval-series.md#shadow-execution-comparisons).

| Market | Tool |
| --- | --- |
| Binance Spot and USD-M | [Tardis BTCUSDT top-25 snapshot import and native Replay](binance/README.md) |
| Public series | [Multi-source reference feeds and simulated wallets](../../docs/interval-series.md) and [timing summary](interval_summary.py) |
| Polymarket | [Reader recording, archived data import and segment Replay](polymarket/README.md) |
| Polymarket | [Frozen holdout and transaction-cost comparisons](polymarket/README.md#holdout-and-transaction-costs) |
