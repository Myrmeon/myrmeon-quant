#!/usr/bin/env python3
"""Verify and install an extracted Linux Myrmeon release for the current user."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


PACKAGE = Path(__file__).resolve().parents[1]
VERSION = re.compile(r"[0-9]+(?:[.][0-9]+){2}(?:-[A-Za-z0-9.-]+)?")


def digest(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def verify(package: Path, version: str) -> None:
    root = package.resolve()
    manifest = json.loads((root / "RELEASE-MANIFEST.json").read_text())
    if manifest.get("schema") != "myrmeon-local-release/1" or manifest.get("version") != version:
        raise ValueError("Myrmeon release manifest does not match the requested version")
    files = list(root.rglob("*"))
    if any(path.is_symlink() for path in files):
        raise ValueError("Myrmeon release contains a symbolic link")
    actual = {path.relative_to(root).as_posix() for path in files if path.is_file()} - {"SHA256SUMS"}
    listed = set()
    for line in (root / "SHA256SUMS").read_text().splitlines():
        expected, relative = line.split("  ", 1)
        if relative not in actual or relative in listed or digest(root / relative) != expected:
            raise ValueError(f"Release checksum verification failed for {relative}")
        listed.add(relative)
    if actual != listed:
        raise ValueError("Myrmeon release contains files absent from SHA256SUMS")


def entry(versions: Path, version: str) -> Path:
    if not VERSION.fullmatch(version):
        raise ValueError("Invalid release version")
    result = versions / version
    if result.is_symlink() or result.resolve() != versions / version:
        raise ValueError("Invalid release version path")
    return result


def activate(prefix: Path, target: Path) -> None:
    with tempfile.TemporaryDirectory(dir=prefix) as directory:
        pointer = Path(directory) / "current"
        pointer.symlink_to(Path("versions") / target.name, target_is_directory=True)
        pointer.replace(prefix / "current")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("install", "status", "activate", "uninstall"))
    base = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local" / "share")
    parser.add_argument("--prefix", type=Path, default=base / "myrmeon" / "installation")
    parser.add_argument("--version")
    args = parser.parse_args()
    prefix = args.prefix.expanduser().resolve()
    versions = prefix / "versions"
    current = prefix / "current"
    if args.action == "status":
        print(json.dumps({"prefix": str(prefix), "current": str(current.resolve()) if current.is_symlink() else None,
                          "versions": sorted(path.name for path in versions.iterdir()) if versions.is_dir() else []}))
        return
    if versions.is_symlink():
        parser.error("The versions directory must belong to the installation prefix")
    if args.action == "install":
        version = json.loads((PACKAGE / "RELEASE-MANIFEST.json").read_text())["version"]
        target = entry(versions, version)
        verify(PACKAGE, version)
        versions.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=versions) as directory:
            staged = Path(directory) / version
            shutil.copytree(PACKAGE, staged)
            verify(staged, version)
            subprocess.run([staged / "bin/myrmeon-control", "--version"], check=True)
            if target.exists():
                parser.error(f"Release {version} is already installed")
            staged.rename(target)
        activate(prefix, target)
        print(target)
        return
    if args.version is None:
        parser.error(f"{args.action} requires --version")
    target = entry(versions, args.version)
    verify(target, args.version)
    if args.action == "activate":
        activate(prefix, target)
    else:
        if current.is_symlink() and current.resolve() == target:
            current.unlink()
        shutil.rmtree(target)


if __name__ == "__main__":
    main()
