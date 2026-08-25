[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Archive,
    [Parameter(Mandatory)][string]$DataDir,
    [string]$StateDir = $DataDir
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

$temp = Join-Path ([IO.Path]::GetTempPath()) ("nodrive-restore-" + [Guid]::NewGuid())
try {
    New-Item -ItemType Directory -Path $temp | Out-Null
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($archivePath)
    try {
        $root = [IO.Path]::GetFullPath($temp).TrimEnd('\') + '\'
        foreach ($entry in $zip.Entries) {
            $target = [IO.Path]::GetFullPath((Join-Path $temp $entry.FullName))
            if (-not $target.StartsWith($root, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Unsafe path in backup archive: $($entry.FullName)"
            }
        }
    } finally { $zip.Dispose() }
    [IO.Compression.ZipFile]::ExtractToDirectory($archivePath, $temp)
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
