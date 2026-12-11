from __future__ import annotations

from hashlib import file_digest, sha256
import json
import os
from pathlib import Path, PurePosixPath
import subprocess
from tempfile import NamedTemporaryFile
from zipfile import ZipFile


MANIFEST = "PACKAGE-MANIFEST.json"
PATCH = "PATCH-MANIFEST.json"
PARENT_SKILL = "mcp/skills/myrmeon-parent/SKILL.md"
PARENT_ENTRY = "mcp/skills/myrmeon-parent-entry/SKILL.md"


def digest(path):
    with path.open("rb") as stream:
        return file_digest(stream, "sha256").hexdigest()


def file_index(manifest):
    if manifest.get("product") != "Myrmeon" or manifest.get("target") != "x86_64-pc-windows-msvc":
        raise ValueError("Expected a Myrmeon Windows x64 release manifest")
    if manifest.get("deployment_format") != "myrmeon-deployment/1":
        raise ValueError("Install this edition alongside a prior deployment, with a fresh configuration and database for connected lanes")
    files = {}
    seen = set()
    for row in manifest["files"]:
        name = row["path"]
        path = PurePosixPath(name)
        if not path.parts or path.is_absolute() or path.as_posix() != name or any(
            part == ".." or ":" in part or "\\" in part or part.endswith((".", " ")) for part in path.parts
        ) or name.casefold() in seen or name in (MANIFEST, PATCH):
            raise ValueError(f"Unsafe release path {name!r}")
        seen.add(name.casefold())
        files[name] = row
    return files


def installed_path(program, name):
    path = program / name
    if path.resolve() != path or not path.is_relative_to(program):
        raise ValueError(f"Release member traverses a link: {name}")
    return path


def replace_file(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    with NamedTemporaryFile(dir=path.parent, delete=False) as stream:
        name = Path(stream.name)
    try:
        with name.open("wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(name, path)
    finally:
        name.unlink(missing_ok=True)


def affected_processes(program, paths):
    if os.name != "nt" or not paths:
        return []
    query = ("$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.Encoding]::UTF8; "
             "Get-CimInstance Win32_Process | "
             "Select-Object ProcessId,ExecutablePath,CommandLine | ConvertTo-Json -Compress")
    powershell = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    result = subprocess.run([powershell, "-NoProfile", "-NonInteractive", "-Command", query],
                            creationflags=subprocess.CREATE_NO_WINDOW, capture_output=True,
                            timeout=15, check=True)
    data = json.loads(result.stdout)
    if isinstance(data, dict):
        data = [data]
    binaries = {str(program / name).casefold() for name in paths if name.startswith("bin/")}
    groups = set()
    for name in paths:
        main = name.partition("/")[0]
        if main in ("src", "mcp"):
            groups.update(("src", "mcp"))
        elif main == "ui":
            groups.add("ui")
        elif main == "scripts":
            groups.add("scripts")
    prefixes = tuple(str(program / group).casefold() + "\\" for group in groups)
    normalized_program = str(program).casefold() + "\\"
    active = []
    for row in data:
        path = (row.get("ExecutablePath") or "").casefold()
        command = (row.get("CommandLine") or "").casefold().replace("/", "\\")
        if row["ProcessId"] == os.getpid():
            continue
        if path in binaries or (path.endswith(("\\python.exe", "\\pythonw.exe", "\\pwsh.exe", "\\powershell.exe"))
                                and (any(prefix in command for prefix in prefixes)
                                     or ("scripts" in groups and normalized_program in command
                                         and "backtest-service" in command))):
            active.append({"pid": row["ProcessId"], "program": row["ExecutablePath"]})
    return active


def upgrade(args):
    from tempfile import gettempdir
    import sys

    program = args.program.resolve(strict=True)
    sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "mcp"))
    from myrmeon_mcp_ledger import file_lock

    key = sha256(str(program).casefold().encode("utf-8")).hexdigest()
    with file_lock(Path(gettempdir()) / f"myrmeon-upgrade-{key}.lock"):
        return apply_package(args, program)


