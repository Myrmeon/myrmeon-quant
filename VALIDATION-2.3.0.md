# Myrmeon 2.3.0 Windows validation

The native source digest was `41d67b62901c7890d27c6a528089ac5434d3bffe1f02351cab253d38a6fcb315`. The controlled binaries enable local exchange fixtures. The Windows package uses production Release binaries built from the same Rust sources. The desktop bridge checks use synthetic receipts. No live orders were placed.

| Scope | Evidence |
|---|---|
| M1 | Delayed first account check, waiting without a reservation, duplicate confirmations, one GTC placement. Spot and USD-M market orders through local TLS peers. |
| M2 | Withdrawal before dispatch, expiry, rejection above the cap and competing orders against one balance. |
| M3 | Cancel confirmed, forced process termination after cancellation, PostgreSQL recovery with the same order identity and no resend. Lost replies, partial fills, fee handling and cancellation races also covered separately in component tests. |

## Reproduction

Use isolated scratch directories and a disposable local PostgreSQL installation. Run from the repository root. FULL is the controlled native binary directory. MIN contains the same binaries except the Worker and replay executable. PG is the PostgreSQL bin directory. Use the test Python environment with the synthetic exchange dependencies.

```text
python tools/check_owner_claims.py MIN PG --personal --delay-watch
python tools/check_terminal.py FULL PG --personal
python tools/check_terminal.py FULL PG --personal --perp
python tests/personal_bridge.py
python tests/personal_bridge.py --pending
cargo test --manifest-path native/Cargo.toml -p myrmeon-core --test personal_request
cargo test --manifest-path native/Cargo.toml -p myrmeon-runtime --features capital-controlled-fixtures,polymarket-native,interval --lib -- w3_ controlled_ observer_reads_are_bound live_permission_binds unused_approval_replacement
```

## Deferred work

- Review the durable ACK barrier for specific continuous series strategies separately. The ordinary Paper strategy timing does not cover these orders.
- Test a sustained PostgreSQL write outage, backpressure and subsequent recovery. The short check delayed a Journal reply only.
- Full regression suite, long-running contention, full migration and rollback rehearsal, end-to-end desktop automation, every order type and market, and a combined process crash during an unresolved partial fill remain outside this release check. Existing owners retain their original policy and Journal. Avoid a second writer or restoring a stale snapshot.
