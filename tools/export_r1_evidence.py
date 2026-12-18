"""Assemble the honest R1 evidence bundle from real W4 runs and real Rust tests.

Never invents an observation: a case is only marked complete when every field in
the authoritative `checks/cases.json` expect block is present in observed values
extracted from executed artifacts and compares equal.  Partial cases keep their
proof and list every uncovered field; blocked/not-run cases are reported without
proof. Both observations files include partial and blocked rows for review.
"""
import argparse
import json
import re
import shutil
import subprocess
import sys
from datetime import datetime, timezone
from decimal import Decimal
from hashlib import sha256
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
DEFAULT_CASES = ROOT / "checks" / "cases.json"
DEFAULT_COMPARE = DEFAULT_CASES.with_name("compare.py")


def sha256_file(path):
    h = sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def load(path):
    return json.loads(Path(path).read_text(encoding="utf-8-sig"))


def read_text_any(path):
    """PowerShell redirection produced UTF-16LE logs; Python artifacts are UTF-8."""
    data = Path(path).read_bytes()
    if data.startswith(b"\xff\xfe") or data.startswith(b"\xfe\xff"):
        return data.decode("utf-16")
    if data.startswith(b"\xef\xbb\xbf"):
        return data.decode("utf-8-sig")
    return data.decode("utf-8", errors="replace")


def equal(expected, actual):
    """Same equality rule as checks/compare.py."""
    if type(expected) != type(actual):
        return False
    if type(expected) is str and re.fullmatch(r"[0-9]+(?:[.][0-9]+)?", expected):
        return bool(re.fullmatch(r"[0-9]+(?:[.][0-9]{1,8})?", actual)) and Decimal(expected) == Decimal(actual)
    return expected == actual


def wsl_git(repo, *args):
    """Use native Git or a mounted Windows drive via WSL. No shell strings."""
    if shutil.which("git"):
        command = ["git", "-C", str(repo), *args]
    else:
        posix = subprocess.check_output(["wsl.exe", "-e", "wslpath", "-a", str(repo)],
                                        timeout=30).decode().strip()
        command = ["wsl.exe", "-e", "git", "-C", posix, *args]
    return subprocess.check_output(command, timeout=120)


def git_metadata(repo, override_commit=None, diff_file=None, diff_base=None):
    meta = dict(repo=str(repo), head=override_commit, diff_sha256=None, changed_files=[],
                untracked=[], dirty=None, status_porcelain_sha256=None, diff_stat_sha256=None)
    if diff_file is not None:
        meta["diff_sha256"] = sha256_file(diff_file)
        meta["diff_file"] = str(diff_file)
        meta["head"] = override_commit
        if diff_base and override_commit:
            try:
                names = wsl_git(repo, "diff", "--name-only", diff_base, override_commit).decode().split()
                stat = wsl_git(repo, "diff", "--stat", diff_base, override_commit).decode(errors="replace")
                meta.update(changed_files=names, diff_base=diff_base, dirty=False,
                            diff_stat_sha256=sha256(stat.encode()).hexdigest())
            except Exception as error:
                meta["git_error"] = str(error)
        return meta
    try:
        head = wsl_git(repo, "rev-parse", "HEAD").decode().strip()
        status = wsl_git(repo, "status", "--porcelain").decode()
        diff = wsl_git(repo, "diff", "--binary", "HEAD")
        diff_stat = wsl_git(repo, "diff", "--stat", "HEAD").decode(errors="replace")
        meta.update(head=override_commit or head, dirty=bool(status.strip()),
                    diff_sha256=sha256(diff).hexdigest(),
                    status_porcelain_sha256=sha256(status.encode()).hexdigest(),
                    diff_stat_sha256=sha256(diff_stat.encode()).hexdigest(),
                    changed_files=[line[3:] for line in status.splitlines() if line and not line.startswith("??")],
                    untracked=[line[3:] for line in status.splitlines() if line.startswith("??")])
    except Exception as error:  # read-only; record why a field is absent instead of guessing
        meta["git_error"] = str(error)
        meta["head"] = override_commit
    return meta


