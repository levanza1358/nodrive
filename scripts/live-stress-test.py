#!/usr/bin/env python3
"""End-to-end stress test against a live NoDrive server and the installed desktop client.

The desktop client is the real one: it watches SYNC_DIR and reconciles on its own schedule. This
script plays the second device through the HTTP API, then compares both trees with the server
manifest. Everything it creates lives under a single PREFIX folder that it removes at the end.

  NODRIVE_URL=https://... NODRIVE_PASSWORD=... python -I scripts/live-stress-test.py
"""
import hashlib
import json
import os
import random
import secrets
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

BASE = os.environ["NODRIVE_URL"].rstrip("/")
SYNC = os.environ["SYNC_DIR"]
PASSWORD = os.environ["NODRIVE_PASSWORD"]
PREFIX = "_stress-" + time.strftime("%H%M%S") + "-" + secrets.token_hex(2)
TOKEN = ""
CLIENT_SETTLE = float(os.environ.get("CLIENT_SETTLE", "25"))
_failures = []


def enc(path):
    return urllib.parse.quote(path, safe="")


def api(method, target, body=None, headers=None):
    data = body if isinstance(body, bytes) else (json.dumps(body).encode() if body is not None else None)
    req = urllib.request.Request(BASE + target, data=data, method=method)
    if TOKEN:
        req.add_header("Authorization", "Bearer " + TOKEN)
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        with urllib.request.urlopen(req, timeout=120) as r:
            raw = r.read()
            return r.status, raw
    except urllib.error.HTTPError as e:
        return e.code, e.read()


def manifest():
    code, raw = api("GET", "/api/v1/manifest")
    assert code == 200, f"manifest -> {code}: {raw[:200]}"
    m = json.loads(raw)
    files = {p: v for p, v in (m.get("files") or {}).items() if not v.get("deleted")}
    dirs = {p for p, v in (m.get("directories") or {}).items() if not v.get("deleted")}
    return files, dirs


def push(local_path, content):
    """Create or overwrite a file on the server (this script acts as the second device)."""
    rel = f"{PREFIX}/{local_path}"
    code, raw = api("PUT", f"/api/v1/files/{enc(rel)}", content, {"If-None-Match": "*"})
    if code in (200, 201):
        return
    if code == 412:
        files, _ = manifest()
        ver = files[rel]["version"]
        code, raw = api("PUT", f"/api/v1/files/{enc(rel)}", content, {"If-Match": f'"{ver}"'})
    assert code == 200, f"push {rel} -> {code}: {raw[:300]}"


def remove(rel):
    files, _ = manifest()
    if rel not in files:
        return
    code, raw = api("DELETE", f"/api/v1/files/{enc(rel)}", None, {"If-Match": f'"{files[rel]["version"]}"'})
    assert code in (200, 204), f"delete {rel} -> {code}: {raw[:200]}"


def move(src, dst):
    files, dirs = manifest()
    if src in files:
        ver = files[src]["version"]
    else:
        # A folder's version comes from the raw manifest, which keeps tombstones too.
        raw = json.loads(api("GET", "/api/v1/manifest")[1])
        ver = (raw.get("directories") or {}).get(src, {}).get("version")
    code, raw = api("POST", "/api/v1/rename", {"from": src, "to": dst, "version": ver})
    assert code == 200, f"rename {src} -> {dst}: {code} {raw[:200]}"


def tree(root):
    out = {}
    for base, _, names in os.walk(root):
        for name in names:
            full = os.path.join(base, name)
            rel = os.path.relpath(full, root).replace("\\", "/")
            with open(full, "rb") as f:
                out[rel] = hashlib.sha256(f.read()).hexdigest()
    return out


