# Interval validation

From the native directory with cached dependencies run

```text
cargo test --offline --locked -p myrmeon-core --features interval --test interval --test interval_rollover --test interval_registry
cargo test --offline --locked -p myrmeon-runtime --features interval,polymarket-native --lib interval_rollover::
```

These synthetic tests cover clocked plans, replay, market transitions and simulated accounting. They do not demonstrate live fills or network latency. For a separate read-only observation see [continuous market data](interval-series.md). Record source timestamps, local receipt and decision times separately. Report disconnected windows and missing observations.
