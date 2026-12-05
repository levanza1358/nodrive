$ErrorActionPreference = 'Stop'
$root = (Get-Location).Path
$tmp = Join-Path $env:TEMP ("nd-trash-" + [guid]::NewGuid().ToString('N').Substring(0,8))
$data = Join-Path $tmp 'data'
$state = Join-Path $tmp 'state'
New-Item -ItemType Directory -Force -Path $data, $state | Out-Null

$env:DATA_DIR = $data
$env:STATE_DIR = $state
$env:LISTEN_ADDR = 'localhost:1399'
$env:NODRIVE_PASSWORD = 'verify-password'

Push-Location (Join-Path $root 'server-rs')
$proc = Start-Process -FilePath 'cargo' -ArgumentList 'run', '--release' -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $tmp 'out.log') -RedirectStandardError (Join-Path $tmp 'err.log')
Pop-Location

function Cleanup {
    if ($proc -and -not $proc.HasExited) {
        Get-NetTCPConnection -LocalPort 1399 -State Listen -ErrorAction SilentlyContinue |
            ForEach-Object { Stop-Process -Id $_.OwningProcess -Force -ErrorAction SilentlyContinue }
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

try {
    $base = 'http://localhost:1399'
    $ready = $false
    foreach ($i in 1..60) {
        try {
            $h = Invoke-RestMethod "$base/api/health" -TimeoutSec 3
            $ready = $true
            break
        } catch { Start-Sleep -Milliseconds 700 }
    }
    if (-not $ready) { throw "server never became ready. err: $(Get-Content (Join-Path $tmp 'err.log') -Raw)" }

    $login = Invoke-RestMethod "$base/api/login" -Method Post -ContentType 'application/json' -Body '{"password":"verify-password"}' -TimeoutSec 10
    $auth = @{ Authorization = "Bearer $($login.token)" }

    # build test/inner/{a,b}.txt plus one standalone deleted file
    Invoke-RestMethod "$base/api/v1/folders" -Method Post -Headers $auth -ContentType 'application/json' -Body '{"path":"test"}' -TimeoutSec 10 | Out-Null
    Invoke-RestMethod "$base/api/v1/folders" -Method Post -Headers $auth -ContentType 'application/json' -Body '{"path":"test/inner"}' -TimeoutSec 10 | Out-Null
    foreach ($f in @('test/a.txt', 'test/inner/b.txt', 'loose.txt')) {
        $h2 = $auth.Clone(); $h2['If-None-Match'] = '*'
        Invoke-RestMethod "$base/api/v1/files/$f" -Method Put -Headers $h2 -Body "content of $f" -TimeoutSec 10 | Out-Null
    }

    # delete loose.txt explicitly
    $man = Invoke-RestMethod "$base/api/v1/manifest" -Headers $auth -TimeoutSec 10
    $h3 = $auth.Clone(); $h3['If-Match'] = '"' + $man.files.'loose.txt'.version + '"'
    Invoke-RestMethod "$base/api/v1/files/loose.txt" -Method Delete -Headers $h3 -TimeoutSec 10 | Out-Null

    # delete folder test
    $h4 = $auth.Clone(); $h4['If-Match'] = '"' + $man.directories.'test'.version + '"'
    Invoke-RestMethod "$base/api/v1/folders?path=test" -Method Delete -Headers $h4 -TimeoutSec 30 | Out-Null

    $trash = Invoke-RestMethod "$base/api/recycle" -Headers $auth -TimeoutSec 10
    $entries = @($trash.files)
    Write-Host "TRASH_COUNT=$($entries.Count)"
    foreach ($e in $entries) { Write-Host ("  entry path={0} is_directory={1}" -f $e.path, $e.is_directory) }
    if ($entries.Count -ne 2) { throw "expected 2 trash entries (folder + loose file), got $($entries.Count)" }
    if (-not ($entries | Where-Object { $_.path -eq 'test' -and $_.is_directory })) { throw 'folder "test" missing from trash' }
    if ($entries | Where-Object { $_.path -like 'test/*' }) { throw 'children leaked into trash listing' }

    if (Test-Path (Join-Path $data 'test')) { throw 'folder still on disk after delete' }

    Invoke-RestMethod "$base/api/recycle" -Method Post -Headers $auth -ContentType 'application/json' -Body '{"path":"test"}' -TimeoutSec 30 | Out-Null
    foreach ($f in @('test\a.txt', 'test\inner\b.txt')) {
        $p = Join-Path $data $f
        if (-not (Test-Path $p)) { throw "$f not restored" }
        Write-Host ("  restored {0} -> {1}" -f $f, (Get-Content $p -Raw))
    }
    $listing = Invoke-RestMethod "$base/api/files/list?path=test" -Headers $auth -TimeoutSec 10
    Write-Host "LISTING_AFTER_RESTORE=$(($listing.files | ForEach-Object { $_.name }) -join ',')"

    $trash2 = Invoke-RestMethod "$base/api/recycle" -Headers $auth -TimeoutSec 10
    $left = @($trash2.files)
    Write-Host "TRASH_AFTER_RESTORE=$($left.Count)"
    if ($left | Where-Object { $_.path -eq 'test' }) { throw 'restored folder still listed in trash' }

    # purge the folder permanently this time
    $man2 = Invoke-RestMethod "$base/api/v1/manifest" -Headers $auth -TimeoutSec 10
    $h5 = $auth.Clone(); $h5['If-Match'] = '"' + $man2.directories.'test'.version + '"'
    Invoke-RestMethod "$base/api/v1/folders?path=test" -Method Delete -Headers $h5 -TimeoutSec 30 | Out-Null
    Invoke-RestMethod "$base/api/recycle?path=test" -Method Delete -Headers $auth -TimeoutSec 30 | Out-Null
    $trash3 = Invoke-RestMethod "$base/api/recycle" -Headers $auth -TimeoutSec 10
    $after = @($trash3.files)
    Write-Host "TRASH_AFTER_PURGE=$($after.Count)"
    if ($after | Where-Object { $_.path -eq 'test' }) { throw 'purged folder still in trash' }
    $blobs = @(Get-ChildItem (Join-Path $state 'versions') -ErrorAction SilentlyContinue)
    Write-Host "VERSION_BLOBS_LEFT=$($blobs.Count)"

    Write-Host 'VERIFY_OK'
} finally {
    Cleanup
}