def wait_client(folder_rel, want_hash=None, gone=False, timeout=CLIENT_SETTLE):
    path = os.path.join(SYNC, folder_rel)
    deadline = time.time() + timeout
    while time.time() < deadline:
        exists = os.path.isfile(path)
        if gone and not exists:
            return True
        if exists and want_hash is None:
            return True
        if exists and hashlib.sha256(open(path, "rb").read()).hexdigest() == want_hash:
            return True
        time.sleep(0.5)
    return False


def check(name, ok, detail=""):
    print(("PASS " if ok else "FAIL ") + name + (("  " + detail) if detail and not ok else ""))
    if not ok:
        _failures.append(name)


def converge(timeout=90):
    """Wait until the client tree and the server manifest hold the same files with the same bytes."""
    deadline = time.time() + timeout
    last = ""
    while time.time() < deadline:
        local = {p: h for p, h in tree(SYNC).items() if p.startswith(PREFIX + "/")}
        remote = {p: v["hash"] for p, v in manifest()[0].items() if p.startswith(PREFIX + "/")}
        if local == remote:
            return True, ""
        missing = sorted(set(remote) - set(local))
        extra = sorted(set(local) - set(remote))
        diff = sorted(p for p in set(local) & set(remote) if local[p] != remote[p])
        last = f"missing={missing[:3]} extra={extra[:3]} differ={diff[:3]}"
        time.sleep(1)
    return False, last


code, raw = api("POST", "/api/login", {"password": PASSWORD})
assert code == 200, f"login -> {code}"
TOKEN = json.loads(raw)["token"]
os.makedirs(os.path.join(SYNC, PREFIX), exist_ok=True)

print(f"== live stress against {BASE}, prefix {PREFIX}")
# Everything the client logs from here on belongs to this run; earlier lines are another run's
# cleanup and would otherwise be reported as findings against this one.
_log_path = os.path.join(os.environ.get("LOCALAPPDATA", ""), "NoDrive", "nodrive.log")
log_start = len(open(_log_path, encoding="utf-8", errors="replace").readlines()) if os.path.isfile(_log_path) else 0

# 1. Client -> server: many files, nested folders, an empty folder, a large one.
sizes = [0, 1, 1024, 65536, 262144, 1024 * 1024, 5 * 1024 * 1024]
made = {}
for i, size in enumerate(sizes):
    rel = f"{PREFIX}/bulk/f{i:02d}.bin"
    data = secrets.token_bytes(size)
    full = os.path.join(SYNC, rel)
    os.makedirs(os.path.dirname(full), exist_ok=True)
    with open(full, "wb") as f:
        f.write(data)
    made[rel] = hashlib.sha256(data).hexdigest()
os.makedirs(os.path.join(SYNC, PREFIX, "empty-dir"), exist_ok=True)
ok, detail = converge()
check("client uploads upload to the server and match byte for byte", ok, detail)
files, dirs = manifest()
check("an empty folder created locally reaches the server", f"{PREFIX}/empty-dir" in dirs)

# 2. Server -> client: create, edit, rename file, rename folder, delete.
push("remote/new.txt", b"from the other device")
push("remote/edited.txt", b"first")
files, _ = manifest()
ver = files[f"{PREFIX}/remote/edited.txt"]["version"]
code, _ = api("PUT", f"/api/v1/files/{enc(PREFIX + '/remote/edited.txt')}", b"second", {"If-Match": f'"{ver}"'})
check("a remote edit is accepted", code == 200, str(code))
push("tree/one.txt", b"one")
push("tree/two.txt", b"two")
push("gone.txt", b"bye")
ok = wait_client(f"{PREFIX}/remote/new.txt")
check("a remote create lands on the client", ok)
ok = wait_client(f"{PREFIX}/remote/edited.txt", hashlib.sha256(b"second").hexdigest())
check("a remote edit lands on the client", ok)
move(f"{PREFIX}/remote/edited.txt", f"{PREFIX}/remote/renamed.txt")
ok = wait_client(f"{PREFIX}/remote/renamed.txt", hashlib.sha256(b"second").hexdigest())
check("a remote file move lands on the client", ok)
move(f"{PREFIX}/tree", f"{PREFIX}/tree-moved")
ok = wait_client(f"{PREFIX}/tree-moved/one.txt", hashlib.sha256(b"one").hexdigest()) and wait_client(
    f"{PREFIX}/tree-moved/two.txt", hashlib.sha256(b"two").hexdigest()
)
check("a remote folder move carries every child", ok)
remove(f"{PREFIX}/gone.txt")
ok = wait_client(f"{PREFIX}/gone.txt", gone=True)
check("a remote delete removes the local file", ok)
ok, detail = converge()
check("both sides converge after the remote batch", ok, detail)

