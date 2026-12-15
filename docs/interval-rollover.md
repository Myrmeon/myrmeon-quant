# Continuous interval rollover

For actual public subscriptions use the series runner. The injected adapter described below also supports recorded evidence. See [interval series](interval-series.md).

The interval core's rollover adapter runs a strict-clock plan against a rolling series of synthetic or recorded markets. Offline replay and injected read-only shadow use the same selector, observation series, and strategy graph. The adapter consumes supplied metadata and verified book projections and emits shadow intent IDs. It has no Reader subscription, credential access, timer host, or execution connection.

## Calendar and feeds

Provide a JSON object with schema `interval-rollover/1`, the first `origin_ns`, fixed `duration_ns`, and `preload_ns` with `0 < preload_ns <= duration_ns`. All times are UTC nanoseconds. Each half-open window begins at `origin_ns + n * duration_ns`. The adapter applies the template's phase, decision period, and lateness budget to each window. It requires strict `lt` visibility, with recorded availability on the enclosing input.

- `family` matches the exact declared market series. `outcomes` maps each template target alias to an exact outcome name. `references` maps each read-only alias to its approved generation. Reference input must match both that generation and the source binding in the template.
- Each input is `{"available_at_ns": T, "observation": { ... }}`. Supply inputs in nondecreasing availability order. Retain the original tape order for equal-time inputs. The latest available metadata controls eligibility. Metadata and books for a window are accepted from its preload start until its exclusive end. Preload needs prior metadata and the exact binding. The adapter discards expired market observations and retires old books at the next window opening.
- Metadata names `type: "metadata"`, a `market` object with `family`, `id`, `start_ns`, `end_ns` and `bindings` from exact outcome name to book binding, and an `eligible` flag. A metadata refresh can add previously missing bindings. Existing binding identities must remain consistent. Use `eligible: false` to withdraw a candidate.
- Book observations name `type: "book"`, `market_id`, `start_ns`, `binding`, `verified` and `event`. The event follows the interval scalar format and supplies the best ask from a complete, verified snapshot or reconstructed book. Reference observations name `type: "reference"`, `binding`, `generation`, `verified` and `event`. The input producer attests verification. A failed verification becomes a GAP. Serialize a healthy snapshot with a new sequence after repair. The adapter checks event timing, freshness, sequence and identity with the existing interval rules.
- A read-only receipt names `type: "receipt"`, `intent_id`, `receipt_id` and `status`. The adapter decorates each receipt with the owner recorded when its shadow intent was emitted. An unknown intent produces a null owner. Receipt status comes from the caller. The adapter neither executes orders nor reconciles account state. It retains the owner index across checkpoints for the run's lifetime, so checkpoint storage grows with emitted intents.

## Selection and state

Beginning at each opening, the adapter requires one eligible candidate with complete, distinct bindings for the declared outcomes. It pins that market for the window. No candidate, multiple eligible candidates, incomplete bindings, loss of book readiness or a replacement for a pinned market blocks new intents. Healthy metadata and books can restore the same pinned market. An initially missing candidate can be selected later, with earlier ticks and confirmation left closed. A malformed input stops the example so the caller can repair or reject the recorded stream.

The new engine binds the selected market and window into the plan and intent identity. Confirmation, attempt count, cooldown, and session-anchored graph state start fresh. The approved reference generation keeps its bounded observations, sequence and fault history. New grid state can warm from reference history visible at the new tick. Earlier tick output stays frozen. Only the selected market's own preloaded book is available to its graph. Old intents and late receipts continue to point to the old session, market and binding even after the old book is discarded.

## Reader Worker

Build the opt-in Worker and run the local integration witness from the repository root.

```powershell
cargo build --locked --offline --manifest-path native/Cargo.toml -p myrmeon-runtime --features interval,polymarket-native --bin myrmeon-reader --bin myrmeon-strategy-worker
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'native/target' }
python -B examples/interval/rollover.py "$target/debug/myrmeon-reader.exe"
```

The [witness](../examples/interval/rollover.py) sends controlled wire data through the local Reader and passes its normalized rows into a separate Worker process. It exercises a spot reference and two prediction markets, delta reconstruction, sequence loss, NEX epoch change, pinned ownership, late receipts, process restart and silent wall ticks. No live subscription or account is involved.

Both Worker modes take JSONL on stdin and write only trace and checkpoint rows to stdout. Start with a header containing `calendar` (the calendar above) and `through_ns` (inclusive UTC stop time). Use the decimal string of the approved Reader source generation for each reference, for example `{"x":"1"}`. Bind references exactly as in single-window Reader mode. Give each target outcome a distinct `venue/product/instrument/BOOK` binding in metadata.

