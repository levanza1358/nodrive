[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Archive,
    [Parameter(Mandatory)][string]$DataDir,
    [string]$StateDir = $DataDir,
    [string]$PassphraseFile = $env:NODRIVE_BACKUP_PASSPHRASE_FILE
)
$ErrorActionPreference = 'Stop'
$archivePath = (Resolve-Path -LiteralPath $Archive).Path

foreach ($destination in @($DataDir, $StateDir) | Select-Object -Unique) {
    if (Test-Path -LiteralPath $destination) {
        if (Get-ChildItem -Force -LiteralPath $destination) {
            throw "Refusing to restore into non-empty directory: $destination"
        }
    }
}

# The checksum beside the archive is a corruption guard, not authentication: a mismatch stops the
# restore before anything is decrypted or extracted.
$sumFile = "$archivePath.sha256"
if (Test-Path -LiteralPath $sumFile) {
    $expected = (Get-Content -LiteralPath $sumFile -Raw).Trim().Split(' ')[0].ToLowerInvariant()
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $archivePath).Hash.ToLowerInvariant()
    if ($expected -ne $actual) { throw "Checksum mismatch, refusing to restore: $archivePath" }
}

$temp = Join-Path ([IO.Path]::GetTempPath()) ("nodrive-restore-" + [Guid]::NewGuid())
$zipPath = $archivePath
try {
    New-Item -ItemType Directory -Path $temp | Out-Null
    if ($archivePath.EndsWith('.gpg', [StringComparison]::OrdinalIgnoreCase)) {
        $gpg = Get-Command gpg -ErrorAction SilentlyContinue
        if (-not $gpg) { throw 'gpg was not found, so this encrypted backup cannot be decrypted.' }
        $zipPath = Join-Path $temp 'backup.zip'
        if ($PassphraseFile) {
            & $gpg.Source --batch --yes --passphrase-file $PassphraseFile --output $zipPath --decrypt $archivePath
        } else {
            & $gpg.Source --yes --output $zipPath --decrypt $archivePath
        }
        if ($LASTEXITCODE -ne 0) { throw "gpg failed with exit code $LASTEXITCODE" }
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($zipPath)
    try {
        $root = [IO.Path]::GetFullPath($temp).TrimEnd('\') + '\'
        foreach ($entry in $zip.Entries) {
            $target = [IO.Path]::GetFullPath((Join-Path $temp $entry.FullName))
            if (-not $target.StartsWith($root, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Unsafe path in backup archive: $($entry.FullName)"
            }
        }
    } finally { $zip.Dispose() }
    [IO.Compression.ZipFile]::ExtractToDirectory($zipPath, $temp)
    $backupData = Join-Path $temp 'data'
    if (-not (Test-Path -LiteralPath $backupData -PathType Container)) {
        throw 'Archive is not a NoDrive backup (data/ missing).'
    }
    New-Item -ItemType Directory -Force -Path $DataDir | Out-Null
    Get-ChildItem -Force -LiteralPath $backupData | Copy-Item -Destination $DataDir -Recurse -Force
    $backupState = Join-Path $temp 'state'
    if (-not $StateDir.Equals($DataDir, [StringComparison]::OrdinalIgnoreCase) -and
        (Test-Path -LiteralPath $backupState -PathType Container)) {
        New-Item -ItemType Directory -Force -Path $StateDir | Out-Null
        Get-ChildItem -Force -LiteralPath $backupState | Copy-Item -Destination $StateDir -Recurse -Force
    }
    Write-Output 'Restore complete. Verify ACLs before starting NoDrive.'
} finally {
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
