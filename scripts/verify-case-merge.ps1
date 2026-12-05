$ErrorActionPreference = 'Stop'
$root = (Get-Location).Path
$tmp = Join-Path $env:TEMP ("nd-merge-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
$data = Join-Path $tmp 'data'
$state = Join-Path $tmp 'state'
New-Item -ItemType Directory -Force -Path $data, $state | Out-Null

$env:DATA_DIR = $data
$env:STATE_DIR = $state
$env:LISTEN_ADDR = 'localhost:1404'
$env:NODRIVE_PASSWORD = 'verify-password'
$base = 'http://localhost:1404'

function Start-Server {
    Push-Location (Join-Path $root 'server-rs')
    $p = Start-Process -FilePath 'cargo' -ArgumentList 'run', '--release' -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $tmp ("out-" + (Get-Random) + ".log")) `
        -RedirectStandardError (Join-Path $tmp ("err-" + (Get-Random) + ".log"))
    Pop-Location
    foreach ($i in 1..60) {
        try { Invoke-RestMethod "$base/api/health" -TimeoutSec 3 | Out-Null; return $p }
        catch { Start-Sleep -Milliseconds 700 }
    }
    throw "server never became ready: $(Get-ChildItem $tmp -Filter 'err-*.log' | Get-Content -Raw)"
}

function Stop-Server($p) {
    Get-NetTCPConnection -LocalPort 1404 -State Listen -ErrorAction SilentlyContinue |
        ForEach-Object { Stop-Process -Id $_.OwningProcess -Force -ErrorAction SilentlyContinue }
    if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 900
}

# PowerShell's JSON parser rejects objects that hold two keys differing only by case, which is
# exactly what a legacy duplicate looks like. Assertions therefore run through Python.
$checker = @'
import json, sys, os
state, data = sys.argv[1], sys.argv[2]
d = json.load(open(state, encoding='utf-8'))
files, dirs = d['files'], d['directories']
print('DIRS=' + ','.join(sorted(dirs)))
print('FILES=' + ','.join(sorted(files)))
def fail(msg):
    print('FAILED: ' + msg); sys.exit(1)
# On a case-insensitive volume both spellings already name one file, so the stale alias is dropped
# and only the surviving entry remains; on a case-sensitive one the two files differ and both stay.
insensitive = os.path.exists(os.path.join(data, 'NOTE.TXT'))
print('CASE_INSENSITIVE=%d' % insensitive)
if 'test' in dirs: fail('duplicate directory spelling survived')
if 'Test' not in dirs: fail('surviving directory was dropped')
if 'test/b.txt' in files: fail('child kept the redundant parent spelling')
if 'Test/b.txt' not in files: fail('child was not moved to the surviving spelling')
if 'Test/a.txt' not in files: fail('existing child was lost')
if 'note.txt' in files: fail('identical-content twin survived')
if 'Note.txt' not in files: fail('kept file was dropped')
if insensitive:
    if 'other.txt' in files: fail('alias with a conflicting hash survived on a case-insensitive volume')
elif 'other.txt' not in files:
    # Conflicting content is never discarded automatically on a case-sensitive volume.
    fail('conflicting entries were discarded')
for rel, want in [('Test/a.txt', 'alpha'), ('Test/b.txt', 'bravo'), ('Note.txt', 'same'), ('Other.txt', 'conflict')]:
    p = os.path.join(data, *rel.split('/'))
    got = open(p, encoding='utf-8').read()
    if got != want: fail('%s content is %r, want %r' % (rel, got, want))
print('CHECKS_OK')
'@

$injector = @'
import json, sys
p = sys.argv[1]
d = json.load(open(p, encoding='utf-8'))
kept = d['files']['Note.txt']
d['directories']['test'] = {"version": "9000", "modified_at": "2026-01-01T00:00:00Z"}
d['files']['test/b.txt'] = {"version": "9001", "hash": "beef", "size": 5, "modified_at": "2026-01-01T00:00:00Z"}
d['files']['note.txt'] = {"version": "9002", "hash": kept['hash'], "size": kept['size'], "modified_at": "2026-01-01T00:00:00Z"}
d['files']['other.txt'] = {"version": "9004", "hash": "bbbb", "size": 4, "modified_at": "2026-01-01T00:00:00Z"}
json.dump(d, open(p, 'w', encoding='utf-8'), indent=1)
'@

$proc = $null
try {
    $proc = Start-Server
    $login = Invoke-RestMethod "$base/api/login" -Method Post -ContentType 'application/json' -Body '{"password":"verify-password"}' -TimeoutSec 10
    $auth = @{ Authorization = "Bearer $($login.token)" }
    $h = $auth.Clone(); $h['If-None-Match'] = '*'
    Invoke-RestMethod "$base/api/v1/files/Test/a.txt" -Method Put -Headers $h -Body 'alpha' -TimeoutSec 10 | Out-Null
    Invoke-RestMethod "$base/api/v1/files/Note.txt" -Method Put -Headers $h -Body 'same' -TimeoutSec 10 | Out-Null
    Invoke-RestMethod "$base/api/v1/files/Other.txt" -Method Put -Headers $h -Body 'conflict' -TimeoutSec 10 | Out-Null
    Write-Host 'SEEDED Test/a.txt Note.txt Other.txt'
    Stop-Server $proc; $proc = $null

    Set-Content -Path (Join-Path $tmp 'inject.py') -Value $injector -Encoding UTF8
    & python (Join-Path $tmp 'inject.py') (Join-Path $state 'state.json')
    if ($LASTEXITCODE -ne 0) { throw 'injection failed' }
    Set-Content -Path (Join-Path $data 'Test\b.txt') -Value 'bravo' -NoNewline
    Write-Host 'INJECTED duplicate directory, identical twin, conflicting twin'

    $proc = Start-Server
    Stop-Server $proc; $proc = $null

    Set-Content -Path (Join-Path $tmp 'check.py') -Value $checker -Encoding UTF8
    & python (Join-Path $tmp 'check.py') (Join-Path $state 'state.json') $data
    if ($LASTEXITCODE -ne 0) { throw 'merge assertions failed' }

    Write-Host 'VERIFY_OK'
} finally {
    Stop-Server $proc
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
