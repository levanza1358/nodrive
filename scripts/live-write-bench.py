#!/usr/bin/env python3
"""Measure how a single write scales on the live server: sequential vs parallel, small payloads."""
import json
import os
import secrets
import statistics
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

BASE = os.environ["NODRIVE_URL"].rstrip("/")
PASSWORD = os.environ["NODRIVE_PASSWORD"]
PREFIX = "_bench-" + secrets.token_hex(3)
TOKEN = ""


def api(method, target, body=None, headers=None, timeout=300):
    data = body if isinstance(body, bytes) else (json.dumps(body).encode() if body is not None else None)
    req = urllib.request.Request(BASE + target, data=data, method=method)
    if TOKEN:
        req.add_header("Authorization", "Bearer " + TOKEN)
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    t0 = time.time()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            r.read()
            return r.status, time.time() - t0
    except urllib.error.HTTPError as e:
        e.read()
        return e.code, time.time() - t0


code, _ = api("POST", "/api/login", {"password": PASSWORD})
TOKEN = json.loads(urllib.request.urlopen(
    urllib.request.Request(BASE + "/api/login", data=json.dumps({"password": PASSWORD}).encode(), method="POST")
).read())["token"]

payload = secrets.token_bytes(4096)


def put(path):
    return api("PUT", "/api/v1/files/" + urllib.parse.quote(path, safe=""), payload, {"If-None-Match": "*"})[1]


def report(label, times):
    times = sorted(times)
    print(f"{label:28} n={len(times):3}  mean={statistics.mean(times)*1000:7.1f}ms  "
          f"p50={times[len(times)//2]*1000:7.1f}ms  max={times[-1]*1000:7.1f}ms  "
          f"throughput={len(times)/sum(times):5.1f}/s")


seq = [put(f"{PREFIX}/seq{i}.bin") for i in range(10)]
report("sequential small PUT", seq)
report("manifest GET", [api("GET", "/api/v1/manifest")[1] for _ in range(5)])
report("changes GET (after 0)", [api("GET", "/api/v1/changes?after=0")[1] for _ in range(3)])


def worker(n, results, lock):
    for i in range(10):
        t = put(f"{PREFIX}/par{n}-{i}.bin")
        with lock:
            results.append(t)


results, lock = [], threading.Lock()
threads = [threading.Thread(target=worker, args=(n, results, lock)) for n in range(8)]
t0 = time.time()
for t in threads:
    t.start()
for t in threads:
    t.join()
wall = time.time() - t0
report("parallel 8x10 small PUT", results)
print(f"{'parallel wall clock':28} {wall:7.1f}s  effective={len(results)/wall:5.1f}/s")

files = json.loads(api("GET", "/api/v1/manifest")[1])[0] if False else None
code, _ = api("GET", "/api/v1/manifest")
print(f"{'manifest size (bytes)':28} {int(urllib.request.urlopen(urllib.request.Request(BASE + '/api/v1/manifest', headers={'Authorization': 'Bearer ' + TOKEN})).read().__len__())}")

for i in range(10):
    pass
print(f"created {PREFIX}/ probes; remove them with the prefix when done")
