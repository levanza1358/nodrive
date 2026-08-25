$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Write-Host "[1/4] Go tests"
Push-Location (Join-Path $root "server")
try { & go test ./... } finally { Pop-Location }
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host "[2/4] Web syntax"
& node --check (Join-Path $root "web\app.js")
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host "[3/4] Tauri tests"
& cargo test --manifest-path (Join-Path $root "desktop-tauri\src-tauri\Cargo.toml")
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host "[4/4] Tauri web build"
& npm run build --prefix (Join-Path $root "desktop-tauri")
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host "Semua build/test lokal lulus."
