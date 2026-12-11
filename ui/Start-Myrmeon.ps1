param(
    [Parameter(Mandatory = $true)]
    [string]$Python,
    [ValidateRange(1024, 65535)]
    [int]$Port = 18512,
    [string]$CpuAffinityConfig = $env:MYRMEON_CPU_AFFINITY_CONFIG
)

$ErrorActionPreference = 'Stop'
$pythonPath = (Resolve-Path -LiteralPath $Python).Path
if ($CpuAffinityConfig) {
    $cpuPath = (Resolve-Path -LiteralPath $CpuAffinityConfig).Path
    $binDirectory = if ($env:MYRMEON_UI_BIN_DIR) { $env:MYRMEON_UI_BIN_DIR } else { Join-Path $PSScriptRoot '../bin' }
    $supervisor = (Resolve-Path -LiteralPath (Join-Path $binDirectory 'myrmeon-supervisor.exe')).Path
}
$env:PYTHONDONTWRITEBYTECODE = '1'
Push-Location -LiteralPath $PSScriptRoot
try {
    if ($CpuAffinityConfig) {
        & $supervisor --cpu-ui $cpuPath $pythonPath (Join-Path $PSScriptRoot 'dashboard.py') $Port
    } else {
        & $pythonPath -m streamlit run dashboard.py --server.address 127.0.0.1 --server.port $Port
    }
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
