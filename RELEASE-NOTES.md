# Myrmeon 2.2.1 for Windows x64

Updated project and download links in the desktop app, installer documentation and release files after the repository moved to [linz1900/myrmeon-quant](https://github.com/linz1900/myrmeon-quant). Trading behavior and permissions are unchanged.

Download **Myrmeon-2.2.1-windows-x86_64.zip** and verify the attached SHA-256 file. [Installation and upgrades](https://github.com/linz1900/myrmeon-quant/blob/v2.2.1/INSTALL.md)

# Myrmeon 2.2.0 for Windows x64

- Choose trade prices, best quotes or derived prices from Binance, OKX and Bybit public feeds. Compare source age, timing and gaps.
- Run a strategy on a fixed clock in Replay or Shadow. Compare simulated delays, fees and slippage using the same signal.
- Follow a Polymarket series across markets in Shadow or Paper. Rolling execution requires separate authorization for the series, outcomes, time range and budget.
- Optionally restart failed components. A replacement Worker can rejoin an eligible running Service for future windows after account and order checks.

Download **Myrmeon-2.2.0-windows-x86_64.zip** and verify it against the attached SHA-256 file. See [Installation and upgrades](https://github.com/linz1900/myrmeon-quant/blob/v2.2.0/INSTALL.md) and [Continuous markets](https://github.com/linz1900/myrmeon-quant/blob/v2.2.0/docs/interval-series.md).

Automatic restart is off by default. Recovery was tested with a simulated venue and isolated accounts. Real-money execution was not tested.

## Myrmeon 2.1.1-rsi3 for Windows x64

**[Download Windows x64](https://github.com/linz1900/myrmeon-quant/releases/download/v2.1.1-rsi3/Myrmeon-2.1.1-rsi3-windows-x86_64.zip)** · [SHA-256](https://github.com/linz1900/myrmeon-quant/releases/download/v2.1.1-rsi3/Myrmeon-2.1.1-rsi3-windows-x86_64.zip.sha256) · [Install](https://github.com/linz1900/myrmeon-quant/blob/v2.1.1-rsi3/INSTALL.md)

- The Parent can resume the same Meta-Researcher across tasks within a compatible session.
- New sessions can pick up open questions from local notes in research-memory/meta/. No personal research is included.
- Both READMEs include the updated workflow.

Install alongside your current version with `-Tag rsi3` and reconnect your agent. New workspaces start with the new methods. Existing workspaces keep their selections. Ask your agent to [stage and compare the Parent and Meta-Researcher revisions](https://github.com/linz1900/myrmeon-quant/blob/v2.1.1-rsi3/RSI-WORKSPACE.md#independent-observation-and-reuse) and adopt both together, including the JSON templates. Keep local changes. Independent observation needs delegation and file access. Native binaries and trading permissions are unchanged.
