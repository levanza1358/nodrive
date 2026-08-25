import json
import sys

path, pairs_path = sys.argv[1], sys.argv[2]
data = open(path, encoding="utf-8", newline="").read()
crlf = "\r\n" in data
for old, new in json.load(open(pairs_path, encoding="utf-8")):
    if crlf:
        old, new = old.replace("\n", "\r\n"), new.replace("\n", "\r\n")
    if data.count(old) != 1:
        raise SystemExit("count=%d for %r" % (data.count(old), old[:70]))
    data = data.replace(old, new)
open(path, "w", encoding="utf-8", newline="").write(data)
print("written")
