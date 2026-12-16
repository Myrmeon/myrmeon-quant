"""One-way Python publisher for a Myrmeon CUSTOM Reader. No service credentials."""
import json
import re
import sys
from decimal import Decimal

_TYPES = {"decimal", "integer", "boolean", "timestamp_ns", "string", "decimal_array", "json"}


def _integer(v, minimum=-(1 << 63)):
    if type(v) is not int or not minimum <= v < (1 << 63):
        raise ValueError("Expected a signed 64-bit integer within range")
    return v


def _decimal(v):
    if isinstance(v, Decimal):
        if not v.is_finite() or v.adjusted() > 18 or v.as_tuple().exponent < -8:
            raise ValueError("Expected a finite decimal with at most eight places")
        v = format(v, "f")
    if type(v) is int:
        v = str(v)
    if not isinstance(v, str) or not re.fullmatch(r"-?(0|[1-9][0-9]{0,17})(\.[0-9]{1,8})?", v):
        raise ValueError("Use a decimal string, Decimal or integer")
    return v


def _encode(kind, value, depth=0):
    if depth > 32:
        raise ValueError("Nested payload too deep")
    if kind == "decimal":
        return _decimal(value)
    if kind == "integer":
        return _integer(value)
    if kind == "timestamp_ns":
        return _integer(value, 0)
    if kind == "boolean" and type(value) is bool:
        return value
    if kind == "string" and isinstance(value, str) and len(value.encode()) <= 4096:
        return value
    if kind == "decimal_array" and isinstance(value, (list, tuple)) and len(value) <= 1024:
        return [_decimal(v) for v in value]
    if kind == "json":
        if isinstance(value, dict) and all(isinstance(k, str) for k in value):
            return {k: _encode(kind, v, depth + 1) for k, v in value.items()}
        if isinstance(value, list):
            return [_encode(kind, v, depth + 1) for v in value]
        if value is None or type(value) in (str, bool):
            return value
        return _integer(value)
    raise ValueError(f"Invalid {kind} value")


class Publisher:
    def __init__(self, fields, stream=None, first=1):
        if not 1 <= len(fields) <= 64 or any(
                not re.fullmatch("[a-zA-Z0-9_]{1,48}", k) or v not in _TYPES for k, v in fields.items()):
            raise ValueError("Invalid custom field declaration")
        self.fields = dict(fields)
        self.stream = sys.stdout.buffer if stream is None else stream
        self.sequence = _integer(first, 1)
        self.failed = False

    def publish(self, values, *, event_time_ns=None):
        if self.failed or self.sequence >= (1 << 63) - 1:
            raise RuntimeError("Publisher closed")
        if values.keys() != self.fields.keys():
            raise ValueError("Field set differs from declared schema")
        if event_time_ns is not None:
            _integer(event_time_ns, 0)
        data = {f"custom.{ty}.{k}": _encode(ty, values[k]) for k, ty in self.fields.items()}
        def encode(value):
            return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()
        if len(encode(data)) > 65536:
            raise ValueError("Custom payload too large")
        frame = encode(dict(schema="myrmeon-custom-observation/1", sequence=self.sequence,
                            occurred_at_ns=event_time_ns, fields=data)) + b"\n"
        self.failed = True
        if self.stream.write(frame) != len(frame):
            raise OSError("Incomplete custom observation")
        self.stream.flush()
        self.failed = False
        self.sequence += 1
        return self.sequence - 1
