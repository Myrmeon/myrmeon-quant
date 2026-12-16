# The user runs this entry from the independent operator Windows desktop.
$ErrorActionPreference = 'Stop'
$root = Join-Path $env:LOCALAPPDATA 'Myrmeon/operator'
$policy = Get-Content -LiteralPath (Join-Path $root 'operator-profile.json') -Raw | ConvertFrom-Json
if ([Security.Principal.WindowsIdentity]::GetCurrent().User.Value -cne $policy.operator_sid) {
    throw 'Use the operator Windows account.'
}
$program = Join-Path $root 'program'
# Do not inherit research MCP, Python path or control configuration from another session.
Get-ChildItem Env: | Where-Object {$_.Name -like 'MYRMEON_*' -or $_.Name -in @('PYTHONPATH','PYTHONHOME')} |
    ForEach-Object {Remove-Item -LiteralPath ('Env:' + $_.Name)}
$env:MYRMEON_OPERATOR_ROOT = $root
$env:MYRMEON_DESKTOP_ROOT = $program
$env:MYRMEON_DESKTOP_PYTHON = $policy.python
$env:MYRMEON_DESKTOP_BRIDGE = Join-Path $program 'desktop/bridge/workbench_bridge.py'
$env:MYRMEON_DESKTOP_CONFIG_ROOT = $root
$env:MYRMEON_DATA_ROOT = Join-Path $root 'data'
$env:MYRMEON_UI_BIN_DIR = Join-Path $program 'bin'
$env:PYTHONDONTWRITEBYTECODE = '1'
# No Codex process is responsible for launching or supervising the engine.
Start-Process -FilePath (Join-Path $program 'desktop/Myrmeon.exe') -WorkingDirectory $program -WindowStyle Normal
