"""Synthetic native Replay. Pass the native binary directory as the only argument."""
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/"examples/custom-strategy"))
import run as demo
import myrmeon_strategy as sdk

seen = []


def on_event(frame):
    seen.extend(sdk.economic_events(frame))
    return demo.on_event(frame)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp)
        demo.write_book(out)
        rules = sdk.with_economic_events(demo.custom_rules("PYTHON", sdk.source_sha256(on_event)))
        demo.write_config(out/"config.json", rules)
        report = demo.run_replay(Path(sys.argv[1])/"myrmeon-replay.exe", out/"config.json",
                                 out/"result.json", name=demo.NAME, version=demo.VERSION, on_event=on_event)
        assert seen == ["SNAPSHOT", "POSITION_CHANGED", "POSITION_CHANGED"] * 2, seen
        assert report["fills"] == 2
        print("Replay economic events", seen)