# 3. Conflict: edit the same file on both sides at once. Nothing may be lost.
rel = f"{PREFIX}/conflict.txt"
push("conflict.txt", b"both start here")
ok = wait_client(rel, hashlib.sha256(b"both start here").hexdigest())
check("conflict fixture reaches the client", ok)
files, _ = manifest()
ver = files[rel]["version"]
with open(os.path.join(SYNC, rel), "wb") as f:
    f.write(b"edited on this pc")
code, _ = api("PUT", f"/api/v1/files/{enc(rel)}", b"edited on the other pc", {"If-Match": f'"{ver}"'})
check("the competing remote edit is accepted", code == 200, str(code))
local_now = None
deadline = time.time() + CLIENT_SETTLE
while time.time() < deadline:
    local_now = tree(SYNC)
    if local_now.get(rel) == hashlib.sha256(b"edited on the other pc").hexdigest():
        break
    time.sleep(0.5)
check("the client adopts the committed remote edit", local_now.get(rel) == hashlib.sha256(b"edited on the other pc").hexdigest())
preserved = [p for p, h in local_now.items() if p.startswith(PREFIX) and h == hashlib.sha256(b"edited on this pc").hexdigest()]
check("the local edit survives as its own copy", len(preserved) == 1, str(preserved))
files, _ = manifest()
# A preserved copy holds the bytes of the file it came from. Announcing it as a move of that file
# deletes the original name on the server, and every other device then deletes the file locally.
# It has to arrive as a new file instead, with the original untouched.
check(
    "the preserved copy does not consume the file it was copied from",
    files.get(rel, {}).get("hash") == hashlib.sha256(b"edited on the other pc").hexdigest(),
    str(files.get(rel)),
)
check(
    "the preserved copy reaches the server as its own file",
    len([p for p, v in files.items() if p.startswith(PREFIX) and v.get("hash") == hashlib.sha256(b"edited on this pc").hexdigest()]) == 1,
)
ok, detail = converge()
check("the conflict pair converges", ok, detail)

# 4. Churn: 40 rapid local rewrites while the other device rewrites too. The last writer wins on
#    the server; what matters is that no cycle errors out and the trees end up equal.
rel = f"{PREFIX}/churn.txt"
push("churn.txt", b"start")
ok = wait_client(rel)
check("churn fixture reaches the client", ok)
for i in range(40):
    with open(os.path.join(SYNC, rel), "wb") as f:
        f.write(b"local-%03d" % i)
    if i % 5 == 0:
        files, _ = manifest()
        if rel in files:
            api("PUT", f"/api/v1/files/{enc(rel)}", b"remote-%03d" % i, {"If-Match": f'"{files[rel]["version"]}"'})
    time.sleep(0.1)
ok, detail = converge(timeout=120)
check("40 rewrites on both sides still converge", ok, detail)

# 5. Delete race: delete locally and remotely at the same time.
rel = f"{PREFIX}/race.txt"
push("race.txt", b"doomed")
ok = wait_client(rel)
check("delete-race fixture reaches the client", ok)
os.remove(os.path.join(SYNC, rel))
files, _ = manifest()
api("DELETE", f"/api/v1/files/{enc(rel)}", None, {"If-Match": f'"{files[rel]["version"]}"'})
ok, detail = converge()
check("a simultaneous delete on both sides converges", ok, detail)

