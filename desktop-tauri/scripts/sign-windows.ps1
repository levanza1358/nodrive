[CmdletBinding()]
param(
    [string]$Thumbprint = $env:NODRIVE_SIGN_CERT_SHA1,
    [string]$TimestampUrl = $(if ($env:NODRIVE_TIMESTAMP_URL) { $env:NODRIVE_TIMESTAMP_URL } else { 'http://timestamp.digicert.com' })
)
$ErrorActionPreference = 'Stop'
if (-not $Thumbprint) { throw 'Set NODRIVE_SIGN_CERT_SHA1 to the code-signing certificate thumbprint.' }
$signtool = (Get-Command signtool.exe -ErrorAction SilentlyContinue).Source
if (-not $signtool) {
    $signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
if (-not $signtool) { throw 'signtool.exe was not found. Install the Windows SDK signing tools.' }
$release = Join-Path $PSScriptRoot '..\src-tauri\target\release'
$files = @((Join-Path $release 'nodrive.exe'))
$files += Get-ChildItem (Join-Path $release 'bundle\msi\*.msi'), (Join-Path $release 'bundle\nsis\*.exe') -ErrorAction SilentlyContinue | Select-Object -ExpandProperty FullName
foreach ($file in $files) {
    if (-not (Test-Path $file)) { throw "Missing release artifact: $file" }
    & $signtool sign /sha1 $Thumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 $file
    if ($LASTEXITCODE -ne 0) { throw "Signing failed: $file" }
    & $signtool verify /pa /v $file
    if ($LASTEXITCODE -ne 0) { throw "Signature verification failed: $file" }
}
