# Binance historical top-25 snapshots

`tardis_snapshot_replay.py` accepts local Tardis `book_snapshot_25` BTCUSDT files as CSV or CSV.gz. USD-M also takes the matching `derivative_ticker` file for mark prices. Use a new output directory. The tool preserves exchange and collector timestamps and imports each row as an independent book snapshot. [Tardis data types](https://docs.tardis.dev/downloadable-csv-files/data-types)

```text
python tardis_snapshot_replay.py --replay PATH_TO_MYRMEON_REPLAY --market spot --book SPOT.csv spot-output
python tardis_snapshot_replay.py --replay PATH_TO_MYRMEON_REPLAY --market usdm --book USD_M.csv --marks MARK.csv usdm-output
```

Use `--max-snapshots` to set the sample size, which defaults to 1,000. The tool writes normalized inputs, native history and quality reports, the generated backtest configuration with input SHA-256 checksums, and the native `result.json` with orders, fills and ledger. The included smoke strategy alternates its target between 0.002 BTC and flat on snapshot decisions, starting with 500 USDT at a configured 5 bps simulated fee.
