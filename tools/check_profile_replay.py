"""Exercise the real MCP RustBridge and both staged artifacts on synthetic Replay."""
from pathlib import Path
from tempfile import TemporaryDirectory
import argparse
import os
from unittest.mock import patch

from check_strategy_paper import ROOT, EXE, demo, read
from myrmeon_mcp_rustbridge import BridgeError, RustBridge
from research.prepare_paper_callback import prepare
from myrmeon_strategy import with_economic_events


def check(profile, binaries, artifact, language):
    staged = prepare(profile, artifact, language=language)
    replay = binaries/("myrmeon-replay"+EXE)
    bridge = RustBridge(profile, replay, replay, replay, replay, profile)
    config, report, log = [profile/name for name in ("config.json","out.json","run.log")]
    demo.write_book(profile)
    rules = with_economic_events(demo.custom_rules(language, staged["source_sha256"]))
    demo.write_config(config, rules)
    with patch.dict(os.environ, MYRMEON_PAPER_CALLBACK_ROOT=str(profile)):
        proc = bridge.spawn_backtest(config, report, log)
        assert proc.wait(30) == 0, log.read_text()
        result = read(report)
        assert result["fills"] == 2 and result["deterministic"]
        assert demo.balances(result) == {"USDT":"504","BTC":"0"}
        (profile/"operator-profile.json").write_text("{}")
        try:
            bridge.spawn_backtest(config, report, log)
        except BridgeError as error:
            assert error.code == "INVALID_RESEARCH_PROFILE"
        else:
            raise AssertionError("expected operator profile rejection")
    print(language, "MCP Replay passed, cross-profile access rejected")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--rust-process", type=Path, required=True)
    args = parser.parse_args()
    with TemporaryDirectory() as tmp:
        check(Path(tmp)/"python",args.bin_dir.resolve(),ROOT/"examples/custom-strategy/inventory_target.py","PYTHON")
        check(Path(tmp)/"rust",args.bin_dir.resolve(),args.rust_process,"RUST_PROCESS")
