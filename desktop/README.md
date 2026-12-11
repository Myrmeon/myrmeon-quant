# Myrmeon Desktop (Tauri + React)

Private, local-first desktop workbench. It covers capture, reports, packaged/custom
Backtest submission, strategies and settings. It reads the same
Python/backed data as the Streamlit workbench over a private stdio bridge; it holds no
token, passphrase, grant, database password or account credential.

```
React + TypeScript (src/)
  -> typed Tauri commands (src-tauri/src/lib.rs)
    -> private stdio workbench-api/1 (bridge/workbench_bridge.py)
      -> existing ui/market_capture.py, ui/backtest_client.py, ui/candles.py
      -> existing --local-workbench MCP and native tooling
```

Closing the window stops only the bridge child. Native lanes, Backtest services,
Journal writers and Readers keep running independently.

## Requirements

- Windows x64 with WebView2
- Rust 1.100.1 (see `native/rust-toolchain.toml`) and the Visual Studio Build Tools
- Node + pnpm (versions pinned in `desktop/package.json`; `packageManager: pnpm@10.34.9`)
- CPython 3.12 with the dependencies in `mcp/requirements.lock.txt`

## Run

```powershell
$env:MYRMEON_DESKTOP_PYTHON = '<path to python.exe>'
$env:MYRMEON_UI_CAPTURE_ROOTS = '<path to native Raw directories>'   # optional
.\desktop\run-desktop.ps1                 # builds if needed, then opens the window
```

MCP-backed screens additionally use the same environment variables as the Streamlit
launcher (`MYRMEON_MCP_PRINCIPAL`, `..._STATE_DIR`, `..._GRANT_FILE`,
`..._RESEARCH_CATALOG`, `..._BACKTEST_PRESETS`, `..._CONTROL_CONFIG` and the binary
paths). Without a configured research principal the Capture screen still works and
Research reports a precise refusal instead of inventing data.

`MYRMEON_DESKTOP_BRIDGE` may override the bridge script path; the default resolves
`desktop/bridge/workbench_bridge.py` next to this project.

## Screens

| Screen | Data | Notes |
| --- | --- | --- |
| Market capture | native `myrmeon-market-capture/1` manifests via the existing reader | 4 s refresh, real counters, gaps/reconnects, verified-only history |
| Capture history | complete archive verification, candlesticks (1s/5s/15s/1m/5m) and record preview | candles aggregate the whole verified archive in the selected window, source-time UTC buckets and `available_at_ns` visibility |
| Research | `list_backtest_runs` + report fields and candles for a saved run | same task ID as the Streamlit workbench; partial/edge buckets shown |
| New backtest | packaged example or custom setup (upload ≤512 KiB, native strategy validation, SPOT target) | durable outbox; unknown effects are polled, never resubmitted; explicit refusal keeps its code |
| Strategies | natively validated versions with manifest digests | read-only; no install, activation or STOP |
| Settings | bridge schema/stage/methods and capture roots | never shows tokens, passphrases, DSNs or account data |

## Test

```powershell
python -m unittest discover -s desktop\bridge\tests -p "test_*.py" -v
```

## Build

Release builds go through the wrapper. It applies the same mandatory compile-time path remap as
`tools/build_release.ps1` (via `tools/privacy_guard.ps1`), rejects source maps in the Vite bundle,
scans the bundle and the compiled EXE for build-machine paths/secrets, and writes a portable
desktop build record.

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File desktop\build-release.ps1
# -SkipInstall to reuse an existing node_modules
```

Tauri 2 does not rename the binary to `productName` and this project does not set
`mainBinaryName`, so `pnpm tauri build --no-bundle` emits `desktop/src-tauri/target/release/app.exe`.
`tools/package_release.ps1` renames it to `desktop/Myrmeon.exe` inside the release ZIP:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools\package_release.ps1 `
  -DesktopExe desktop\src-tauri\target\release\app.exe
```

`pnpm build` alone only creates the `desktop/dist` frontend bundle; it is not a release build.
`desktop/src-tauri/target` and `desktop/dist` are generated and are not committed.

## Strategy center and analysis reports

The top navigation is `行情与数据 | 策略中心 | 设置`. The former Research and Strategies entries are merged into one Strategy center with three tabs: **策略** (definition, version history, related backtests, linked analysis reports), **回测与实验** (the existing backtest submission, run list and report view, including independent experiments that are not bound to a registered strategy) and **分析报告**.

Analysis reports are authored Markdown written by the Agent, not a deterministic export. They live under `<MYRMEON_DATA_ROOT>/research-reports/<market>/<timestamp>-<topic>.md` (default root `%LOCALAPPDATA%\Myrmeon\data`), start with YAML front matter (`title`, `strategy_id`, `strategy_version`, `market`, `task_ids`, `created_at`, `author`) and are read-only in the desktop app: the bridge lists and reads only `*.md` files inside that directory (no arbitrary paths), and renders them in-app. The agent rules for writing them are in `AGENTS.md` and `mcp/skills/myrmeon-parent/SKILL.md`; concise findings go to `<data root>/research-memory/`.
