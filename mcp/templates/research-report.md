---
title: <one-line research question or finding>
strategy_id: <strategy id, or "independent" when no registered strategy is bound>
strategy_version: <installed version, or "n/a">
market: <venue · product · instrument, e.g. Binance USD-M · BTCUSDT>
topic: <short slug, e.g. book-imbalance>
task_ids: <task-id, task-id>
created_at: <UTC ISO-8601, e.g. 2026-12-06T02:05:00Z>
author: <agent identity, e.g. Myrmeon Parent Agent (principal)>
---

# <Report title>

## 1. Research question and hypothesis

State the question, then list hypotheses and what observation would change the conclusion.

## 2. Strategy logic and rationale

Describe the mechanism and the economic, statistical or market-microstructure reason it might work.

## 3. Data, window and parameters

- Data identity: dataset IDs and SHA-256.
- Window and clock: availability bounds, timezone.
- Effective parameters: only what the runs actually used.

## 4. Experiment design

List the runs and what each changes (one variable at a time where possible), including control conditions and execution assumptions.

## 5. Results

Report measured numbers only: equity, return, fills, fees, drawdown and other metrics that actually exist in the results. Do not invent a metric.

## 6. Comparison across experiments and versions

Compare runs, parameter variants and strategy versions; note which differences are measured and which are inferred.

## 7. Interpretation and counter-evidence

Separate verified facts, measured relations, inference, untested hypotheses and counter-cases.

## 8. Trading frictions

Fees, spread/depth, latency, fill assumptions and liquidity limits, as modeled or omitted.

## 9. Data quality, statistical reliability and limitations

Coverage, gaps, duplicates, sample size and what the result cannot support.

## 10. Conclusion

What the evidence supports, what it does not, and the correct way to describe the result.

## 11. Next experiments

Concrete discriminating experiments with the expected evidence.

## 12. Evidence references

- Task IDs and their `report_sha256` values.
- Strategy version / manifest digest.
- Dataset identities and source digests.
- Related reports and research-memory notes.
