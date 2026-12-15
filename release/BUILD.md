# Build the Myrmeon Windows x64 distribution

Use Windows x64 with the Rust toolchain pinned by `native/rust-toolchain.toml` (1.100.1),
matching MSVC Build Tools with the Windows SDK, Git, CPython 3.12 x64, and Node with pnpm
(versions pinned by `desktop/package.json`; `pnpm@10.34.9`). [Runtime requirements](../REQUIREMENTS.md)

## 1. Build the native runtime

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools\build_release.ps1 -CandleCpu -PolymarketNative
```

Run `python tools/check_product_version.py` with Python 3.12 on PATH to check the native, desktop, MCP and package identity. Start with the workspace version in `native/Cargo.toml`. Update the product manifests, their lock entries, the MCP identity and desktop bridge together. The build and packaging scripts enforce that check. Bump the patch number for fixes and the minor number for new compatible features. A GitHub repository row shows the last commit that modified that file.

The Windows build includes `interval` and uses the pinned `candle` and `polymarket-native` features. This builds the Rust workspace and its discovery examples into `native/target/release`, writes the pinned-toolchain
build record, SBOM and source-tree digests under `evidence/release/build/`, and records the
candidate-source digest over `native/ mcp/ src/ tools/ docs/ ui/ configs/ datasets/`
(generated `evidence/`, build and VCS directories are excluded by design).
Use `-SkipBuild` only to re-derive identity from already-built artifacts.

## 2. Build the desktop workbench

Release builds must go through `desktop/build-release.ps1`. The wrapper applies the pipeline's
mandatory compile-time path remap (the same remap vector as `tools/build_release.ps1`, via
`tools/privacy_guard.ps1`), rejects source maps in the Vite bundle, scans the bundle and the compiled
EXE for build-machine paths/secrets, and writes `evidence/release/build/desktop-build-record.json`.

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File desktop\build-release.ps1
# -SkipInstall to reuse an existing node_modules
```

Tauri 2 does not rename the binary to `productName` and this project does not set
`mainBinaryName`, so `pnpm tauri build --no-bundle` emits
`desktop/src-tauri/target/release/app.exe` (or `<CARGO_TARGET_DIR>\release\app.exe`). Packaging
renames it to `desktop/Myrmeon.exe` inside the ZIP. `desktop/src-tauri/target` and
`desktop/dist` are generated and are not committed.

## 3. Collect the third-party licence bundle

```powershell
python tools\collect_third_party_licenses.py --root . --out third-party
```

The reviewed inventory `release/third-party-manifest.json` determines which components are
actually redistributed. The command copies upstream licence/NOTICE files from the local
Cargo registry and `desktop/node_modules`, adds the canonical SPDX texts for crates that
ship none, writes `third-party/LICENSES-INDEX.json`, and exits non-zero if any licence text
is missing. `--check` re-verifies an existing bundle offline. Packaging requires this
directory and re-verifies every recorded hash.

## 4. Package and smoke-test the unified release

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools\package_release.ps1 `
  -DesktopExe desktop\src-tauri\target\release\app.exe
```

Omit `-Version` to use `candidate_version` from the native build record.
Use one product version for the Git tag `v<version>`, Windows ZIP `Myrmeon-<version>-windows-x86_64.zip` and corresponding `.zip.sha256`. Keep method revisions and historical performance measurements separately identified.
The command stages the allowlisted runtime files (`release/runtime-files.txt`), package
documentation, config templates, SQL schema and SBOM into `mcp/build/package`, verifies the
8 native binaries against the build record, ships `LICENSE` and `THIRD-PARTY-NOTICES.md`,
writes the ZIP plus `SHA256SUMS`, extracts it into a clean scratch directory and runs the
packaged `scripts/smoke.ps1`. The ZIP and the JSON checks are written to
`evidence/release/` (`dist/`, `smoke/`, identity records); that directory is generated
release evidence and is not committed to the public source tree.

## 5. Tests

```powershell
cargo test --workspace --manifest-path native\Cargo.toml
python -m unittest discover -s mcp\tests -p "test_*.py" -v
python -m unittest discover -s ui\tests -p "test_*.py" -v
python -m unittest discover -s desktop\bridge\tests -p "test_*.py" -v
```

`cargo test` needs the committed fixtures in `configs/`, `datasets/`,
`evidence/mc/oracle/`, `evidence/mc-replay/` and `evidence/crypto/`; they are synthetic
test inputs with no account, credential or trading data. PostgreSQL-dependent tests skip
with a note when no disposable loopback database is reachable.

Controlled source fixtures include their declared test certificates and synthesized market data. The public `native/myrmeon-runtime/tests/binance_fixture/localhost-test-key.pem` is a disposable fixture for the loopback peer certificate `localhost.pem`, pinned by the tests through their fixture trust anchors. Use these files only for local tests. The Windows user ZIP ships neither file.

To check the test fixture after a source checkout with the pinned MSVC/Rust prerequisites, run these loopback tests:

```powershell
cargo test --manifest-path native/Cargo.toml --locked -p myrmeon-runtime --features polymarket-native --lib spot_market_buy_by_quote_amount_uses_signed_gross_and_real_base_units
cargo test --manifest-path native/Cargo.toml --locked -p myrmeon-runtime --features polymarket-native --lib native_peer_observes_exact_http_body_and_l2_or_zero_http_after_stop
```
