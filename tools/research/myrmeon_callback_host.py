"""Private JSONL host for a trusted, explicitly selected Python strategy.

Launch with Python -I -B -u. Only the bytes read from --source are compiled.
The callback shares this process's permissions and retains state until EOF.
"""
import argparse
import hashlib
import inspect
import json
import os
from pathlib import Path
import re
import sys
from types import ModuleType

# Isolated mode omits the script directory. Import only the adjacent SDK.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import myrmeon_strategy as sdk
sys.path.pop(0)

MAX_LINE = 16_384
KEY = re.compile(r"[A-Za-z0-9_-]{1,64}")


class Arguments(argparse.ArgumentParser):
    def error(self, message):
        raise ValueError("invalid host arguments")


def arguments():
    parser = Arguments(allow_abbrev=False, add_help=False)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--name", required=True)
    parser.add_argument("--version", type=int, required=True)
    parser.add_argument("--outputs", required=True)
    args = parser.parse_args()
    outputs = args.outputs.split(",")
    if (not KEY.fullmatch(args.name) or not 1 <= args.version < 2**63
            or not re.fullmatch(r"[0-9a-fA-F]{64}", args.sha256)
            or not 1 <= len(outputs) <= 32 or len(set(outputs)) != len(outputs)
            or not all(KEY.fullmatch(key) for key in outputs)):
        raise ValueError("invalid callback declaration")
    identity = dict(name=args.name, version=args.version, source_sha256=args.sha256.lower())
    return args.source, identity, set(outputs)


def load_callback(path, expected):
    if path.suffix.lower() != ".py" or not path.is_file():
        raise ValueError("expected Python source")
    source = path.read_bytes()
    if hashlib.sha256(source).hexdigest() != expected:
        raise ValueError("source digest mismatch")
    module = ModuleType("_myrmeon_callback")
    module.__file__ = str(path)
    sys.modules[module.__name__] = module
    exec(compile(source, module.__file__, "exec", dont_inherit=True), module.__dict__)
    callback = module.on_event
    if (not inspect.isfunction(callback) or callback.__globals__ is not module.__dict__
            or inspect.iscoroutinefunction(callback) or inspect.isasyncgenfunction(callback)
            or inspect.isgeneratorfunction(callback)):
        raise TypeError("expected a synchronous on_event function")
    return callback


def unique_object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate JSON key")
    return obj


def serve(reader, writer):
    path, identity, outputs = arguments()
    callback = None

    def dispatch(frame):
        nonlocal callback
        # _reply validates even the first request before running module code.
        if callback is None:
            callback = load_callback(path, identity["source_sha256"])
        return callback(frame)

    schema = None
    while line := reader.readline(MAX_LINE + 1):
        if len(line) > MAX_LINE or not line.endswith(b"\n"):
            raise ValueError("invalid request length")
        frame = json.loads(line.decode("utf-8"), object_pairs_hook=unique_object)
        if schema is not None and frame.get("schema") != schema:
            raise ValueError("strategy protocol changed")
        reply = sdk._reply(frame, identity, outputs, dispatch)
        schema = frame["schema"]
        data = json.dumps(reply, separators=(",", ":"), ensure_ascii=False, allow_nan=False).encode() + b"\n"
        if len(data) > MAX_LINE:
            raise ValueError("invalid response length")
        writer.write(data)
        writer.flush()


def main():
    # Keep the protocol on private descriptors. Even native library prints
    # should go to stderr, and input() must never consume the next request.
    with os.fdopen(os.dup(0), "rb") as reader, os.fdopen(os.dup(1), "wb") as writer:
        with open(os.devnull, "rb") as empty:
            os.dup2(empty.fileno(), 0)
        os.dup2(2, 1)
        sys.stdout = sys.stderr
        serve(reader, writer)


if __name__ == "__main__":
    try:
        main()
    except BaseException:
        # Never expose exception text, source lines, paths or frame values.
        try:
            os.write(2, b"MYRMEON_CALLBACK_FAILED\n")
        finally:
            os._exit(1)