def collect_evidence(out, evidence_dirs, bins_dir=None):
    cases = {}
    out_raw = out / "raw"
    out_proof = out / "proof"
    out_raw.mkdir(parents=True, exist_ok=True)
    out_proof.mkdir(parents=True, exist_ok=True)
    for directory in evidence_dirs:
        directory = Path(directory).resolve()
        partial = directory / "observations.partial.json"
        if not partial.exists():
            continue
        for row in load(partial):
            case = row["id"]
            if case in cases or case not in ("A1", "A2", "B1", "B2", "B3", "C1", "C2", "C3", "C4"):
                raise ValueError("unknown or repeated case in evidence")
            proof = directory / row["proof"]
            target = out_proof / (case + ".json")
            shutil.copyfile(proof, target)
            digest = sha256_file(target)
            if digest != row["proof_sha256"]:
                raise ValueError("proof hash changed during copy: " + case)
            src_raw = directory / "raw" / case
            if src_raw.is_dir():
                target_raw = out_raw / case
                target_raw.mkdir(parents=True, exist_ok=True)
                for item in src_raw.iterdir():
                    if item.is_file():
                        shutil.copyfile(item, target_raw / item.name)
            payload = load(target)
            if payload.get("id") != case or payload.get("environment") != "isolated":
                raise ValueError("proof identity or environment mismatch: " + case)
            if case in {"A2", "B1", "B2", "B3"}:
                # Only the real harness format may supersede a partial unit record.
                binaries = {p.name:sha256_file(p) for p in Path(bins_dir).glob("myrmeon-*.exe")} if bins_dir else {}
                artifacts = payload.get("raw_artifacts")
                if (payload.get("schema") != "myrmeon-r1-proof/1"
                        or payload.get("scope") not in (None, "system")
                        or "myrmeon-trading-service.exe" not in binaries
                        or payload.get("bins") != binaries or not artifacts):
                    raise ValueError("missing system provenance or candidate mismatch: " + case)
                seen = set()
                for item in artifacts:
                    key = item["path"]
                    path = (out / key).resolve()
                    if (key in seen or path.parent != (out_raw / case).resolve()
                            or not path.is_file() or path.stat().st_size != item["bytes"]
                            or sha256_file(path) != item["sha256"]):
                        raise ValueError("raw artifact mismatch: " + case)
                    seen.add(key)
                required = {"raw/" + case + "/" + n for n in
                            ("peer.jsonl", "journal-events.json", "service-status.json")}
                if not required <= seen:
                    raise ValueError("missing peer/journal/service evidence: " + case)
            cases[case] = dict(scope="system",
                id=case, proof="proof/" + case + ".json", proof_sha256=digest,
                observed=payload["observed"], unverified=payload.get("headless_unverified_fields", []),
                extraction=payload.get("extraction", {}), notes=payload.get("notes", []),
                evidence_kind="headless isolated W4 acceptance run",
                evidence_dir=str(directory))
    return cases


