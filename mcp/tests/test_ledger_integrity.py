"""Regression tests for real ledger files, retention and fail-closed recovery."""
from __future__ import annotations
import json
import sys
import tempfile
import unittest
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from myrmeon_mcp_ledger import DurableLedger, LedgerIntegrityError, EFFECT_CONTROL, EFFECT_TASK

class LedgerIntegrityTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.clock = 100

    def tearDown(self):
        self.temp.cleanup()

    def now(self):
        self.clock += 1
        return self.clock

    def ledger(self):
        return DurableLedger(self.root, max_active=16, now_ns=self.now)

    def commit(self, ledger, i, extra=None):
        key = f"cmd-{i}"
        digest = ledger.payload_digest({"i": i})
        with ledger.transaction():
            self.assertEqual(ledger.begin("control", key, digest, EFFECT_CONTROL).status, "PROCEED")
            ledger.commit("control", key, digest, effect_kind=EFFECT_CONTROL,
                          effect_state="DONE", ok=True, extra=extra)

    def index(self):
        return json.loads((self.root / "archive/index.json").read_text(encoding="utf-8"))

    def replay(self, ledger, victim):
        with ledger.transaction():
            return ledger.begin(victim["tool"], victim["command_id"], victim["payload_digest"], EFFECT_CONTROL)

    def populate(self, n=17):
        ledger = self.ledger()
        for i in range(n): self.commit(ledger, i)
        return ledger

    def test_prune_never_overwrites_retained_chunk(self):
        ledger = self.populate(35)
        old = self.index()["chunks"]
        path = self.root / "archive" / old[-1]["file"]
        original = path.read_bytes()
        victim = json.loads(original.split(b"\n")[0])
        with ledger.transaction(): ledger.prune_archive(old[1]["created_at_ns"])
        for i in range(35,44): self.commit(ledger,i)
        files = [row["file"] for row in self.index()["chunks"]]
        self.assertEqual(len(set(files)),len(files))
        self.assertEqual(path.read_bytes(),original)
        self.assertEqual(self.replay(self.ledger(),victim).status,"REPLAY")

    def test_missing_or_tampered_archive_is_not_a_miss(self):
        self.populate()
        path = self.root / "archive" / self.index()["chunks"][0]["file"]
        original = path.read_bytes()
        victim = json.loads(original.split(b"\n")[0])
        path.write_bytes(original+b"\n")
        with self.assertRaises(LedgerIntegrityError): self.replay(self.ledger(),victim)
        path.unlink()
        with self.assertRaises(LedgerIntegrityError): self.replay(self.ledger(),victim)

    def test_index_missing_or_row_removed_fails_closed(self):
        self.populate()
        path = self.root / "archive/index.json"
        data = self.index()
        chunk = self.root / "archive" / data["chunks"][0]["file"]
        victim = json.loads(chunk.read_bytes().split(b"\n")[0])
        data["chunks"] = []
        path.write_text(json.dumps(data),encoding="utf-8")
        with self.assertRaises(LedgerIntegrityError): self.replay(self.ledger(),victim)
        path.unlink(); chunk.unlink()
        with self.assertRaises(LedgerIntegrityError): self.replay(self.ledger(),victim)

    def test_read_only_cache_is_bounded(self):
        self.populate(320)
        fresh = self.ledger()
        for i in range(300): self.assertIsNotNone(fresh.find_by_command("control", f"cmd-{i}"))
        self.assertLessEqual(len(fresh._cache),256)

    def test_unicode_json_separator_is_not_a_record_boundary(self):
        ledger = self.ledger()
        self.commit(ledger,0, {"detail":"left\u2028right"})
        for i in range(1,17): self.commit(ledger,i)
        found = self.ledger().find_by_command("control","cmd-0")
        self.assertEqual(found["detail"],"left\u2028right")

    def test_corrupt_task_is_not_absent_during_pending_effect(self):
        ledger = self.ledger()
        digest = ledger.payload_digest({"task":"a"})
        key = ledger.command_key("task","cmd-a")
        task = ledger.deterministic_task_id(key,digest)
        self.assertEqual(ledger.begin("task","cmd-a",digest,EFFECT_TASK,task).status,"PROCEED")
        ledger.create_task({"task_id":task,"task_type":"BACKTEST","state":"QUEUED"})
        ledger._task_path(task).write_text("{")
        with self.assertRaises(LedgerIntegrityError):
            self.ledger().begin("task","cmd-a",digest,EFFECT_TASK,task)
