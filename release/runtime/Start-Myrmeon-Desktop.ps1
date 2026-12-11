[CmdletBinding()]
param(
    [string]$DataRoot = (Join-Path $env:LOCALAPPDATA 'Myrmeon/data'),
    [string]$ConfigRoot = (Join-Path $env:LOCALAPPDATA 'Myrmeon/config'),
    [string]$Principal,
    [string]$Lane,
    [string]$StorageConfig,
    [string]$Python = '',
    [switch]$Initialize
)

$ErrorActionPreference = 'Stop'

# Remember where this operator keeps configuration and data. A normal desktop launch
# then resolves the same roots without anyone exporting MYRMEON_* variables or passing
# the paths again; an explicit argument still wins and refreshes the record.
$entryFile = Join-Path (Join-Path $env:LOCALAPPDATA 'Myrmeon') 'desktop-entry-v1.json'
if (Test-Path -LiteralPath $entryFile -PathType Leaf) {
    try {
        $entry = Get-Content -Raw -Encoding UTF8 -LiteralPath $entryFile | ConvertFrom-Json
        if (-not $PSBoundParameters.ContainsKey('ConfigRoot') -and $entry.ConfigRoot) { $ConfigRoot = [string]$entry.ConfigRoot }
        if (-not $PSBoundParameters.ContainsKey('DataRoot') -and $entry.DataRoot) { $DataRoot = [string]$entry.DataRoot }
        if (-not $PSBoundParameters.ContainsKey('StorageConfig') -and $entry.StorageConfig) { $StorageConfig = [string]$entry.StorageConfig }
        if (-not $PSBoundParameters.ContainsKey('Python') -and $entry.Python) { $Python = [string]$entry.Python }
    } catch { }
}
$ConfigRoot = [IO.Path]::GetFullPath($ConfigRoot)
$DataRoot = [IO.Path]::GetFullPath($DataRoot)
$program = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$exe = Join-Path $program 'desktop/Myrmeon.exe'
$bridge = Join-Path $program 'desktop/bridge/workbench_bridge.py'
foreach ($file in @($exe, $bridge)) {
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { throw "Desktop file missing: $file" }
}
if (-not $Python -and $env:MYRMEON_DESKTOP_PYTHON) { $Python = $env:MYRMEON_DESKTOP_PYTHON }
$pythonOptions = @{}
if ($Python) { $pythonOptions.Python = $Python }
$setupPython = & (Join-Path $PSScriptRoot 'Prepare-MyrmeonPython.ps1') @pythonOptions
$Python = $setupPython

# The bridge is headless. On Windows a console-subsystem interpreter opened from this
# GUI host gets its own console window, so hand the windowless sibling to the desktop.
# The bridge writes its diagnostics to the desktop log, so nothing is lost.
if ($env:OS -eq 'Windows_NT') {
    $windowless = Join-Path (Split-Path -Parent $Python) 'pythonw.exe'
    if (Test-Path -LiteralPath $windowless -PathType Leaf) {
        $Python = (Resolve-Path -LiteralPath $windowless).Path
    }
}

$environment = @{ DataRoot = $DataRoot; ConfigRoot = $ConfigRoot; Initialize = $Initialize; Python = $setupPython }
if ($Principal) { $environment.Principal = $Principal }
if ($Lane) { $environment.Lane = $Lane }
if ($StorageConfig) { $environment.StorageConfig = $StorageConfig }
& (Join-Path $PSScriptRoot 'Use-Myrmeon.ps1') @environment
try {
    [void][IO.Directory]::CreateDirectory((Split-Path -Parent $entryFile))
    $entryDoc = [ordered]@{ schema = 'myrmeon-desktop-entry/1'; ConfigRoot = $ConfigRoot; DataRoot = $DataRoot;
        StorageConfig = $StorageConfig; Python = $setupPython }
    [IO.File]::WriteAllText($entryFile, ($entryDoc | ConvertTo-Json -Depth 3),
        (New-Object System.Text.UTF8Encoding($false)))
} catch { }

$env:MYRMEON_DESKTOP_ROOT = $program
$env:MYRMEON_DESKTOP_STATE = Join-Path $env:MYRMEON_DESKTOP_CONFIG_ROOT 'desktop'
$env:MYRMEON_DESKTOP_BRIDGE = $bridge
$env:MYRMEON_DESKTOP_PYTHON = $Python
$env:MYRMEON_MCP_CONTROL_BIN = Join-Path $program 'bin/myrmeon-control.exe'
$env:MYRMEON_DESKTOP_CONTROL = $env:MYRMEON_MCP_CONTROL_BIN
$env:MYRMEON_MCP_SUPERVISOR_BIN = Join-Path $program 'bin/myrmeon-supervisor.exe'
$env:MYRMEON_MCP_REPLAY_BIN = Join-Path $program 'bin/myrmeon-replay.exe'
$env:MYRMEON_MCP_COMPONENTS_BIN = Join-Path $program 'bin/examples/list_components.exe'
$env:MYRMEON_MCP_VALIDATOR_BIN = Join-Path $program 'bin/examples/validate_strategy_manifest.exe'
$env:MYRMEON_MCP_READER_BIN = Join-Path $program 'bin/myrmeon-reader.exe'
$process = Start-Process -FilePath $exe -WorkingDirectory $program -PassThru -Wait -WindowStyle Normal
exit $process.ExitCode

