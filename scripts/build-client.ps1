$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$out = Join-Path $root "dist"

Get-Process -Name nodrive -ErrorAction SilentlyContinue | ForEach-Object {
    Write-Host "Menghentikan client lama PID $($_.Id)"
    Stop-Process -Id $_.Id -Force
}

# Every build gets its own version so the installer upgrades cleanly instead of overwriting the
# previous one with the same number. tauri.conf.json drives the three files that carry it.
node (Join-Path $PSScriptRoot "bump-version.mjs") | Out-Host
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Push-Location (Join-Path $root "desktop-tauri")
# Bundles from the previous version stay in target/release/bundle; without this the copy step
# below would ship both versions side by side.
Remove-Item (Join-Path $root "desktop-tauri\src-tauri\target\release\bundle") -Recurse -Force -ErrorAction SilentlyContinue
try {
    $ErrorActionPreference = "Continue"
    & npm run tauri -- build 2>&1 | ForEach-Object { "$_" }
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $ErrorActionPreference = "Stop"
} finally { Pop-Location }

$release = Join-Path $root "desktop-tauri\src-tauri\target\release"
New-Item -ItemType Directory -Force -Path $out | Out-Null
Get-ChildItem $out -File -ErrorAction SilentlyContinue | Remove-Item -Force

# The crate also builds src/bin/recover_move.rs. 0.6.5 shipped with that tool as the main binary,
# so the shortcuts launched a program that needs a sync-folder argument: the window flashed and the
# process exited. tauri.conf.json now names the binary; refuse to ship if the installer disagrees.
$nsi = Join-Path $root "desktop-tauri\src-tauri\target\release\nsis\x64\installer.nsi"
if (-not (Test-Path $nsi)) { throw "installer.nsi not generated" }
$main = (Select-String -Path $nsi -Pattern 'MAINBINARYNAME "([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value
if ($main -ne "nodrive") { throw "installer would run $main.exe instead of nodrive.exe" }

Copy-Item (Join-Path $release "nodrive.exe") (Join-Path $out "NoDrive.exe") -Force
# NSIS setup only. The MSI installs to a different folder, so shipping both left the user with two
# copies of the app and no way to tell which one to open.
Get-ChildItem (Join-Path $release "bundle") -Recurse -Include *-setup.exe -ErrorAction SilentlyContinue |
    ForEach-Object { Copy-Item $_.FullName (Join-Path $out $_.Name) -Force }

Write-Host "`nClient terbaru ada di: $out"
Get-ChildItem $out -File | ForEach-Object {
    "  {0}  {1} MB  {2}" -f $_.Name, [math]::Round($_.Length / 1MB, 1), $_.LastWriteTime
}
