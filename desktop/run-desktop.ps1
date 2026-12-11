param(
    [string]$InstallProgram = '',
    [string]$ConfigRoot = '',
    [string]$DataRoot = '',
    [string]$Principal = ''
)
# Build (if needed) and open the Myrmeon desktop window.
# No installers, no service changes, no network listeners.
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
if ($InstallProgram) {
  $useMyrmeon = Join-Path $InstallProgram 'scripts\Use-Myrmeon.ps1'
  if (-not (Test-Path -LiteralPath $useMyrmeon)) { throw "Use-Myrmeon.ps1 not found under $InstallProgram" }
  $arguments = @{}
  if ($ConfigRoot) { $arguments['ConfigRoot'] = $ConfigRoot }
  if ($DataRoot) { $arguments['DataRoot'] = $DataRoot }
  if ($Principal) { $arguments['Principal'] = $Principal }
  . $useMyrmeon @arguments
}
elseif (-not $env:MYRMEON_STORAGE_CONFIG -or -not $env:MYRMEON_MCP_PRINCIPAL) {
  Write-Warning 'Installation environment is not loaded. Start the desktop through the installed launcher or pass -InstallProgram/-ConfigRoot/-DataRoot; the bridge will otherwise report INSTALL_CONFIG_MISSING instead of guessing a path.'
}
if (-not $env:MYRMEON_DESKTOP_PYTHON) {
  $env:MYRMEON_DESKTOP_PYTHON = (Get-Command python.exe -ErrorAction Stop).Source
}
if (-not $env:MYRMEON_DESKTOP_BRIDGE) { $env:MYRMEON_DESKTOP_BRIDGE = Join-Path $here 'bridge\workbench_bridge.py' }
$exe = Join-Path $here 'src-tauri\target\debug\app.exe'
Push-Location $here
try {
  if (-not (Test-Path $exe)) {
    $pnpm = (Get-Command pnpm.cmd -ErrorAction Stop).Source
    & $pnpm install
    & $pnpm tauri build --debug --no-bundle
  }
} finally {
  Pop-Location
}
if (-not (Test-Path $exe)) { throw "desktop build missing: $exe" }
Start-Process -FilePath $exe
Write-Output "MYRMEON_DESKTOP=$exe"
