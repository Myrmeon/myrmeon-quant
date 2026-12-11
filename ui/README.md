# Myrmeon local workbench

For Windows setup, available views, supported data sources, language, viewer passphrase and connected operations, use the [Workbench capability guide](../docs/capabilities/Workbench.md). The Windows launcher is `Start-Myrmeon.ps1`. After configuring the external Python environment and operator data paths, run:

```powershell
& "$myrProgram/ui/Start-Myrmeon.ps1" -Python $myrPython -Port 18512
```

Open `http://127.0.0.1:18512/?lang=en`. Workbench rendering is independent of separately launched native processes. [Install](../INSTALL.md) · [Capabilities](../CAPABILITIES.md)

The source package retains `ui/start-myrmeon.sh` for Linux and its platform-specific configuration. Windows qualification does not cover that host.
