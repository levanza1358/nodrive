$ErrorActionPreference = 'Stop'
$root = (Get-Location).Path
$tmp = Join-Path $env:TEMP ("nd-case-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
$data = Join-Path $tmp 'data'
$state = Join-Path $tmp 'state'
New-Item -ItemType Directory -Force -Path $data, $state | Out-Null

$env:DATA_DIR = $data
$env:STATE_DIR = $state
$env:LISTEN_ADDR = 'localhost:1402'
$env:NODRIVE_PASSWORD = 'verify-password'

Push-Location (Join-Path $root 'server-rs')
$proc = Start-Process -FilePath 'cargo' -ArgumentList 'run', '--release' -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $tmp 'out.log') -RedirectStandardError (Join-Path $tmp 'err.log')
Pop-Location

function Cleanup {
    if ($proc -and -not $proc.HasExited) {
        Get-NetTCPConnection -LocalPort 1402 -State Listen -ErrorAction SilentlyContinue |
            ForEach-Object { Stop-Process -Id $_.OwningProcess -Force -ErrorAction SilentlyContinue }
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

function StatusOf($block) {
    try { & $block | Out-Null; return 200 }
    catch { return [int]$_.Exception.Response.StatusCode }
}

try {
    $base = 'http://localhost:1402'
    $ready = $false
    foreach ($i in 1..60) {
        try { Invoke-RestMethod "$base/api/health" -TimeoutSec 3 | Out-Null; $ready = $true; break }
        catch { Start-Sleep -Milliseconds 700 }
    }
    if (-not $ready) { throw "server never became ready. err: $(Get-Content (Join-Path $tmp 'err.log') -Raw)" }

    $login = Invoke-RestMethod "$base/api/login" -Method Post -ContentType 'application/json' -Body '{"password":"verify-password"}' -TimeoutSec 10
    $auth = @{ Authorization = "Bearer $($login.token)" }

    $h = $auth.Clone(); $h['If-None-Match'] = '*'
    $put = Invoke-RestMethod "$base/api/v1/files/Other.zip" -Method Put -Headers $h -Body 'payload' -TimeoutSec 10
    $version = $put.version
    Write-Host "UPLOADED Other.zip version=$version"

    # 1. a PUT under a different case is funnelled to the stored spelling instead of creating a
    #    second entry that a Windows client could never hold on disk.
    $h2 = $auth.Clone(); $h2['If-Match'] = '"' + $version + '"'
    $put2 = Invoke-RestMethod "$base/api/v1/files/other.zip" -Method Put -Headers $h2 -Body 'payload2' -TimeoutSec 10
    Write-Host "CANONICAL_PUT=$($put2.path)"
    if ($put2.path -ne 'Other.zip') { throw "expected PUT to canonicalize to Other.zip, got $($put2.path)" }
    if ((Get-ChildItem $data -File).Count -ne 1) { throw 'a second spelling was written to disk' }
    $version = $put2.version

    # 2. an explicit case-only rename moves both the state key and the file on disk
    $body = @{ from = 'Other.zip'; to = 'OTHER.zip'; version = $version } | ConvertTo-Json -Compress
    $renamed = Invoke-RestMethod "$base/api/v1/rename" -Method Post -Headers $auth -ContentType 'application/json' -Body $body -TimeoutSec 10
    Write-Host "RENAMED=$($renamed.to) version=$($renamed.version)"
    $man = Invoke-RestMethod "$base/api/v1/manifest" -Headers $auth -TimeoutSec 10
    # PowerShell property lookup ignores case, so compare the raw key names instead.
    $keys = $man.files.psobject.Properties.Name
    if ($keys -ccontains 'Other.zip') { throw 'old spelling survived the case rename' }
    if (-not ($keys -ccontains 'OTHER.zip')) { throw 'renamed entry is missing' }
    if ($man.files.'OTHER.zip'.deleted) { throw 'renamed entry is tombstoned' }
    $onDisk = (Get-ChildItem $data -File).Name
    if ($onDisk -ne 'OTHER.zip') { throw "disk still holds $onDisk" }
    $version = $renamed.version

    # 3. a rename onto a name already used under another case is refused
    $h3 = $auth.Clone(); $h3['If-None-Match'] = '*'
    Invoke-RestMethod "$base/api/v1/files/Taken.txt" -Method Put -Headers $h3 -Body 'x' -TimeoutSec 10 | Out-Null
    $body = @{ from = 'OTHER.zip'; to = 'taken.txt'; version = $version } | ConvertTo-Json -Compress
    $code = StatusOf { Invoke-RestMethod "$base/api/v1/rename" -Method Post -Headers $auth -ContentType 'application/json' -Body $body -TimeoutSec 10 }
    Write-Host "CASE_COLLISION=$code"
    if ($code -ne 412) { throw "expected 412 for a case collision, got $code" }

    # 4. deleting through any spelling reaches the stored entry
    $h4 = $auth.Clone(); $h4['If-Match'] = '"' + $version + '"'
    $code = StatusOf { Invoke-RestMethod "$base/api/v1/files/other.zip" -Method Delete -Headers $h4 -TimeoutSec 10 }
    Write-Host "CASE_INSENSITIVE_DELETE=$code"
    if ($code -ne 200) { throw "expected 200 for a case-insensitive delete, got $code" }
    $man = Invoke-RestMethod "$base/api/v1/manifest" -Headers $auth -TimeoutSec 10
    if (-not $man.files.'OTHER.zip'.deleted) { throw 'OTHER.zip should be tombstoned after delete' }
    Write-Host 'TOMBSTONED=OTHER.zip'

    Write-Host 'VERIFY_OK'
} finally {
    Cleanup
}
