# b13 differential oracle — run instructions and provenance

`b13_oracle.py` is the independent oracle for the MC-03/MC-04 differential. It contains faithful
extractions (with source anchors in its docstring and in `expected.json.source_anchors`) from the b13
worktree restored for this supplement:

- `b13 feature pipeline, pipeline.py lines 63-132` — L1 book feature arithmetic
  (`_book_values`, `_exact_add`, `_exact_subtract`, `_deterministic_divide`,
  `_arithmetic_context` with ROUND_HALF_EVEN and InvalidOperation/DivisionByZero/Overflow traps);
- `b13 composite features, composite.py lines 25-27` — `TARGET_FEATURE_SPEC = frozen-replay-l1/1`
  (`best_bid`,`best_ask`,`mid`,`spread`, `depth_levels=1`), the approved active-scope target features;
- `b13 research rule specification, spec.py lines 93-229` — strong Kleene rule truth (`all`/`any`/`not`/`compare`,
  comparators lt/lte/eq/gte/gt, `UNKNOWN` for a missing/None feature, finite-Decimal validation);
- `b13 parity, low_probability, no_trade and wallet_copy strategy modules` — real `trigger_ast`
  shapes used as rule fixtures; only the same approved node kinds/fields/operators are composed.

New component maths that has no b13 implementation (`ema.standard@1`, `legacy_n_ema@1`,
`spread_ratio@1`) is implemented here independently with the declared candidate contract
(`exact-fixed-1e-8`, ROUND_HALF_EVEN) so the Rust side is compared against an independent
implementation of the same written semantics, not "looks similar".

## Run

```
python evidence/mc/oracle/b13_oracle.py
```

Output: `evidence/mc/oracle/expected.json`
- sha256 `01db09941c29ec1668d5e3e2f8fba22fd75e5779bbccfd53d4117c1a7f69accd` (Python 3.12.7)
- fixtures sha256 `427b2396c0d244abf7b2fc00925cf33ae7e9f99154ac112523ec4f87f3635a01`

`expected.json` is committed, and `cargo test` reads it directly; run the script only to refresh
the expected values. Every numeric section is reproducible across interpreters: the only field
that varies is the recorded `python` version, so the **artifact** sha256 changes with the
interpreter while `fixtures_sha256` and all fixtures, features, trajectories and anchors stay
byte-identical (verified with Python 3.12.14 and 3.14.5).

Consumed by `native/myrmeon-runtime/tests/mc_differential.rs` (4 tests):
`b13_l1_features_match_declared_precision`, `b13_kleene_rule_truth_matches`,
`component_trajectories_match_oracle`, `oracle_artifact_is_pinned`.

## Precision note (deliberate, not hidden)

b13 retains exact decimal values. For book `b3` (raw 1e-8 sum is odd) b13's `mid` is the exact
9-decimal `100.000000015`, while the candidate declares 8-digit output precision and therefore
ROUND_HALF_EVEN `100.00000002`. The oracle records `mid_exact` and the declared-precision value
separately; the Rust differential compares the declared-precision value and asserts the documented
divergence for that book. All even-sum books are exact in both implementations.