def build_partial_proofs(out, cases, cargo_log, bins_dir, manifest_sha):
    """Turn the real W2 account_watch R1_OBSERVED lines into clearly partial B proofs."""
    log = Path(cargo_log).resolve()
    text = read_text_any(log)
    output = []
    for line in text.splitlines():
        match = re.search(r"R1_OBSERVED\s+(\{.*\})\s*$", line)
        if match:
            try:
                output.append(json.loads(match.group(1)))
            except json.JSONDecodeError:
                pass
    tests = {}
    for line in text.splitlines():
        match = re.match(r"test (account_watch::tests::\S+) \.\.\. ok", line)
        if match:
            tests[match.group(1)] = "ok"
    result_line = next((line.strip() for line in text.splitlines() if line.startswith("test result:")), None)
    raw_b = out / "raw" / "B"
    raw_b.mkdir(parents=True, exist_ok=True)
    log_copy = raw_b / "cargo-b-tests.log"
    shutil.copyfile(log, log_copy)
    if "test result: ok." not in (result_line or "") or "test result: FAILED" in text:
        raise ValueError("B unit test run incomplete or failed")
    if sorted(row.get("id", "") for row in output) != ["B1", "B2", "B3"]:
        raise ValueError("expected one observation for each of B1/B2/B3")
    for row in output:
        case = row.get("id")
        if case in cases and cases[case].get("scope") != "system":
            raise ValueError("ambiguous duplicate evidence for " + case)
        # A map carried between two pure projections is not a restart.
        if case == "B1" and "shortage_after_restart" in row:
            row["shortage_after_refresh"] = row.pop("shortage_after_restart")
        measured = {key: value for key, value in row.items() if key != "id"}
        proof = dict(
            schema="myrmeon-r1-proof-partial/1", id=case, environment="isolated",
            scope="unit-only", observed=measured,
            evidence_kind="real Rust account_watch::tests (pure ResourceView arithmetic, NOT a real-Core end-to-end harness)",
            observed_partial=row, test_result=result_line,
            tests={name: state for name, state in tests.items() if name.startswith("account_watch::tests::" + case.lower())},
            cargo_command=r"cargo test --release --locked -p myrmeon-runtime --features capital-controlled-fixtures,polymarket-native,interval --lib account_watch::tests -- --nocapture",
            cargo_log=dict(path="raw/B/cargo-b-tests.log", sha256=sha256_file(log_copy)),
            notes=["Do NOT treat these as full B1-B3 acceptance: the pure ResourceView tests do not "
                   "exercise a real Core ledger/gateway/strategy worker, so system-level expected fields "
                   "are absent and are listed as uncovered."])
        if case in cases:
            # Preserve both sources. Do not fill gaps in system evidence with unit results.
            extra = out / "proof" / "unit" / (case + ".json")
            extra.parent.mkdir(parents=True, exist_ok=True)
            extra.write_text(json.dumps(proof, indent=1, sort_keys=True), encoding="utf-8")
            cases[case].setdefault("notes",[]).append("Unit-only diagnostic: proof/unit/" + case + ".json")
            continue
        target = out / "proof" / (case + ".json")
        target.write_text(json.dumps(proof, indent=1, sort_keys=True), encoding="utf-8")
        cases[case] = dict(scope="unit-only",id=case, proof="proof/" + case + ".json", proof_sha256=sha256_file(target),
                           observed=measured, unverified=[], extraction={}, notes=proof["notes"],
                           evidence_kind="partial: W2 pure ResourceView Rust tests (real execution, subset only)",
                           evidence_dir=str(log.parent))
    return cases


def add_a2_blocked(out, cases, suite):
    """An honest blocked-case proof: records measured A1 bounds, never expected values as observed."""
    a2 = next((row for row in suite if row["id"] == "A2"), None)
    if a2 is None or "A2" in cases:
        return cases
    relates = None
    raw_a1 = out / "raw" / "A1" / "a2-blocked-A1.json"
    if raw_a1.is_file():
        relates = dict(path="raw/A1/a2-blocked-A1.json", sha256=sha256_file(raw_a1),
                       content=load(raw_a1))
    proof = dict(
        schema="myrmeon-r1-proof-blocked/1", id="A2", environment="isolated",
        state="blocked", observed={}, uncovered_fields=sorted(a2["expect"]),
        reason="A2 not executed. A fixed personal allocation is not an independent strategy budget.",
        related_evidence=relates,
        notes=["Inspect related_evidence when present. The standalone fixed-budget control is separate."])
    target = out / "proof" / "A2.json"
    target.write_text(json.dumps(proof, indent=1, sort_keys=True), encoding="utf-8")
    cases["A2"] = dict(id="A2", proof="proof/A2.json", proof_sha256=sha256_file(target), observed={},
                       unverified=sorted(a2["expect"]), extraction={}, notes=proof["notes"],
                       evidence_kind="blocked assessment (A2 scenario not executed)")
    return cases


