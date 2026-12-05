$ErrorActionPreference = 'Stop'
$root = (Get-Location).Path
$tmp = Join-Path $env:TEMP ("nd-412-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
$data = Join-Path $tmp 'data'
$state = Join-Path $tmp 'state'
New-Item -ItemType Directory -Force -Path $data, $state | Out-Null

$env:DATA_DIR = $data
$env:STATE_DIR = $state
$env:LISTEN_ADDR = 'localhost:1401'
$env:NODRIVE_PASSWORD = 'verify-password'

Push-Location (Join-Path $root 'server-rs')
$proc = Start-Process -FilePath 'cargo' -ArgumentList 'run', '--release' -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $tmp 'out.log') -RedirectStandardError (Join-Path $tmp 'err.log')
Pop-Location

function Cleanup {
    if ($proc -and -not $proc.HasExited) {
        Get-NetTCPConnection -LocalPort 1401 -State Listen -ErrorAction SilentlyContinue |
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
    $base = 'http://localhost:1401'
    $ready = $false
    foreach ($i in 1..60) {
        try { Invoke-RestMethod "$base/api/health" -TimeoutSec 3 | Out-Null; $ready = $true; break }
        catch { Start-Sleep -Milliseconds 700 }
    }
    if (-not $ready) { throw "server never became ready. err: $(Get-Content (Join-Path $tmp 'err.log') -Raw)" }

    $login = Invoke-RestMethod "$base/api/login" -Method Post -ContentType 'application/json' -Body '{"password":"verify-password"}' -TimeoutSec 10
    $auth = @{ Authorization = "Bearer $($login.token)" }

    $h = $auth.Clone(); $h['If-None-Match'] = '*'
    $put = Invoke-RestMethod "$base/api/v1/files/probe.txt" -Method Put -Headers $h -Body 'hello' -TimeoutSec 10
    $version = $put.version
    Write-Host "UPLOADED version=$version"

    # 1. stale If-Match must be refused with 412
    $stale = [string]([int]$version - 1)
    $h2 = $auth.Clone(); $h2['If-Match'] = '"' + $stale + '"'
    $code = StatusOf { Invoke-RestMethod "$base/api/v1/files/probe.txt" -Method Delete -Headers $h2 -TimeoutSec 10 }
    Write-Host "STALE_DELETE=$code"
    if ($code -ne 412) { throw "expected 412 for stale If-Match, got $code" }

    # 2. current If-Match succeeds
    $h3 = $auth.Clone(); $h3['If-Match'] = '"' + $version + '"'
    Invoke-RestMethod "$base/api/v1/files/probe.txt" -Method Delete -Headers $h3 -TimeoutSec 10 | Out-Null
    Write-Host "CURRENT_DELETE=200"

    # 3. repeating the same delete is what the stuck client was doing every cycle
    $code = StatusOf { Invoke-RestMethod "$base/api/v1/files/probe.txt" -Method Delete -Headers $h3 -TimeoutSec 10 }
    Write-Host "REPEAT_DELETE=$code"
    if ($code -ne 412 -and $code -ne 404) { throw "expected 412 or 404 for repeated delete, got $code" }

    # 4. folder delete with a stale version behaves the same way
    Invoke-RestMethod "$base/api/v1/folders" -Method Post -Headers $auth -ContentType 'application/json' -Body '{"path":"dir"}' -TimeoutSec 10 | Out-Null
    $man = Invoke-RestMethod "$base/api/v1/manifest" -Headers $auth -TimeoutSec 10
    $dirVersion = $man.directories.'dir'.version
    $h4 = $auth.Clone(); $h4['If-Match'] = '"' + [string]([int]$dirVersion - 1) + '"'
    $code = StatusOf { Invoke-RestMethod "$base/api/v1/folders?path=dir" -Method Delete -Headers $h4 -TimeoutSec 10 }
    Write-Host "STALE_FOLDER_DELETE=$code"
    if ($code -ne 412) { throw "expected 412 for stale folder If-Match, got $code" }

    Write-Host 'VERIFY_OK'
} finally {
    Cleanup
}
