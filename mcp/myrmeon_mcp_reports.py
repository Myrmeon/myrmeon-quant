"""Byte ranges over a terminal, canonical Rust replay report."""
import base64
import hashlib
import json
import mmap
import os
import re

from myrmeon_mcp_ledger import atomic_write_text, canonical_json, read_json
from myrmeon_mcp_rustbridge import BridgeError

SPACE = re.compile(rb"\s*")
STRUCTURE = re.compile(rb'["\[\]{}]')
SCALAR_END = re.compile(rb"[,}\s]")


def _after_string(source, start):
    mark = source.find(b'"', start + 1)
    while mark != -1:
        slash = mark - 1
        while slash > start and source[slash] == 92:
            slash -= 1
        if (mark - 1 - slash) % 2 == 0:
            return mark + 1
        mark = source.find(b'"', mark + 1)
    raise ValueError("unterminated report string")


def _after_value(source, start):
    first = source[start]
    if first == 34:
        return _after_string(source, start)
    if first not in (91, 123):
        end = SCALAR_END.search(source, start)
        if end is None or end.start() == start:
            raise ValueError("invalid report value")
        return end.start()
    stack = [93 if first == 91 else 125]
    cursor = start + 1
    while stack:
        token = STRUCTURE.search(source, cursor)
        if token is None:
            raise ValueError("incomplete nested report field")
        at = token.start()
        value = source[at]
        cursor = at + 1
        if value == 34:
            cursor = _after_string(source, at)
        elif value in (91, 123):
            stack.append(93 if value == 91 else 125)
        elif stack.pop() != value:
            raise ValueError("mismatched report delimiters")
    return cursor


def _index(stream, stamp, task):
    if not stamp["size"]:
        raise ValueError("empty native report")
    fields = {}
    with mmap.mmap(stream.fileno(), 0, access=mmap.ACCESS_READ) as source:
        cursor = SPACE.match(source, 0).end()
        if source[cursor:cursor + 1] != b"{":
            raise ValueError("report root must be an object")
        cursor = SPACE.match(source, cursor + 1).end()
        while source[cursor:cursor + 1] != b"}":
            if source[cursor:cursor + 1] != b'"':
                raise ValueError("invalid report field name")
            end = _after_string(source, cursor)
            key = json.loads(source[cursor:end])
            cursor = SPACE.match(source, end).end()
            if source[cursor:cursor + 1] != b":" or key in fields:
                raise ValueError("invalid or duplicate report field")
            start = SPACE.match(source, cursor + 1).end()
            end = _after_value(source, start)
            fields[key] = {"start": start, "size": end - start, "sha256": hashlib.sha256(memoryview(source)[start:end]).hexdigest()}
            cursor = SPACE.match(source, end).end()
            if source[cursor:cursor + 1] == b"}":
                break
            if source[cursor:cursor + 1] != b",":
                raise ValueError("invalid report field separator")
            cursor = SPACE.match(source, cursor + 1).end()
        if SPACE.match(source, cursor + 1).end() != len(source) or "outcome" not in fields:
            raise ValueError("incomplete native report")
        outcome = fields["outcome"]
        if outcome["size"] <= 32768:
            summary = json.loads(source[outcome["start"]:outcome["start"] + outcome["size"]])
        else:
            summary = {"status": task.get("outcome_status"), "reason": task.get("outcome_reason"), "full_detail_field": "outcome"}
        return {"stamp": stamp, "fields": fields, "field_names": list(fields), "outcome": summary, "sha256": hashlib.sha256(source).hexdigest()}


def page(report_path, index_path, task, args):
    with report_path.open("rb") as report:
        info = os.fstat(report.fileno())
        stamp = {"size": info.st_size, "mtime_ns": info.st_mtime_ns, "ctime_ns": info.st_ctime_ns, "inode": info.st_ino}
        index = read_json(index_path)
        if not index or index.get("stamp") != stamp:
            try:
                index = _index(report, stamp, task)
            except (IndexError, ValueError) as error:
                raise BridgeError("INVALID_NATIVE_REPORT", str(error)) from error
            atomic_write_text(index_path, canonical_json(index))
        selected = {"start": 0, "size": stamp["size"], "sha256": index["sha256"]}
        if "field" in args:
            selected = index["fields"].get(args["field"])
            if selected is None:
                raise BridgeError("FIELD_NOT_FOUND", args["field"])
        start = args.get("offset", 0)
        size = selected["size"]
        report.seek(selected["start"] + min(start, size))
        data = report.read(min(args.get("limit", 32768), max(0, size - start)))
    next_offset = start + len(data) if start + len(data) < size else None
    reply = {"task_id": task["task_id"], "outcome": index["outcome"], "fields": index.get("field_names", list(index["fields"])), "size_bytes": size,
             "sha256": selected["sha256"], "offset": start, "next_offset": next_offset}
    if start == 0 and len(data) == size:
        reply["result"] = json.loads(data)
    else:
        reply["base64"] = base64.b64encode(data).decode("ascii")
    return reply