def apply_package(args, program):
    manifest_path = installed_path(program, MANIFEST)
    baseline_bytes = manifest_path.read_bytes()
    baseline_manifest = json.loads(baseline_bytes)
    baseline = file_index(baseline_manifest)
    if args.sha256 is not None and digest(args.package) != args.sha256.lower():
        raise ValueError("Package checksum does not match the published SHA-256")
    with ZipFile(args.package) as package:
        members = package.namelist()
        if len(members) != len({name.casefold() for name in members}):
            raise ValueError("Package contains duplicate paths")
        target_bytes = package.read(MANIFEST)
        target_manifest = json.loads(target_bytes)
        target = file_index(target_manifest)
        changed = sorted(name for name in target if target[name] != baseline.get(name))
        removed = sorted(set(baseline) - set(target))
        if PATCH in members:
            delta = json.loads(package.read(PATCH))
            if set(members) != {MANIFEST, PATCH, *delta["changed"]} or delta["schema"] != "myrmeon-windows-patch/1":
                raise ValueError("Invalid Windows patch manifest")
            if baseline_bytes != target_bytes and (delta["base_manifest_sha256"] != sha256(baseline_bytes).hexdigest()
                                                   or delta["changed"] != changed or delta["removed"] != removed):
                raise ValueError("The patch is for a different installed release")
        elif set(members) != {*target, MANIFEST}:
            raise ValueError("The release ZIP differs from its target manifest")
        for name in changed:
            row = target[name]
            with package.open(name) as stream:
                if package.getinfo(name).file_size != row["size"] or file_digest(stream, "sha256").hexdigest() != row["sha256"]:
                    raise ValueError(f"Package member checksum mismatch: {name}")
        report = {"from": baseline_manifest["source_commit"], "to": target_manifest["source_commit"],
                  "changed": changed, "removed": removed, "preserved": [], "applied": [], "deferred": []}
        pending = []
        for name in (*changed, *removed):
            path = installed_path(program, name)
            actual = digest(path) if path.is_file() else None
            before = baseline.get(name, {}).get("sha256")
            after = target.get(name, {}).get("sha256")
            if actual == after and (path.is_file() or not path.exists()):
                continue
            if actual != before or (path.exists() and not path.is_file()):
                report["preserved"].append(name)
                continue
            pending.append(name)
        docs = {name for name in pending if name.lower().endswith(".md")}
        runtime = set(pending) - docs
        report["affected_processes"] = affected_processes(program, runtime)
        if report["affected_processes"] or any(not name.lower().endswith(".md") for name in report["preserved"]):
            report["deferred"] = sorted(runtime)
        if not args.apply:
            return report
        for name in pending:
            if name in report["deferred"]:
                continue
            path = installed_path(program, name)
            before = baseline.get(name, {}).get("sha256")
            if (digest(path) if path.is_file() else None) != before or (path.exists() and not path.is_file()):
                report["preserved"].append(name)
                continue
            try:
                if name in removed:
                    path.unlink()
                else:
                    replace_file(path, package.read(name))
            except PermissionError:
                report["deferred"].append(name)
                continue
            report["applied"].append(name)
        if not report["deferred"] and not report["preserved"] and baseline_bytes != target_bytes:
            if manifest_path.read_bytes() != baseline_bytes:
                raise ValueError("The installed release changed during the upgrade")
            replace_file(manifest_path, target_bytes)
            report["applied"].append(MANIFEST)
        entry = PARENT_ENTRY if PARENT_ENTRY in target else PARENT_SKILL
        if args.parent_skill and entry in target:
            skill = args.parent_skill.resolve()
            before = baseline.get(PARENT_ENTRY, baseline.get(PARENT_SKILL, {})).get("sha256")
            after = target[entry]["sha256"]
            actual = digest(skill) if skill.is_file() else None
            if actual != after:
                if actual != before and (actual is not None or skill.exists()):
                    report["preserved"].append(str(skill))
                elif not skill.exists() or skill.is_file():
                    data = installed_path(program, entry).read_bytes()
                    if sha256(data).hexdigest() == after:
                        replace_file(skill, data)
                        report["applied"].append(str(skill))
        return report
