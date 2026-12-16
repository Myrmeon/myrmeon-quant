# Real Windows ACL projection in a disposable synthetic directory. No accounts,
# contracts, database, service or Windows users are changed.
param([Parameter(Mandatory)][string]$Python)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$temp = [IO.Path]::GetFullPath((Join-Path ([IO.Path]::GetTempPath()) ('myrmeon-acl-' + [guid]::NewGuid().ToString('N'))))
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
New-Item -ItemType Directory -Path $temp | Out-Null
try {
    $acl = New-Object Security.AccessControl.DirectorySecurity
    $acl.SetAccessRuleProtection($true,$false)
    $acl.SetOwner((New-Object Security.Principal.SecurityIdentifier($sid)))
    foreach ($id in @($sid,'S-1-5-18')) {
        $acl.AddAccessRule((New-Object Security.AccessControl.FileSystemAccessRule(
            (New-Object Security.Principal.SecurityIdentifier($id)), 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow')))
    }
    Set-Acl -LiteralPath $temp -AclObject $acl
    Set-Content -LiteralPath (Join-Path $temp 'private.json') -Value '{}' -Encoding ASCII
    $test = @'
import importlib.util,pathlib,sys
spec=importlib.util.spec_from_file_location('operator_live',pathlib.Path(sys.argv[1])/'desktop/bridge/operator_live.py')
m=importlib.util.module_from_spec(spec);spec.loader.exec_module(m)
root=pathlib.Path(sys.argv[2])
e=m.windows_security([root,root/'private.json'])
a=e['sid']
# Synthetic different SID is used only to evaluate the policy. This is not a
# cross-login test and does not create or impersonate a Windows user.
b=a.rsplit('-',1)[0]+'-999999'
p=dict(schema='myrmeon-operator-profile/1',operator_sid=a,research_sid=b)
try:
    m.validate_security(p,e)
except ValueError:
    if sys.argv[3]!='denied':raise
else:
    assert sys.argv[3]=='allowed','Broad read access was not detected'
print('real Windows ACL projection:',sys.argv[3])
'@
    $test | & $Python -B - $repo $temp allowed
    if ($LASTEXITCODE) {throw 'Private ACL projection failed'}
    # Add only a test read grant through the native DACL editor.
    & icacls.exe $temp /grant '*S-1-5-32-545:(OI)(CI)RX' | Out-Null
    if ($LASTEXITCODE) {throw 'Could not add synthetic read grant'}
    $test | & $Python -B - $repo $temp denied
    if ($LASTEXITCODE) {throw 'Broad ACL was not rejected'}
} finally {
    $resolved = [IO.Path]::GetFullPath($temp)
    $expectedParent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
    if (-not $resolved.StartsWith($expectedParent,[StringComparison]::OrdinalIgnoreCase) -or
        [IO.Path]::GetFileName($resolved) -notmatch '^myrmeon-acl-[0-9a-f]{32}$') {throw 'Unsafe cleanup path'}
    Remove-Item -LiteralPath $resolved -Recurse -Force
}
