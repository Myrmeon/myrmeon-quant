"""Offline integration from Python publisher to Rust Reader with isolated raw archive."""
import io
import json
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
from research.myrmeon_source import Publisher

types = dict(score="decimal", n="integer", flag="boolean", at="timestamp_ns", msg="string",
             weights="decimal_array", meta="json")
values = dict(score="-0.25", n=7, flag=True, at=42, msg="sample", weights=["1", "-2"], meta={"id": 1})


def check(binary):
    declaration = dict(instrument="sample", alias="news", product="SPOT", fields=types,
                       freshness_ns=500000000, authorized_scope="data:controlled:read")
    def compile_binding(value):
        return subprocess.run([binary, "--custom-binding"], input=json.dumps(value).encode(),
                              capture_output=True, timeout=10)
    expected = json.loads(compile_binding(declaration).stdout)
    for invalid in [dict(declaration, freshness_ns=-1), dict(declaration, fields={"bad": "float"}),
                    dict(declaration, venue="binance-spot"), dict(declaration, authorized_scope=""),
                    dict(declaration, publisher_addr="127.0.0.1:1")]:
        rejected = compile_binding(invalid)
        assert rejected.returncode and rejected.stderr and not rejected.stdout
    stream = io.BytesIO()
    pub = Publisher(types, stream)
    for bad in [dict(values, flag=1), dict(values, n=False), dict(values, score=0.1), {},
                dict(values, score="0.123456789"), dict(values, meta={"ratio": 0.1})]:
        try:
            pub.publish(bad)
        except ValueError:
            continue
        raise AssertionError(bad)
    assert not stream.getvalue()
    assert pub.publish(values, event_time_ns=42) == 1
    assert pub.publish(dict(values, n=8)) == 2
    first, second = stream.getvalue().splitlines(keepends=True)
    forged = json.dumps(dict(json.loads(second), available_at_ns=5)).encode() + b"\n"
    for name, payload in [("valid", first + second), ("gap", second), ("duplicate", first + first),
                          ("clock", first + forged), ("truncated", first + second[:-1]),
                          ("wrong-type", first.replace(b"true", b"1")), ("oversize", b"x"*70000)]:
        with TemporaryDirectory() as d:
            root = Path(d)
            config = root / "source.json"
            config.write_text(json.dumps(dict(feed_mode="custom", venue="custom", instrument="sample",
                timeline="fixture", raw_dir=d, ready_file=str(root / "ready.json"), interval_ms=0,
                custom_source=dict(alias="news", product="SPOT", archive_only=True,
                                   fields=types, freshness_ns=500000000))), encoding="utf8")
            proc = subprocess.run([binary, "--config", str(config)], input=payload, capture_output=True, timeout=15)
            assert (proc.returncode == 0) == (name == "valid"), (name, proc.returncode, proc.stderr)
            report = json.loads((root / "reader-report.json").read_bytes())
            if name == "valid":
                assert report["raw_written"] == 2 and report["raw_dropped_total"] == 0, report
                binding = json.loads((root / "ready.json").read_bytes())["binding"]
                assert binding == expected
                assert binding["channel"] == "CUSTOM" and len(binding["required_fields"]) == 7
            else:
                assert report["status"] == "FAILED" and report["dataset_quality"] != "COMPLETE", report
            print(name, report["status"], report["raw_written"])


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions required")
    check(sys.argv[1])
