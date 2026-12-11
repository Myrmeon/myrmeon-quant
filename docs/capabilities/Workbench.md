# Local Tauri workbench

Run `scripts/Start-Myrmeon-Desktop.ps1 -Python FULL_PATH -ConfigRoot CONFIG -DataRoot DATA` with the Python 3.12 environment used by MCP. The desktop uses Windows WebView2 and a private stdio bridge. [Install](../../INSTALL.md) · [Capabilities](../../CAPABILITIES.md)

| Area | What you can inspect |
| --- | --- |
| Market data | Native Reader captures and registered history. Select an available source to inspect its market, timing, coverage and recorded events. |
| Strategy center | Strategy versions, backtests and analysis reports, Paper runs, and Live read-only records when their sources are available. Backtest submission uses the existing task service under the active research and data permissions. |
| Settings | Language and appearance, local account observations, storage and system diagnostics. Credentials use the separate native entry. |

The program uses the existing external catalog, state directory and principal. Existing research records and linked Paper and Live history remain associated with their saved identities. A fresh workspace can display empty results. For missing history, inspect the reported scope, source and availability. Background backtests and native lanes run independently of the desktop window. [Modes and operations](Modes-and-operations.md)
