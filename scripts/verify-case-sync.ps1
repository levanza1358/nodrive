$ErrorActionPreference = 'Stop'
$root = (Get-Location).Path
$tmp = Join-Path $env:TEMP ("nd-spell-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
$data = Join-Path $tmp 'data'
$state = Join-Path $tmp 'state'
New-Item -ItemType Directory -Force -Path $data, $state | Out-Null

$env:DATA_DIR = $data
$env:STATE_DIR = $state
$env:LISTEN_ADDR = 'localhost:1403'
$env:NODRIVE_PASSWORD = 'verify-password'

Push-Location (Join-Path $root 'server-rs')
$proc = Start-Process -FilePath 'cargo' -ArgumentList 'run', '--release' -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $tmp 'out.log') -RedirectStandardError (Join-Path $tmp 'err.log')
Pop-Location

function Cleanup {
    if ($proc -and -not $proc.HasExited) {
        Get-NetTCPConnection -LocalPort 1403 -State Listen -ErrorAction SilentlyContinue |
            ForEach-Object { Stop-Process -Id $_.OwningProcess -Force -ErrorAction SilentlyContinue }
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

try {
    $base = 'http://localhost:1403'
    $ready = $false
    foreach ($i in 1..60) {
        try { Invoke-RestMethod "$base/api/health" -TimeoutSec 3 | Out-Null; $ready = $true; break }
        catch { Start-Sleep -Milliseconds 700 }
    }
    if (-not $ready) { throw "server never became ready. err: $(Get-Content (Join-Path $tmp 'err.log') -Raw)" }

    $login = Invoke-RestMethod "$base/api/login" -Method Post -ContentType 'application/json' -Body '{"password":"verify-password"}' -TimeoutSec 10
    $auth = @{ Authorization = "Bearer $($login.token)" }

    # A folder and a file created with one spelling, then re-spelled the way a Windows client sees them.
    $h = $auth.Clone(); $h['If-None-Match'] = '*'
    $put = Invoke-RestMethod "$base/api/v1/files/box/note.txt" -Method Put -Headers $h -Body 'payload' -TimeoutSec 10
    $hash = $put.hash
    Write-Host "UPLOADED box/note.txt hash=$($hash.Substring(0,12))"

    $dirVersion = (Invoke-RestMethod "$base/api/v1/manifest" -Headers $auth -TimeoutSec 10).directories.'box'.version
    $body = @{ from = 'box'; to = 'Box'; version = $dirVersion } | ConvertTo-Json -Compress
    $renamedDir = Invoke-RestMethod "$base/api/v1/rename" -Method Post -Headers $auth -ContentType 'application/json' -Body $body -TimeoutSec 10
    Write-Host "FOLDER_RECASED=$($renamedDir.to)"

    $man = Invoke-RestMethod "$base/api/v1/manifest" -Headers $auth -TimeoutSec 10
    $fileKeys = $man.files.psobject.Properties.Name
    if ($fileKeys -ccontains 'box/note.txt') { throw 'child kept the old parent spelling' }
    if (-not ($fileKeys -ccontains 'Box/note.txt')) { throw 'child was not re-keyed under the new parent spelling' }
    if (-not (Test-Path (Join-Path $data 'Box\note.txt'))) { throw 'file did not move on disk' }
    Write-Host 'CHILD_REKEYED=Box/note.txt'

    # Content identity is the hash, so a re-spelling must not change it.
    if ($man.files.'Box/note.txt'.hash -ne $hash) { throw 'hash changed during the re-spelling' }
    Write-Host 'HASH_STABLE=yes'

    # The rename is published as one change carrying both spellings, which is what the client
    # applies locally instead of a delete plus download.
    $changes = (Invoke-RestMethod "$base/api/v1/changes?after=0" -Headers $auth -TimeoutSec 10).changes
    $rename = $changes | Where-Object { $_.action -eq 'rename' } | Select-Object -Last 1
    if (-not $rename) { throw 'no rename change was published' }
    if ($rename.from -ne 'box' -or $rename.path -ne 'Box') { throw "rename change is wrong: $($rename | ConvertTo-Json -Compress)" }
    Write-Host "RENAME_CHANGE=$($rename.from)->$($rename.path)"

    # Reading and deleting still work through any spelling of the stored path.
    $h2 = $auth.Clone(); $h2['If-Match'] = '"' + $man.files.'Box/note.txt'.version + '"'
    $content = Invoke-RestMethod "$base/api/v1/files/BOX/NOTE.TXT" -Headers $auth -TimeoutSec 10
    if ($content -ne 'payload') { throw "read under another case returned '$content'" }
    Write-Host 'READ_ANY_CASE=ok'

    Invoke-RestMethod "$base/api/v1/files/bOx/nOte.txt" -Method Delete -Headers $h2 -TimeoutSec 10 | Out-Null
    $man = Invoke-RestMethod "$base/api/v1/manifest" -Headers $auth -TimeoutSec 10
    if (-not $man.files.'Box/note.txt'.deleted) { throw 'delete under another case did not reach the stored entry' }
    Write-Host 'DELETE_ANY_CASE=ok'

    Write-Host 'VERIFY_OK'
} finally {
    Cleanup
}
