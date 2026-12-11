"""Read the legacy or framed local Worker checkpoint for diagnostics, not recovery authority."""
import hashlib
import json
import struct

MAGIC = b"MYRMEON-WORKER-STATE/2\n"
HEADER_LIMIT = 16 * 1024 * 1024
RAW_LIMIT = 256 * 1024 * 1024


def decode_checkpoint(data: bytes):
    if data.startswith(MAGIC):
        start = len(MAGIC) + 8
        if len(data) < start:
            raise ValueError("truncated checkpoint length")
        n = struct.unpack_from("<Q", data, len(MAGIC))[0]
        if n > HEADER_LIMIT or start + n > len(data):
            raise ValueError("invalid checkpoint header length")
        meta = json.loads(data[start:start+n])
        raw = data[start+n:]
        if meta.get("schema") != "myrmeon-worker-private-state/2" or "state_bytes" in meta:
            raise ValueError("invalid framed checkpoint schema")
        if len(raw) > RAW_LIMIT or meta.get("raw_state_bytes") != len(raw):
            raise ValueError("checkpoint payload length mismatch")
    else:
        if len(data) > HEADER_LIMIT:
            raise ValueError("legacy checkpoint too large")
        meta = json.loads(data)
        if meta.get("schema") != "myrmeon-worker-private-state/1":
            raise ValueError("invalid legacy checkpoint schema")
        raw = bytes.fromhex(meta["state_bytes"])
    if hashlib.sha256(raw).hexdigest() != meta.get("state_digest"):
        raise ValueError("checkpoint state digest mismatch")
    # Runtime verifies the canonical Rust envelope seal before using recovery metadata.
    # This diagnostic reader additionally checks it using the identical integer-only JSON form.
    if "checkpoint_digest" in meta or "resume" in meta or data.startswith(MAGIC):
        body = dict(meta)
        seal = body.pop("checkpoint_digest", None)
        encoded = json.dumps(body, sort_keys=True, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()
        if hashlib.sha256(encoded).hexdigest() != seal:
            raise ValueError("checkpoint envelope digest mismatch")
    return meta, raw
