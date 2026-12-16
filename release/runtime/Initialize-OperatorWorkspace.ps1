# Run once in the operator Windows account, using a verified candidate ZIP.
# This creates a fresh private profile. It never changes a prior account or lane.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$PackagePath,
    [Parameter(Mandatory)][string]$ExpectedSha256,
    [Parameter(Mandatory)][string]$ResearchUser,
    [Parameter(Mandatory)][string]$Python
)
$ErrorActionPreference = 'Stop'
$operatorSid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$researchAccount = New-Object Security.Principal.NTAccount($ResearchUser)
$researchSid = $researchAccount.Translate([Security.Principal.SecurityIdentifier]).Value
if ($researchSid -eq $operatorSid) {throw 'Use separate Windows accounts for research and manual trading.'}
$localResearch = Get-LocalUser | Where-Object {$_.SID.Value -eq $researchSid}
if (-not $localResearch) {throw 'This initial profile supports a local standard research account.'}
if (Get-LocalGroupMember -SID 'S-1-5-32-544' | Where-Object {$_.SID.Value -eq $researchSid}) {
    throw 'The research identity must be a standard Windows account. Administrators can take ownership.'
}
if ($ExpectedSha256 -notmatch '^[0-9a-fA-F]{64}$' -or
    (Get-FileHash -LiteralPath $PackagePath -Algorithm SHA256).Hash -ine $ExpectedSha256) {throw 'ZIP hash mismatch.'}
$Python = (Resolve-Path -LiteralPath $Python).Path
# The interpreter must be installed in this operator profile or a protected system
# directory. A research-owned interpreter would defeat private program ownership.
$pythonAcl = Get-Acl -LiteralPath $Python
$trusted = @($operatorSid,'S-1-5-18','S-1-5-32-544',
    'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')
if ($pythonAcl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin $trusted) {throw 'Use an operator-owned or system Python installation.'}
foreach ($rule in $pythonAcl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
    if ($rule.AccessControlType -eq 'Allow' -and ($rule.FileSystemRights -band 0xD0156) -and $rule.IdentityReference.Value -notin $trusted) {
        throw 'Python is writable outside the operator identity.'
    }
}
$root = Join-Path $env:LOCALAPPDATA 'Myrmeon/operator'
if (Test-Path -LiteralPath $root) {throw 'Operator profile exists. Keep its contracts and recovery state.'}
New-Item -ItemType Directory -Path $root -Force | Out-Null
$acl = New-Object Security.AccessControl.DirectorySecurity
$acl.SetAccessRuleProtection($true,$false)
$acl.SetOwner((New-Object Security.Principal.SecurityIdentifier($operatorSid)))
foreach ($sid in @($operatorSid,'S-1-5-18')) {
    $rule = New-Object Security.AccessControl.FileSystemAccessRule(
        (New-Object Security.Principal.SecurityIdentifier($sid)), 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow')
    $acl.AddAccessRule($rule)
}
Set-Acl -LiteralPath $root -AclObject $acl
New-Item -ItemType Directory -Path (Join-Path $root 'strategies') | Out-Null
Add-Type -AssemblyName System.IO.Compression.FileSystem
$program = Join-Path $root 'program'
# Verify every ZIP target stays in the new private program directory before extraction.
$archive = [IO.Compression.ZipFile]::OpenRead((Resolve-Path -LiteralPath $PackagePath).Path)
try {
    foreach ($entry in $archive.Entries) {
        $target = [IO.Path]::GetFullPath((Join-Path $program $entry.FullName))
        if (-not $target.StartsWith($program + '\', [StringComparison]::OrdinalIgnoreCase)) {throw 'Unsafe ZIP member.'}
    }
} finally {$archive.Dispose()}
[IO.Compression.ZipFile]::ExtractToDirectory((Resolve-Path -LiteralPath $PackagePath).Path, $program)
if (-not (Test-Path -LiteralPath (Join-Path $program 'desktop/bridge/operator_live.py'))) {
    throw 'Package does not include manual operator support. Keep this failed profile separate.'
}
$policy = @{schema='myrmeon-operator-profile/1';operator_sid=$operatorSid;research_sid=$researchSid;python=$Python}
$policy | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $root 'operator-profile.json') -Encoding UTF8
Write-Output 'Operator workspace created. Configure its own account and Journal connection in this Windows account.'
Write-Output $root
