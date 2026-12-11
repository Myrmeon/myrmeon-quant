import hashlib
import json
import struct
import unittest
from myrmeon_worker_checkpoint import decode_checkpoint, MAGIC, HEADER_LIMIT


def seal(body):
    body = dict(body)
    raw = json.dumps(body, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()
    return json.dumps({**body, "checkpoint_digest": hashlib.sha256(raw).hexdigest()}, ensure_ascii=False).encode()


class WorkerCheckpointFormatTests(unittest.TestCase):
    def test_framed_state(self):
        raw = b'{"data":"' + b'x' * (HEADER_LIMIT + 1) + b'"}'
        body = {"schema": "myrmeon-worker-private-state/2", "raw_state_bytes": len(raw), "state_digest": hashlib.sha256(raw).hexdigest(), "resume": {"input_cursor": 41}}
        header = seal(body)
        encoded = MAGIC + struct.pack("<Q", len(header)) + header + raw
        meta, result = decode_checkpoint(encoded)
        self.assertEqual(result, raw)
        self.assertEqual(meta["resume"]["input_cursor"], 41)
        for bad in (encoded[:-1], encoded[:-1] + b'x', MAGIC + struct.pack("<Q", HEADER_LIMIT + 1)):
            with self.assertRaises(ValueError): decode_checkpoint(bad)
        body["resume"]["input_cursor"] = 99
        tampered = json.loads(seal(body)); tampered["checkpoint_digest"] = meta["checkpoint_digest"]
        bad_header = json.dumps(tampered).encode()
        with self.assertRaises(ValueError): decode_checkpoint(MAGIC + struct.pack("<Q",len(bad_header)) + bad_header + raw)

    def test_legacy(self):
        raw = b'{}'
        body = {"schema": "myrmeon-worker-private-state/1", "state_bytes": raw.hex(), "state_digest": hashlib.sha256(raw).hexdigest(), "resume": {"input_cursor": 7}}
        self.assertEqual(decode_checkpoint(seal(body))[1], raw)
        body["state_bytes"] = "ffff"
        with self.assertRaises(ValueError): decode_checkpoint(seal(body))

if __name__ == "__main__": unittest.main()
