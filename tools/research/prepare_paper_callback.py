"""Stage one trusted callback for a research-only Paper worker without executing it."""
import argparse
import hashlib
import json
from pathlib import Path
import sys


def prepare(root, source, *, language="PYTHON"):
    root = Path(root).absolute()
    if language not in ("PYTHON", "RUST_PROCESS"):
        raise ValueError("unknown external strategy type")
    rust = language == "RUST_PROCESS"
    if Path(source).stat().st_size > (64 if rust else 4) * 1024 * 1024:
        raise ValueError("strategy file too large")
    data = Path(source).read_bytes()
    if not data or (rust and not data.startswith((b"MZ", b"\x7fELF"))):
        raise ValueError("expected a compiled strategy executable or Python source")
    digest = hashlib.sha256(data).hexdigest()
    root.mkdir(parents=True, exist_ok=True)
    if (root / "operator-profile.json").exists():
        raise ValueError("Use a separate Paper workspace")
    profile = json.dumps({"python": sys.executable}, sort_keys=True).encode()
    sdk = Path(__file__).resolve().parent
    files = {"python-profile.json": profile, "strategies/" + digest + (".exe" if rust else ".py"): data}
    for name in ("myrmeon_callback_host.py", "myrmeon_strategy.py"):
        files["program/tools/research/" + name] = (sdk / name).read_bytes()
    for name, content in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        if path.resolve() != path:
            raise ValueError("A Paper callback path was redirected")
        try:
            with path.open("xb") as stream:
                stream.write(content)
        except FileExistsError:
            if path.read_bytes() != content:
                raise ValueError("Existing Paper runtime differs. Select a fresh callback root.")
        if rust and path.suffix == ".exe" and sys.platform != "win32":
            path.chmod(0o700)
    return {"MYRMEON_PAPER_CALLBACK_ROOT": str(root), "source_sha256": digest}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("source", type=Path)
    parser.add_argument("--language", choices=["PYTHON", "RUST_PROCESS"], default="PYTHON")
    args = parser.parse_args()
    print(json.dumps(prepare(args.root, args.source, language=args.language)))