def evaluate(cases, suite):
    expects = {row["id"]: row["expect"] for row in suite}
    coverage = {}
    for case in expects:
        expected = expects[case]
        entry = coverage.setdefault(case, dict(status="not_covered", expected_fields=sorted(expected),
                                                covered_fields=[], uncovered_fields=sorted(expected),
                                                mismatched_fields={}, proof=None, notes=[]))
        if case not in cases:
            continue
        got = cases[case]
        observed = got["observed"]
        covered, uncovered, mismatched = [], [], {}
        for field, value in expected.items():
            if field not in observed:
                uncovered.append(field)
            elif equal(value, observed[field]):
                covered.append(field)
            else:
                mismatched[field] = dict(expected=value, observed=observed[field])
        entry.update(covered_fields=sorted(covered), uncovered_fields=sorted(uncovered),
                     mismatched_fields=mismatched, proof=got["proof"], notes=list(got.get("notes", [])),
                     unverified_headless_fields=sorted(got.get("unverified", [])),
                     evidence_kind=got.get("evidence_kind"))
        if (not uncovered and not mismatched and not got.get("unverified")
                and got.get("scope") != "unit-only"):
            entry["status"] = "complete_observed"
        elif covered:
            entry["status"] = "partial"
        else:
            entry["status"] = "observed_no_expected_fields"
    if "A2" in coverage and not cases.get("A2", {}).get("observed"):
        coverage["A2"]["status"] = "blocked"
        coverage["A2"]["notes"] = [
            "A2 not observed. Requires a separate strategy budget and authorized use of residual resources."]
    return coverage


