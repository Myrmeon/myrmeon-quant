# One inventory target in three forms

Rust supports two deployment choices. The existing example links a registry
entry. [The standalone project](process/src/main.rs) implements the same
target in a separate worker process. Follow the [build instructions](../../docs/custom-strategies.md#standalone-rust-process)
to run it without rebuilding the platform.

See [custom strategies](../../docs/custom-strategies.md) for the native export and
[contract.py](contract.py) for synthetic budget and exit bindings. The contract
builder performs no account lookup or submission.

Use Python 3.12 and a local Replay build with the custom strategy interface. From the checkout root, pass the executable path explicitly. On Linux use the path to `myrmeon-replay` without the `.exe` suffix.

```powershell
python -B examples/custom-strategy/run.py --replay ./bin/myrmeon-replay.exe
python -B tools/check_custom_strategy.py --replay ./bin/myrmeon-replay.exe
```

[run.py](run.py) creates six synthetic book snapshots in a temporary directory. It runs each version twice to check determinism. The declarative rules, the linked Rust strategy and [the Python callback](inventory_target.py) all enter at a bid of 100 and close at 105. With a one-unit spread and zero fees, Replay buys one unit at 101 and sells at 105. Each route ends with 504 synthetic USDT and zero BTC. The check compares the full fill logs and final ledgers and exercises error handling.

For fee-bearing Spot, USD-M and prediction examples, follow the
[isolated Paper and managed MCP checks](../../docs/custom-strategies.md#paper-with-the-same-python-source).
The managed test ends the client before entry and reconnects after the exit.

## Write a Python callback

For the separate private Worker route, use
`rules_for("PYTHON", registry, budget_buy, python_worker=True)` in
[contract.py](contract.py), set python_worker on the compose request and
follow the [operator callback instructions](../../docs/custom-strategies.md#trusted-operator-callback).
The following driver is for Replay.

Import your own trusted function directly from a Python file. Include [tools/research](../../tools/research) on the Python import path. See `custom_rules` in [run.py](run.py) for the first unconditional rule and the following order rule. Set the Python rule's `source_sha256` to `source_sha256(on_event)` when preparing the config. The SDK checks the configured identity again on every step.

```python
from inventory_target import on_event
from myrmeon_strategy import run_replay, source_sha256

print(source_sha256(on_event))
report = run_replay(replay_path, config_path, report_path,
                    name="inventory_target", version=1, on_event=on_event, timeout=60)
```

Read `frame["time_ns"]` as an integer string and `frame["inputs"]` as named decimal strings. Return exactly the declared keys with decimal strings of up to eight fractional digits. Use `None` for an unavailable value. The example returns a target and Replay applies `TARGET_POSITION_IOC`. Keep callbacks deterministic across repeated runs. The Rust digest comes from the local binary's `rust_functions` catalog.

The Python callback runs with the calling process's permissions. The SHA-256 covers the raw defining file, including line endings. Imported dependencies and runtime state are outside that digest. Use trusted code only. The timeout stops the native child. Python cannot forcibly interrupt an already running callback thread.