- `--interval-rollover-recorded` advances on each input and through the header horizon at EOF. Preserve availability order and original ordering of ties.
- `--interval-rollover-shadow` runs a monotonic timer anchored to UTC and continues until the header horizon even after EOF. Use current windows and a future stop time. The Worker rejects future availability and stamps each admitted frame at local consumption. Supply next-window metadata during preload, even when the original Reader time is earlier. A delayed restart runs overdue ticks under the template lateness budget.

Interleave the metadata and receipt envelopes above with unwrapped `myrmeon-normalized-market-event/1` rows. Scalar input envelopes are rejected. The caller supplies metadata and must filter expired or unrelated subscriptions. A book must resolve to exactly one visible candidate and outcome. Producer changes, stale sequence identities and unauthorized reference generations stop the run. Exact repeats of the last Reader row are ignored. Snapshot and delta rows share a ladder per book. A discontinuity discards the old ladder until a new snapshot. The projected sequence is an admission ordinal per stream. The projected identity incorporates generation, sequence and Reader digest.

Send `{"checkpoint":true}` at a tape boundary to emit a checkpoint without closing the run. Save the returned `resume` payload with the committed input cursor and output position, and retain `prefix` independently. To restart in the same mode, add both fields to the header with the original calendar, then supply only the unread suffix. The Worker checks the state digest and core prefix and reconstructs each ladder from the latest snapshot and subsequent deltas. Storage grows with the delta suffix and intent ownership index. The caller owns durable atomic persistence and must use trusted checkpoints. A digest detects corruption and provides no authentication.

## Run the scalar core example

Run from the repository root in PowerShell with the pinned Rust toolchain and populated Cargo cache.

```powershell
cargo build --locked --offline --manifest-path native/Cargo.toml -p myrmeon-core --features interval --example interval_rollover
$exe = 'native/target/debug/examples/interval_rollover.exe'
$template = Get-Content examples/interval/dual.json -Raw | ConvertFrom-Json
$calendar = @{
  schema = 'interval-rollover/1'; origin_ns = 4000000000; duration_ns = 1000000000
  preload_ns = 500000000; family = 'synthetic'
  outcomes = @{ y = 'YES' }; references = @{ x = 'reference/1' }; template = $template
} | ConvertTo-Json -Depth 64 -Compress
$metadata = '{"available_at_ns":4800000000,"observation":{"type":"metadata","market":{"family":"synthetic","id":"second","start_ns":5000000000,"end_ns":6000000000,"bindings":{"YES":"synthetic/second/YES/BOOK"}},"eligible":true}}'
$reference = '{"available_at_ns":4900000000,"observation":{"type":"reference","binding":"venue-a/reference","generation":"reference/1","verified":true,"event":{"source":"x","seq":1,"id":"reference-1","occurred_at_ns":4900000000,"received_at_ns":4900000000,"value":"105"}}}'
$book = '{"available_at_ns":4950000000,"observation":{"type":"book","market_id":"second","start_ns":5000000000,"binding":"synthetic/second/YES/BOOK","verified":true,"event":{"source":"y","seq":1,"id":"ask-1","occurred_at_ns":4950000000,"received_at_ns":4950000000,"value":"102"}}}'
@($calendar, $metadata, $reference, $book, '{"through_ns":5100000000}') | & $exe replay
```

If `CARGO_TARGET_DIR` is set, take the executable from its corresponding `debug/examples` directory. The example starts with missing metadata and first emits a shadow intent at 5.1 s. Replay drives earlier ticks before each input. Injected shadow drives identical ticks by interleaving `{"through_ns":T,"now_ns":T}` watermarks before inputs whose availability equals a due tick. Supply watermarks during silence. To reproduce delayed ticks in shadow, supply a later `now_ns`; the clock stops admission and resets confirmation when a tick exceeds the plan's lateness budget. Both modes finish at EOF and require a final watermark to advance through trailing silence.

Use `Rollover::checkpoint` and `Rollover::resume` for a trusted checkpoint plus an independently retained input digest. Resume checks the version, whole checkpoint digest, calendar identity and input digest. The caller owns atomic storage of checkpoint, tape cursor and emitted results. The existing single-window checkpoint format is separate. See the [rollover integration tests](../native/myrmeon-core/tests/interval_rollover.rs) for replay and shadow agreement, restart, gate failures, and prior-window receipt ownership.