def build_manifest(args, out, cases, evidence_dirs, suite):
    repo = Path(args.repo).resolve()
    bins = Path(args.bins).resolve()
    manifest = dict(
        schema="myrmeon-r1-build-manifest/1",
        recorded_utc=datetime.now(timezone.utc).isoformat(timespec="seconds"),
        candidate=git_metadata(repo, args.git_commit,
                               Path(args.diff_file).resolve() if args.diff_file else None,
                               args.diff_base),
        build=dict(profile="release", features="capital-controlled-fixtures,polymarket-native,interval",
                   command=args.build_command, cargo_log=None),
        binaries={path.name: dict(sha256=sha256_file(path), bytes=path.stat().st_size)
                  for path in sorted(bins.glob("myrmeon-*.exe"))},
        candidate_bins=str(bins),
        test_drivers={},
        candidate_source={},
        desktop_bridge={},
        acceptance=dict(runner="tools/check_r1_acceptance.py",
                        cases_requested=sorted(cases), evidence_dirs=[str(Path(d).resolve()) for d in evidence_dirs],
                        logs={}),
        checks=dict(cases_sha256=sha256_file(args.cases), compare_sha256=sha256_file(args.compare)),
    )
    if args.desktop_app:
        app = Path(args.desktop_app).resolve()
        manifest["desktop_app"] = dict(
            path=str(app), sha256=sha256_file(app) if app.is_file() else None,
            bytes=app.stat().st_size if app.is_file() else None,
            note=args.desktop_app_note or "")
    for group, rels in (
        ("test_drivers", ["tools/check_r1_acceptance.py", "tools/check_owner_claims.py",
                          "tools/polymarket_native_peer.py", "tools/export_r1_evidence.py",
                          "tests/check_r1_tooling.py", "tests/personal_account_projection.py"]),
        ("candidate_source", ["native/myrmeon-runtime/src/recovery.rs",
                              "native/myrmeon-runtime/src/polymarket/transport.rs",
                              "native/myrmeon-runtime/src/service.rs",
                              "native/myrmeon-runtime/src/service/personal.rs",
                              "native/myrmeon-runtime/src/service/personal_market.rs",
                              "native/myrmeon-runtime/src/account_watch.rs",
                              "native/myrmeon-runtime/src/pm_external.rs",
                              "native/myrmeon-runtime/src/current_resources/mod.rs",
                              "native/myrmeon-runtime/src/current_resources/capacity.rs",
                              "native/myrmeon-runtime/src/current_resources/inventory.rs",
                              "native/myrmeon-runtime/src/service/protection.rs",
                              "native/myrmeon-runtime/src/supervisor.rs",
                              "native/myrmeon-core/src/personal_request.rs",
                              "desktop/bridge/operator_live.py",
                              "release/runtime/Myrmeon.py"]),
        ("desktop_bridge", ["desktop/src/api.ts", "desktop/src/personalAccounts.ts",
                            "desktop/src/pages/lane/OrderActivity.tsx",
                            "desktop/src/pages/lane/ManualLive.tsx",
                            "desktop/src/pages/Settings.tsx"])):
        for rel in rels:
            path = repo / rel
            if path.is_file():
                manifest[group][rel] = sha256_file(path)
            else:
                manifest[group][rel] = None
    if args.build_log:
        log = Path(args.build_log).resolve()
        if log.is_file():
            manifest["build"]["cargo_log"] = dict(path=str(log), sha256=sha256_file(log),
                                                  bytes=log.stat().st_size)
    if args.cargo_tests_log:
        log = Path(args.cargo_tests_log).resolve()
        if log.is_file():
            manifest["acceptance"]["logs"]["cargo-b-tests"] = dict(path=str(log), sha256=sha256_file(log))
    for log in args.acceptance_log or []:
        path = Path(log).resolve()
        if path.is_file():
            manifest["acceptance"]["logs"][path.name] = dict(path=str(path), sha256=sha256_file(path),
                                                             bytes=path.stat().st_size)
    return manifest


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--bins", required=True, type=Path)
    parser.add_argument("--repo", default=str(ROOT), type=Path)
    parser.add_argument("--cases", default=str(DEFAULT_CASES), type=Path)
    parser.add_argument("--compare", default=str(DEFAULT_COMPARE), type=Path)
    parser.add_argument("--evidence-dir", action="append", default=[], type=Path)
    parser.add_argument("--b-cargo-log", type=Path)
    parser.add_argument("--build-log", type=Path)
    parser.add_argument("--cargo-tests-log", type=Path)
    parser.add_argument("--acceptance-log", action="append", default=[])
    parser.add_argument("--build-command", default="cargo build --release --locked -p myrmeon-runtime "
                                                    "--features capital-controlled-fixtures,polymarket-native,interval "
                                                    "--bins")
    parser.add_argument("--git-commit")
    parser.add_argument("--diff-file")
    parser.add_argument("--diff-base")
    parser.add_argument("--desktop-app", type=Path)
    parser.add_argument("--desktop-app-note", default="")
    args = parser.parse_args(argv)
    out = args.out.resolve()
    if out.exists():
        raise SystemExit(f"--out must be a fresh directory: {out}")
    out.mkdir(parents=True)
    suite = load(args.cases)
    cases = collect_evidence(out, args.evidence_dir, args.bins)
    if args.b_cargo_log:
        cases = build_partial_proofs(out, cases, args.b_cargo_log, args.bins, None)
    cases = add_a2_blocked(out, cases, suite)
    coverage = evaluate(cases, suite)
    manifest = build_manifest(args, out, cases, args.evidence_dir, suite)
    manifest_path = out / "build-manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=1, sort_keys=True), encoding="utf-8")
    manifest_sha = sha256_file(manifest_path)
    # 9 rows, each ID exactly once: observed contains ONLY genuinely measured fields.
    # state/unverified_fields/uncovered_fields record exactly what was not verified.
    rows = []
    for case in [row["id"] for row in suite]:
        if case not in cases:
            continue
        got = cases[case]
        cov = coverage[case]
        unverified = sorted(set(got.get("unverified", [])) | set(cov["uncovered_fields"]))
        row = dict(id=case, environment="isolated", build_sha256=manifest_sha,
                   proof=got["proof"], proof_sha256=got["proof_sha256"], observed=got["observed"],
                   state=cov["status"], uncovered_fields=cov["uncovered_fields"],
                   mismatched_fields=cov["mismatched_fields"], unverified_fields=unverified,
                   evidence_kind=got.get("evidence_kind"))
        if got.get("scope"):
            row["scope"] = got["scope"]
        if cov["status"] != "complete_observed":
            row["partial"] = True
        rows.append(row)
    (out / "observations.json").write_text(json.dumps(rows, indent=1, sort_keys=True), encoding="utf-8")
    (out / "observations.all.json").write_text(json.dumps(rows, indent=1, sort_keys=True), encoding="utf-8")
    complete = [row for row in rows if row["state"] == "complete_observed"]
    coverage_doc = dict(schema="myrmeon-r1-acceptance-coverage/1", build_sha256=manifest_sha,
                        complete_ids=[row["id"] for row in complete],
                        partially_observed_ids=[row["id"] for row in rows
                                                if row["state"] in ("partial", "observed_no_expected_fields")],
                        blocked_ids=[case for case, value in coverage.items() if value["status"] == "blocked"],
                        not_covered_ids=[case for case, value in coverage.items()
                                         if value["status"] == "not_covered"],
                        cases=coverage)
    (out / "coverage.json").write_text(json.dumps(coverage_doc, indent=1, sort_keys=True), encoding="utf-8")
    compare_output = ""
    compare_rc = None
    if Path(args.compare).is_file():
        proc = subprocess.run([sys.executable, str(args.compare), str(out / "observations.json")],
                              capture_output=True, text=True, timeout=120)
        compare_rc = proc.returncode
        compare_output = proc.stdout + proc.stderr
        (out / "compare-output.txt").write_text(compare_output, encoding="utf-8")
    lines = ["# R1 honest coverage matrix", "",
             f"- build manifest sha256: `{manifest_sha}`",
             f"- complete (all expects observed): {', '.join(r['id'] for r in complete) or '(none)'}",
             f"- partial: {', '.join(r['id'] for r in rows if r['state'] in ('partial', 'observed_no_expected_fields')) or '(none)'}",
             "- unit-only: " + (", ".join(r["id"] for r in rows if r.get("scope") == "unit-only") or "(none)"),
             f"- blocked: {', '.join(coverage_doc['blocked_ids']) or '(none)'}",
             f"- not covered: {', '.join(coverage_doc['not_covered_ids']) or '(none)'}", "",
             "| ID | status | covered | uncovered | mismatched | proof |", "|---|---|---|---|---|---|"]
    for case in [row["id"] for row in suite]:
        cov = coverage[case]
        lines.append("| " + " | ".join([
            case, cov["status"], ", ".join(cov["covered_fields"]) or "-",
            ", ".join(cov["uncovered_fields"]) or "-",
            ", ".join(f"{k}: expected {v['expected']} got {v['observed']}" for k, v in cov["mismatched_fields"].items()) or "-",
            f"`{cov['proof']}`" if cov.get("proof") else "-"]) + " |")
    lines += ["", "## Notes", ""]
    for case in [row["id"] for row in suite]:
        for note in coverage[case]["notes"]:
            lines.append(f"- {case}: {note}")
    lines += ["", "## compare.py output (authoritative; expected FAIL on incomplete rows)", "", "```",
              compare_output.strip(), "```", ""]
    (out / "uncovered.md").write_text("\n".join(lines), encoding="utf-8")
    print(json.dumps(dict(out=str(out), build_sha256=manifest_sha,
                          complete=[r["id"] for r in complete],
                          partial=[r["id"] for r in rows
                                   if r["state"] in ("partial", "observed_no_expected_fields")],
                          blocked=coverage_doc["blocked_ids"], compare_rc=compare_rc), sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
