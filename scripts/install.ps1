<#
.SYNOPSIS
  NoDrive server installer untuk Windows.
.DESCRIPTION
  Memasang server NoDrive ke %LOCALAPPDATA%\NoDrive, menyiapkan env + password,
  mendaftarkan scheduled task saat logon, lalu memverifikasi /api/config.
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File .\scripts\install.ps1
.EXAMPLE
  .\scripts\install.ps1 -Port 1325 -Password 'rahasia-panjang' -NoTask
#>
[CmdletBinding()]
param(
  [int]$Port = 1325,
  [string]$Dir,
  [string]$Password,
  [string]$PasswordFile,
  [string]$BinaryPath,
  [string]$BinaryUrl,
  [string]$Repo = 'https://git.miraya.my.id/kmzway000/nodrive.git',
  [string]$Ref = 'master',
  [switch]$NoTask,
  [switch]$Uninstall,
  [switch]$Purge
)
$ErrorActionPreference = 'Stop'
# The binary embeds VERSION at build time, so read the same file instead of keeping a second copy.
$Version = ''
$Root = Split-Path -Parent $PSScriptRoot
if (-not $Dir) { $Dir = Join-Path $env:LOCALAPPDATA 'NoDrive' }
$WebDir = Join-Path $Dir 'web'
$DataDir = Join-Path $Dir 'data'
$StateDir = Join-Path $Dir 'state'
$EnvFile = Join-Path $Dir 'nodrive.env'
$Exe = Join-Path $Dir 'nodrive-server.exe'
$TaskName = 'NoDrive Server'

function Log($m) { Write-Host "==> $m" -ForegroundColor Cyan }
function Die($m) { Write-Error "gagal: $m"; exit 1 }

if ($Uninstall) {
  Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false -ErrorAction SilentlyContinue
  Get-Process nodrive-server -ErrorAction SilentlyContinue | Stop-Process -Force
  if ($Purge) { Remove-Item -Recurse -Force $Dir -ErrorAction SilentlyContinue }
  else { Remove-Item -Force $Exe, (Join-Path $Dir 'nodrive.env') -ErrorAction SilentlyContinue }
  Log 'NoDrive dihapus'
  exit 0
}

if (-not $Password -and $PasswordFile) { $Password = (Get-Content -Raw $PasswordFile).Trim() }

# --- sumber / binary ---
$src = $null
if (Test-Path (Join-Path $Root 'server\go.mod')) { $src = $Root }
elseif (Test-Path '.\server\go.mod') { $src = (Get-Location).Path }
elseif (Get-Command git -ErrorAction SilentlyContinue) {
  $tmp = Join-Path $env:TEMP ("nodrive-" + [Guid]::NewGuid())
  Log "meng-clone $Repo ($Ref)"
  & git clone --depth 1 --branch $Ref $Repo $tmp 2>$null
  if ($LASTEXITCODE -eq 0) { $src = $tmp }
}

if ($src) {
  $versionFile = Join-Path $src 'VERSION'
  if (Test-Path $versionFile) { $Version = (Get-Content -Raw $versionFile).Trim() }
}

New-Item -ItemType Directory -Force -Path $Dir, $WebDir, $DataDir, $StateDir | Out-Null

if ($src) { Copy-Item (Join-Path $src 'web\*') $WebDir -Recurse -Force }

$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if ($BinaryUrl) {
  Log "unduh binary $BinaryUrl"
  Invoke-WebRequest -Uri $BinaryUrl -OutFile $Exe -UseBasicParsing
} elseif ($BinaryPath) {
  Copy-Item $BinaryPath $Exe -Force
} elseif ($src -and $cargo) {
  Log 'build server dari source'
  Push-Location (Join-Path $src 'server-rs')
  try {
    & cargo build --release --locked
    if ($LASTEXITCODE -ne 0) { Die 'cargo build gagal' }
    Copy-Item (Join-Path $src 'server-rs	arget
elease
odrive-server.exe') $Exe -Force
  } finally { Pop-Location }
} else {
  Die 'Rust tidak ditemukan dan binary belum tersedia. Install Rust (https://rustup.rs/), atau pakai -BinaryUrl / -BinaryPath.'
}
if (-not (Test-Path (Join-Path $WebDir 'index.html'))) {
  Die "aset web tidak ada di $WebDir; butuh checkout repo untuk web/"
}
Log "binary: $Exe"

# --- password ---
if (-not (Test-Path $EnvFile)) {
  if (-not $Password) {
    $bytes = New-Object byte[] 24
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    $Password = [Convert]::ToBase64String($bytes)
  }
  $lines = @(
    "NODRIVE_PASSWORD=$Password",
    "LISTEN_ADDR=127.0.0.1:$Port",
    "DATA_DIR=$DataDir",
    "STATE_DIR=$StateDir",
    "WEB_DIR=$WebDir"
  )
  Set-Content -Path $EnvFile -Value $lines -Encoding utf8
  $acl = Get-Acl $EnvFile
  $acl.SetAccessRuleProtection($true, $false)
  $me = [Security.Principal.WindowsIdentity]::GetCurrent().Name
  $acl.SetAccessRule((New-Object Security.AccessControl.FileSystemAccessRule($me, 'FullControl', 'Allow')))
  Set-Acl -Path $EnvFile -AclObject $acl
  Log "password disimpan di $EnvFile (ACL current user only)"
}

# --- jalankan ---
if (-not $NoTask) {
  $action = New-ScheduledTaskAction -Execute $Exe -WorkingDirectory $Dir
  $trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
  $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
  Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Settings $settings -Force | Out-Null
  Log "scheduled task '$TaskName' terdaftar (jalan saat logon)"
}

# env untuk start sekarang
Get-Content $EnvFile | Where-Object { $_ -match '^([^#=]+)=(.*)$' } |
  ForEach-Object { Set-Item "Env:$($Matches[1])" $Matches[2] }
if (-not (Test-Path (Join-Path $StateDir 'password'))) { $env:NODRIVE_PASSWORD = $Password }

$already = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
if (-not $already) {
  Log 'menjalankan server'
  Start-Process -FilePath $Exe -WorkingDirectory $Dir -WindowStyle Hidden
}

$ok = $false
for ($i = 0; $i -lt 20; $i++) {
  try {
    $r = Invoke-WebRequest -Uri "http://127.0.0.1:$Port/api/config" -UseBasicParsing -TimeoutSec 3
    if ($r.StatusCode -eq 200) { $ok = $true; break }
  } catch { Start-Sleep -Seconds 1 }
}
if ($ok) { Log "OK: http://127.0.0.1:$Port" } else { Write-Warning "peringatan: /api/config belum merespons di port $Port" }

@"

NoDrive $(if ($Version) { $Version } else { 'unknown' }) terpasang.

  Direktori : $Dir
  Data      : $DataDir
  State     : $StateDir
  Env/pass  : $EnvFile
  Lokal     : http://127.0.0.1:$Port

Lihat password:  Get-Content '$EnvFile' | Select-String NODRIVE_PASSWORD
Hentikan:        Stop-Process -Name nodrive-server
Hapus:           .\scripts\install.ps1 -Uninstall [-Purge]

Langkah berikut:
  1. Pasang HTTPS reverse proxy (deploy/nginx.conf.example) sebelum dibuka ke internet.
  2. Jalankan backup berkala: deploy/backup.ps1 (lihat setup.md).
  3. Desktop client: jalankan NoDrive_<versi>_x64-setup.exe dari Releases, isi URL server + password.
"@
