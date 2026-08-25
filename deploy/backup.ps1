[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Output,
    [string]$DataDir = $(if ($env:DATA_DIR) { $env:DATA_DIR } else { '.\data' }),
    [string]$StateDir = $(if ($env:STATE_DIR) { $env:STATE_DIR } else { $DataDir })
)
$ErrorActionPreference = 'Stop'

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
    Compress-Archive -Path (Join-Path $temp '*') -DestinationPath $archive -CompressionLevel Optimal
    (Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash.ToLowerInvariant() |
        Set-Content -LiteralPath "$archive.sha256" -Encoding ASCII
    Write-Output "Backup created: $archive"
} finally {
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
