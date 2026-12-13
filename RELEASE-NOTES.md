# Myrmeon 2.1.1-rsi1.1 for Windows x64

**[Download Windows x64](https://github.com/Myrmeon/myrmeon-quant/releases/download/v2.1.1-rsi1.1/Myrmeon-2.1.1-rsi1.1-windows-x86_64.zip)** · [SHA-256](https://github.com/Myrmeon/myrmeon-quant/releases/download/v2.1.1-rsi1.1/Myrmeon-2.1.1-rsi1.1-windows-x86_64.zip.sha256) · [Install](https://github.com/Myrmeon/myrmeon-quant/blob/v2.1.1-rsi1.1/INSTALL.md)

- Myrmeon allocates shared working and report directories when an agent activates a research objective. Each local run has a unique ID. Reconnecting restores the active run.
- Agents choose how to access the shared files using their host's existing permissions. No host-specific flags or file sync service are required.
- Use `new_run` for a separate experiment and `resume_run_id` for a retained run. Complete an active objective before rolling back to an older server.

Install alongside 2.1.1 with a distinct install tag (`-Tag rsi1.1`). New workspaces use the new methods. If you already have a workspace, ask your agent to [stage and compare the new methods](https://github.com/Myrmeon/myrmeon-quant/blob/v2.1.1-rsi1.1/RSI-WORKSPACE.md#independent-observation-and-reuse) before adopting them. Reconnect your agent. Independent review requires a host that supports delegation.

This update retains the 2.1.1 native binaries and trading permissions.
