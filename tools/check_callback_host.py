"""Exercise the isolated Python callback host with local synthetic inputs."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Timer
import unittest


HOST = Path(__file__).resolve().parent / "research" / "myrmeon_callback_host.py"
FAILURE = b"MYRMEON_CALLBACK_FAILED"
SYNTHETIC = """\
from decimal import Decimal
import os
import sys

print("loaded")
os.write(1, b"library print\\n")
assert sys.flags.isolated and sys.dont_write_bytecode
count = 0

def on_event(frame):
    global count
    count += 1
    print("step", count)
    return {"target": str(Decimal(frame["inputs"]["bid"]) + count), "optional": None}
"""


class Host(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory(prefix="callback host ")
        self.addCleanup(temp.cleanup)
        self.source = Path(temp.name) / "source file.py"
        self.save(SYNTHETIC)

    def save(self, text):
        data = text.replace("\n", "\r\n").encode()
        self.source.write_bytes(data)
        self.sha = hashlib.sha256(data).hexdigest()

    def command(self, *, digest=None, outputs="target,optional"):
        return [sys.executable, "-I", "-B", "-u", HOST, "--source", self.source,
                "--sha256", digest or self.sha, "--name", "fixture", "--version", "1",
                "--outputs", outputs]

    def step(self, **changes):
        frame = dict(schema="myrmeon-strategy-step/1", id="abc", name="fixture", version=1,
                     source_sha256=self.sha, time_ns="123", inputs={"bid": "100.25"})
        return json.dumps({**frame, **changes}, separators=(",", ":")).encode() + b"\n"

    def run_host(self, data, **options):
        return subprocess.run(self.command(**options), input=data, capture_output=True, timeout=10)

    def rejected(self, data, **options):
        result = self.run_host(data, **options)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, b"")
        self.assertEqual(result.stderr.strip(), FAILURE)

    def test_interactive_reuse_and_separate_prints(self):
        with subprocess.Popen(self.command(), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE) as proc:
            timer = Timer(10, proc.kill)
            timer.start()
            try:
                for i, uid in enumerate(("abc", "def"), 1):
                    proc.stdin.write(self.step(id=uid))
                    proc.stdin.flush()
                    self.assertEqual(json.loads(proc.stdout.readline()), {
                        "id": uid, "outputs": {"target": f"{100+i}.25", "optional": None},
                    })
                    # After the first frame, every subsequent step uses the same module.
                    self.source.write_bytes(b"raise RuntimeError('unexpected reload')")
                proc.stdin.close()
                self.assertEqual(proc.wait(timeout=5), 0)
                self.assertEqual(proc.stdout.read(), b"")
                self.assertEqual(proc.stderr.read().splitlines(), [b"loaded", b"library print", b"step 1", b"step 2"])
                self.assertFalse((self.source.parent / "__pycache__").exists())
            finally:
                timer.cancel()
                if proc.poll() is None:
                    proc.kill()

    def test_no_code_before_first_valid_step(self):
        result = self.run_host(b"")
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, b"", b""))
        cases = [
            self.step(name="other"), self.step(version=2), self.step(source_sha256="1" * 64),
            self.step(source="untrusted"), self.step(inputs={"bid": 100}), self.step()[:-1],
            self.step().replace(b'"id":"abc"', b'"id":"abc","id":"def"'),
            b"invalid\n", b" " * 16384 + b"\n",
        ]
        for i, data in enumerate(cases):
            with self.subTest(case=i):
                self.rejected(data)

    def test_source_bytes_and_declaration(self):
        wrong = "a" * 64
        self.rejected(self.step(source_sha256=wrong), digest=wrong)
        self.rejected(self.step(), outputs="target,target")
        self.rejected(self.step(), outputs="target,")

    def test_invalid_callback_fails_without_details(self):
        for code in ("pass", "invalid private syntax!", "async def on_event(frame): return {}",
                     "def on_event(frame): raise ValueError('private' + str(frame))",
                     "def on_event(frame): raise SystemExit(0)",
                     "def on_event(frame): return {'target': 'NaN', 'optional': None}",
                     "def on_event(frame): return {'target': 1.0, 'optional': None}",
                     "def on_event(frame): return {'target': '1'}"):
            with self.subTest(code=code):
                self.save(code)
                self.rejected(self.step() + self.step(id="def"))

    def test_bad_second_step_stops_dispatch(self):
        self.save("def on_event(frame): return {'target':'1', 'optional':None}")
        r = self.run_host(self.step() + self.step(version=2) + self.step(id="def"))
        self.assertEqual(r.returncode, 1)
        self.assertEqual(json.loads(r.stdout), {"id": "abc", "outputs": {"target": "1", "optional": None}})
        self.assertEqual(r.stderr.strip(), FAILURE)


if __name__ == "__main__":
    unittest.main(verbosity=2)
