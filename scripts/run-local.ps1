$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$dotenv = Join-Path $root ".env"
if (Test-Path $dotenv) {
    Get-Content $dotenv | Where-Object { $_ -match '^([^#=]+)=(.*)$' } | ForEach-Object { Set-Item "Env:$($Matches[1])" $Matches[2] }
}
$env:LISTEN_ADDR = "localhost:1325"
$env:DATA_DIR = Join-Path $root "data"
$env:STATE_DIR = Join-Path $root "state"
$env:WEB_DIR = Join-Path $root "web"
if (-not $env:NODRIVE_PASSWORD -and -not (Test-Path (Join-Path $env:STATE_DIR "password"))) {
    $secure = Read-Host "Password NoDrive lokal" -AsSecureString
    $ptr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
    try { $env:NODRIVE_PASSWORD = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($ptr) }
    finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($ptr) }
}
Write-Host "NoDrive: http://localhost:1325"
Set-Location (Join-Path $root "server-rs")
& cargo run --release
