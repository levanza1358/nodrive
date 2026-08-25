$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$out = Join-Path $root "dist"

Get-Process -Name nodrive -ErrorAction SilentlyContinue | ForEach-Object {
    Write-Host "Menghentikan client lama PID $($_.Id)"
    Stop-Process -Id $_.Id -Force
}

Push-Location (Join-Path $root "desktop-tauri")
try {
    $ErrorActionPreference = "Continue"
    & npm run tauri -- build 2>&1 | ForEach-Object { "$_" }
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $ErrorActionPreference = "Stop"
} finally { Pop-Location }

$release = Join-Path $root "desktop-tauri\src-tauri\target\release"
New-Item -ItemType Directory -Force -Path $out | Out-Null
Get-ChildItem $out -File -ErrorAction SilentlyContinue | Remove-Item -Force

Copy-Item (Join-Path $release "nodrive.exe") (Join-Path $out "NoDrive.exe") -Force
Get-ChildItem (Join-Path $release "bundle") -Recurse -Include *.msi, *.exe -ErrorAction SilentlyContinue |
    ForEach-Object { Copy-Item $_.FullName (Join-Path $out $_.Name) -Force }

Write-Host "`nClient terbaru ada di: $out"
Get-ChildItem $out -File | ForEach-Object {
    "  {0}  {1} MB  {2}" -f $_.Name, [math]::Round($_.Length / 1MB, 1), $_.LastWriteTime
}
