# Evidence from preceding implementations

The prior results below identify the relevant source or experiment. The current Windows package records its source and executable identity in `RELEASE-MANIFEST.json` and the compatibility `PACKAGE-MANIFEST.json`; executed package checks are reported in the release notes and reproducible from the package with `scripts/smoke.ps1`. The package check uses short controlled inputs. The historical checks in the table ran against preceding candidate packages, not this release.

| Subsystem | Prior evidence and scope |
| --- | --- |
| Candle CPU and research correctness | Research candidate `c888b147` exercised Candle numerics, declared price and quantity units, state and warmup, and both Replay schedulers. The controlled Candle procedures include online linear, RFF/ridge and multilayer examples. Windows CUDA qualification is open. [Candle procedures](../../mcp/CANDLE.md) · [Research parameters](../research-parameters.md) |
| Raw capture and storage | `729880da` introduced Zstandard Raw with read-back integrity, normalized Parquet and explicit retired-file retention. `f1af3b8` retained interleaved wire and normalized records in compressed archives. The preceding candidate package check sampled storage inventory. [Archive and storage contracts](Market-data.md) |
| Order book | `64f630fa` selects the USD-M depth stream on first connection and `05f52ef` retains diff depth in the Reader. `d742502` covers Spot diff continuity and scoped repair. The preceding candidate package check used controlled Binance Spot depth. [Channels and continuity](Market-data.md) |
| Worker recovery | `483f67f0` exercised owned Paper Worker recovery against the exact retained input prefix. The preceding candidate checked approved installation and Worker identity, reconnected the management client and checked stopped financial state after restarting the lane. [Recovery contract](../fault-observations.md) |
| Service memory | The earlier controlled Windows Paper runs used approximately 3,600 seconds per build. With the decision-key sharing fix integrated at `09f4e9f`, measured decision and source-index retention went from 1,213.30 to 1,133.38 bytes per decision. Service terminal private bytes went from 76.70 to 74.88 MiB for that workload. The preceding fix also ran in a separate 1,800.641-second Paper session driven by official Binance Spot market data through a local proxy. These measurements apply to those runs. The long-horizon memory bound remains open. |
| Workbench | `00b1b91d` integrated six-area workbench verification. The preceding candidate exercised the installed launcher, loopback health, the empty workbench, viewer sign-in refusal, unlock, relock, restart and completed Backtest content rendered from MCP. [Workbench](Workbench.md) |
| Research identity | `437ff79` binds Replay settings and consumed input bytes to the research window. `c888b147` adds the later research and calculation corrections. The preceding candidate followed the same manifest and dataset digest into the report, including a separate Backtest recovered after client closure. [Research workflow](../research-workflow.md) |

Detailed retained process records for preceding implementations are not part of this
public source tree. This page cites only results that are reproducible from the packaged
checks and from the native tests in this tree.
