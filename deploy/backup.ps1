[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Output,
    [string]$DataDir = $(if ($env:DATA_DIR) { $env:DATA_DIR } else { '.\data' }),
    [string]$StateDir = $(if ($env:STATE_DIR) { $env:STATE_DIR } else { $DataDir }),
    [string]$Recipient = $env:NODRIVE_BACKUP_RECIPIENT,
    [string]$PassphraseFile = $env:NODRIVE_BACKUP_PASSPHRASE_FILE,
    [switch]$AllowUnencrypted
)
$ErrorActionPreference = 'Stop'

if ($Recipient -and $PassphraseFile) {
    throw 'Set only one of -Recipient and -PassphraseFile.'
}
if (-not $Recipient -and -not $PassphraseFile -and -not $AllowUnencrypted) {
    throw 'Encrypted backups are required. Pass -Recipient (public key) or -PassphraseFile, or -AllowUnencrypted to override.'
}
if (($Recipient -or $PassphraseFile) -and -not $Output.EndsWith('.gpg', [StringComparison]::OrdinalIgnoreCase)) {
    throw "Encrypted backup output must end in .gpg: $Output"
}
$gpg = $null
if ($Recipient -or $PassphraseFile) {
    $gpg = Get-Command gpg -ErrorAction SilentlyContinue
    if (-not $gpg) { throw 'gpg was not found. Install Gpg4win or store the backup unencrypted with -AllowUnencrypted.' }
}

$data = (Resolve-Path -LiteralPath $DataDir).Path
$state = (Resolve-Path -LiteralPath $StateDir).Path
if (-not (Test-Path -LiteralPath $data -PathType Container) -or
    -not (Test-Path -LiteralPath $state -PathType Container)) {
    throw 'DATA_DIR and STATE_DIR must be existing directories.'
}
$parent = Split-Path -Parent $Output
if (-not $parent) { $parent = '.' }
$parent = (Resolve-Path -LiteralPath $parent).Path
$archive = Join-Path $parent (Split-Path -Leaf $Output)
if (Test-Path -LiteralPath $archive) { throw "Refusing to overwrite: $archive" }
foreach ($source in @($data, $state)) {
    if ($archive.StartsWith($source.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Backup output must be outside DATA_DIR and STATE_DIR.'
    }
}

$temp = Join-Path ([IO.Path]::GetTempPath()) ("nodrive-backup-" + [Guid]::NewGuid())
$zip = Join-Path $temp 'nodrive.zip'
$staged = "$archive.tmp"
try {
    New-Item -ItemType Directory -Path (Join-Path $temp 'data') | Out-Null
    # Copy children explicitly so hidden files such as metadata are included.
    Get-ChildItem -Force -LiteralPath $data | Copy-Item -Destination (Join-Path $temp 'data') -Recurse -Force
    if (-not $state.Equals($data, [StringComparison]::OrdinalIgnoreCase)) {
        New-Item -ItemType Directory -Path (Join-Path $temp 'state') | Out-Null
        Get-ChildItem -Force -LiteralPath $state | Copy-Item -Destination (Join-Path $temp 'state') -Recurse -Force
    }
    @("NoDrive backup", "Created UTC: $([DateTime]::UtcNow.ToString('o'))",
      'data/ contains DATA_DIR; state/ is present only when STATE_DIR differed.') |
        Set-Content -LiteralPath (Join-Path $temp 'README.txt') -Encoding UTF8
    Compress-Archive -Path (Join-Path $temp '*') -DestinationPath $zip -CompressionLevel Optimal
    # Encrypt into a temporary name, then rename, so a failure never leaves a truncated archive.
    # Only native calls set $LASTEXITCODE, so it is checked inside the branches that run gpg.
    if ($Recipient) {
        & $gpg.Source --batch --yes --trust-model always --encrypt --recipient $Recipient --output $staged $zip
        if ($LASTEXITCODE -ne 0) { throw "gpg failed with exit code $LASTEXITCODE" }
    } elseif ($PassphraseFile) {
        & $gpg.Source --batch --yes --symmetric --cipher-algo AES256 --passphrase-file $PassphraseFile --output $staged $zip
        if ($LASTEXITCODE -ne 0) { throw "gpg failed with exit code $LASTEXITCODE" }
    } else {
        Copy-Item -LiteralPath $zip -Destination $staged
    }
    Move-Item -LiteralPath $staged -Destination $archive
    (Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash.ToLowerInvariant() |
        Set-Content -LiteralPath "$archive.sha256" -Encoding ASCII
    Write-Output "Backup created: $archive"
    if (-not $Recipient -and -not $PassphraseFile) {
        Write-Warning 'Backup was not encrypted. Deployment rules require an encrypted copy stored off this host.'
    }
} finally {
    if (Test-Path -LiteralPath $staged) { Remove-Item -LiteralPath $staged -Force }
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