# 6. Concurrent API load from this "second device" against the live server.
errors = []
lock = threading.Lock()


def churn_thread(n):
    for i in range(40):
        path = f"{PREFIX}/load/t{n}-{i}.dat"
        try:
            code, raw = api("PUT", f"/api/v1/files/{enc(path)}", secrets.token_bytes(4096), {"If-None-Match": "*"})
            if code not in (200, 201):
                with lock:
                    errors.append(f"PUT t{n}-{i} -> {code}")
        except Exception as e:  # noqa: BLE001 - report, never crash the stress run
            with lock:
                errors.append(f"PUT t{n}-{i} -> {e}")
    files, _ = manifest()
    for i in range(40):
        rel = f"{PREFIX}/load/t{n}-{i}.dat"
        if rel in files:
            code, _ = api("DELETE", f"/api/v1/files/{enc(rel)}", None, {"If-Match": f'"{files[rel]["version"]}"'})
            if code not in (200, 204, 404, 412):
                with lock:
                    errors.append(f"DELETE t{n}-{i} -> {code}")


t0 = time.time()
threads = [threading.Thread(target=churn_thread, args=(n,)) for n in range(6)]
for t in threads:
    t.start()
for t in threads:
    t.join()
elapsed = time.time() - t0
check(f"320 concurrent writes and deletes against the live server ({elapsed:.1f}s)", not errors, "; ".join(errors[:4]))
ok, detail = converge()
check("the client converges after the load", ok, detail)

# 7. No error left in the client log, and no temporary files in the sync folder.
log = os.path.join(os.environ.get("LOCALAPPDATA", ""), "NoDrive", "nodrive.log")
if os.path.isfile(log):
    with open(log, encoding="utf-8", errors="replace") as handle:
        lines = handle.readlines()
    # Only lines this run could have written: an earlier run's cleanup is not a finding here.
    recent = lines[log_start:]
    # These warnings are the designed answer to a path the client cannot settle this instant: it
    # changed mid-transfer, it is open, or its baseline version is already gone on the server, so
    # the next cycle (or the purge) handles it. Anything else is a real finding.
    expected = (
        "Skipped stale download",
        "File changed on the server",
        "Conflict preserved",
        "File is in use and will be retried",
        "Cannot read file, will be retried",
        "Skipped stale delete",
        "Skipped missing delete",
    )
    bad = [l for l in recent if " [Error]" in l or (" [Warning]" in l and not any(e in l for e in expected))]
    check("client log has no unexpected errors during the run", not bad, "".join(bad[-4:]))

# 8. Cleanup, then confirm the server and client both agree the prefix is gone.
for base, _, names in os.walk(os.path.join(SYNC, PREFIX), topdown=False):
    for name in names:
        os.remove(os.path.join(base, name))
    try:
        os.rmdir(base)
    except OSError:
        pass
files, dirs = manifest()
for rel in list(files):
    if rel.startswith(PREFIX + "/"):
        api("DELETE", f"/api/v1/files/{enc(rel)}", None, {"If-Match": f'"{files[rel]["version"]}"'})
# Folders are their own rows; leaving them behind litters the server with empty entries that the
# other device would then create locally on every sync.
raw = json.loads(api("GET", "/api/v1/manifest")[1])
for rel in sorted([p for p in (raw.get("directories") or {}) if p.startswith(PREFIX)], reverse=True):
    row = raw["directories"][rel]
    if row.get("deleted"):
        continue
    api("DELETE", f"/api/v1/folders?path={urllib.parse.quote(rel, safe='')}", None, {"If-Match": f'"{row["version"]}"'})
ok = not [p for p in tree(SYNC) if p.startswith(PREFIX + "/")]
check("the stress prefix is cleaned up", ok)

print(f"\n{len(_failures)} failure(s)")
sys.exit(1 if _failures else 0)
