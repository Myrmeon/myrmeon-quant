"""Generate a deterministic synthetic spot book fixture for the Rust backtest.

The fixture is explicitly synthetic (not exchange history); the replay report records
its digest so the same input is reproducible. It is not evidence of real venue depth.
"""
import json
import sys
from pathlib import Path


def main(out: str, rows: int = 600, seed: int = 42) -> None:
    state = seed & 0xFFFFFFFF
    price = 100_000_000  # 1.0 at 1e-8 scale
    path = Path(out)
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="\n") as handle:
        for i in range(rows):
            state ^= (state << 13) & 0xFFFFFFFF
            state ^= state >> 17
            state ^= (state << 5) & 0xFFFFFFFF
            drift = (state % 41) - 20  # -20..20 ticks = -0.0000002..0.0000002
            price = max(10_000_000, price + drift * 1000)
            bid = price - 1_000
            ask = price + 1_000
            levels = 5
            bids = [
                {"price": f"{(bid - j * 1_000) / 1e8:.8f}", "qty": f"{1 + (j % 3) * 0.5:.8f}"}
                for j in range(levels)
            ]
            asks = [
                {"price": f"{(ask + j * 1_000) / 1e8:.8f}", "qty": f"{1 + (j % 3) * 0.5:.8f}"}
                for j in range(levels)
            ]
            row = {
                "ts_ns": 1_700_000_000_000_000_000 + i * 100_000_000,
                "bids": bids,
                "asks": asks,
                "last_price": f"{price / 1e8:.8f}",
            }
            handle.write(json.dumps(row, sort_keys=True, separators=(",", ":")) + "\n")
    print(f"wrote {rows} rows to {path}")


if __name__ == "__main__":
    main(sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 600,
         int(sys.argv[3]) if len(sys.argv) > 3 else 42)
