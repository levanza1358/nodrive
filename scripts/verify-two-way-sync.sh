#!/bin/sh
# Two-way sync scenario over the real server binary. Clients A and B keep a mirror directory, a
# baseline (path -> hash of the last synchronized content) and a cursor, mirroring the desktop
# client: a remote change may only replace local bytes that still match the baseline.
set -eu
# Build the server first: (cd server && go build -o /tmp/nodrive-server .)
SERVER_BIN=${SERVER_BIN:-/tmp/nodrive-server}
[ -x "$SERVER_BIN" ] || { echo "SERVER_BIN missing or not executable: $SERVER_BIN"; exit 1; }
PORT=13977
BASE="http://127.0.0.1:$PORT"
WORK=$(mktemp -d)
DATA="$WORK/data"; STATE="$WORK/state"
mkdir -p "$DATA" "$STATE"
NODRIVE_PASSWORD=scenario-pass LISTEN_ADDR="127.0.0.1:$PORT" DATA_DIR="$DATA" STATE_DIR="$STATE" \
    "$SERVER_BIN" >"$WORK/server.log" 2>&1 &
PID=$!
trap 'kill $PID 2>/dev/null || true; rm -rf "$WORK"' EXIT
i=0
until curl -sf "$BASE/api/health" >/dev/null; do
    i=$((i+1)); [ $i -gt 100 ] && { echo "server did not start"; cat "$WORK/server.log"; exit 1; }
    sleep 0.1
done

TOKEN=$(curl -sf -X POST "$BASE/api/login" -d '{"password":"scenario-pass"}' | jq -r .token)
[ -n "$TOKEN" ] && [ "$TOKEN" != "null" ] || { echo "login failed"; exit 1; }
auth() { curl -s -H "Authorization: Bearer $TOKEN" "$@"; }
fail() { echo "FAIL: $*"; exit 1; }
enc() { echo "$1" | jq -sRr @uri | sed 's/%2F/\//g'; }

baseline_hash() { awk -v p="$2" '$1==p {print $2; exit}' "$1.baseline" 2>/dev/null || true; }
# Replace the entry so a later sync of the same path does not leave a stale hash behind.
set_baseline() {
    grep -v "^$2 " "$1.baseline" 2>/dev/null >"$1.baseline.tmp" || true
    printf '%s %s\n' "$2" "$3" >>"$1.baseline.tmp"
    mv "$1.baseline.tmp" "$1.baseline"
}

# client_pull <client>: apply changes after the stored cursor.
client_pull() {
    dir=$1
    cur=$(cat "$dir.cursor" 2>/dev/null || echo 0)
    auth "$BASE/api/v1/changes?after=$cur" >"$WORK/changes.json"
    jq -r '.changes[] | [.change_id,.path,.action,.version,(.is_directory // false)] | @tsv' \
        "$WORK/changes.json" | tr -d '\r' >"$WORK/list"
    while IFS='	' read -r id path action version isdir; do
        case "$action" in
            upload|restore|mkdir)
                if [ "$isdir" = "true" ]; then
                    mkdir -p "$dir/$path"
                else
                    if [ -f "$dir/$path" ]; then
                        local_hash=$(sha256sum "$dir/$path" | cut -d' ' -f1)
                        base=$(baseline_hash "$dir" "$path")
                        if [ "$local_hash" != "$base" ]; then
                            # Locally edited since the baseline: preserve it, never overwrite.
                            mv "$dir/$path" "$dir/$(basename "$path" .txt) (conflict copy).txt"
                        fi
                    fi
                    mkdir -p "$dir/$(dirname "$path")"
                    code=$(auth -o "$dir/.download" -w '%{http_code}' -H "If-Match: \"$version\"" \
                        "$BASE/api/v1/files/$(enc "$path")")
                    [ "$code" = "200" ] || fail "download $path -> $code: $(cat "$dir/.download")"
                    mv "$dir/.download" "$dir/$path"
                    set_baseline "$dir" "$path" "$(sha256sum "$dir/$path" | cut -d' ' -f1)"
                fi ;;
            delete)
                if [ "$isdir" = "true" ]; then
                    rmdir "$dir/$path" 2>/dev/null || true
                elif [ -f "$dir/$path" ]; then
                    local_hash=$(sha256sum "$dir/$path" | cut -d' ' -f1)
                    base=$(baseline_hash "$dir" "$path")
                    if [ "$local_hash" = "$base" ]; then
                        rm -f "$dir/$path"
                    else
                        mv "$dir/$path" "$dir/$(basename "$path" .txt) (conflict copy).txt"
                    fi
                fi ;;
        esac
        echo "$id" >"$dir.cursor"
    done <"$WORK/list"
    jq -r .change_id "$WORK/changes.json" >"$dir.cursor"
}

# client_push <client>: upload changed local files and mirror local deletions.
client_push() {
    dir=$1
    auth "$BASE/api/v1/manifest" >"$WORK/manifest.json"
    (cd "$dir" && find . -type f | sed 's|^\./||') >"$WORK/local"
    while read -r path; do
        [ -n "$path" ] || continue
        body="$dir/$path"
        hash=$(sha256sum "$body" | cut -d' ' -f1)
        remote=$(jq -r --arg p "$path" '.files[$p].hash // empty' "$WORK/manifest.json")
        [ "$remote" = "$hash" ] && continue
        if [ -n "$remote" ]; then
            ver=$(jq -r --arg p "$path" '.files[$p].version' "$WORK/manifest.json")
            code=$(auth -o /dev/null -w '%{http_code}' -X PUT -H "If-Match: \"$ver\"" \
                --data-binary @"$body" "$BASE/api/v1/files/$(enc "$path")")
        else
            code=$(auth -o /dev/null -w '%{http_code}' -X PUT -H 'If-None-Match: *' \
                --data-binary @"$body" "$BASE/api/v1/files/$(enc "$path")")
        fi
        [ "$code" = "200" ] || fail "push $path -> $code"
        set_baseline "$dir" "$path" "$hash"
    done <"$WORK/local"
    jq -r '.files | to_entries[] | select(.value.deleted != true) | [.key,.value.version] | @tsv' \
        "$WORK/manifest.json" | tr -d '\r' >"$WORK/remote"
    while IFS='	' read -r path version; do
        [ -n "$path" ] || continue
        [ -e "$dir/$path" ] && continue
        grep -qxF "$path" "$WORK/local" && continue
        code=$(auth -o /dev/null -w '%{http_code}' -X DELETE -H "If-Match: \"$version\"" \
            "$BASE/api/v1/files/$(enc "$path")")
        case "$code" in 200|404|412) ;; *) fail "delete $path -> $code" ;; esac
    done <"$WORK/remote"
    # Everything this client just wrote is now represented by the server, so its cursor starts
    # after those changes (the desktop cycle does the same at the end of a full reconcile).
    auth "$BASE/api/v1/manifest" | jq -r .change_id >"$dir.cursor"
}

A="$WORK/a"; B="$WORK/b"; mkdir -p "$A" "$B"

printf 'alpha' >"$A/report.txt"
mkdir -p "$A/docs"
printf 'bravo' >"$A/docs/notes.md"
client_push "$A"
client_pull "$B"
[ "$(cat "$B/report.txt")" = "alpha" ] || fail "B did not receive report.txt"
[ "$(cat "$B/docs/notes.md")" = "bravo" ] || fail "B did not receive docs/notes.md"
echo "OK: A -> server -> B"

printf 'alpha edited by B' >"$B/report.txt"
rm -f "$B/docs/notes.md"
client_push "$B"
client_pull "$A"
[ "$(cat "$A/report.txt")" = "alpha edited by B" ] || fail "A did not get B's edit"
[ -e "$A/docs/notes.md" ] && fail "A did not apply B's delete"
echo "OK: B -> server -> A (edit + delete)"

before=$(sha256sum "$A/report.txt")
client_pull "$A"
[ "$(sha256sum "$A/report.txt")" = "$before" ] || fail "replayed changes rewrote an unchanged file"
echo "OK: cursor replay is idempotent"

printf 'stale write' >"$WORK/stale.txt"
code=$(auth -o /dev/null -w '%{http_code}' -X PUT -H 'If-Match: "1"' --data-binary @"$WORK/stale.txt" \
    "$BASE/api/v1/files/report.txt")
[ "$code" = "412" ] || fail "stale precondition accepted: $code"
[ "$(cat "$A/report.txt")" = "alpha edited by B" ] || fail "stale write reached the file"
echo "OK: stale precondition rejected with 412"

# Remote delete while A holds a newer local edit: the delete must not destroy those bytes.
ver=$(auth "$BASE/api/v1/manifest" | jq -r '.files["report.txt"].version')
printf 'local edit after remote delete' >"$A/report.txt"
code=$(auth -o /dev/null -w '%{http_code}' -X DELETE -H "If-Match: \"$ver\"" \
    "$BASE/api/v1/files/report.txt")
[ "$code" = "200" ] || fail "delete failed: $code"
client_pull "$A"
[ -f "$A/report (conflict copy).txt" ] || fail "local edit was destroyed by the remote delete"
[ ! -e "$A/report.txt" ] || fail "remote delete was not applied to the unedited path"
client_push "$A"
hash=$(sha256sum "$A/report (conflict copy).txt" | cut -d' ' -f1)
remote=$(auth "$BASE/api/v1/manifest" | jq -r '.files["report (conflict copy).txt"].hash // empty')
[ "$remote" = "$hash" ] || fail "local edit was not restored to the server"
echo "OK: local edit survives a remote delete"

# Simultaneous edits: both sides start from the same version, B wins the race, and A's write is
# refused. A must keep its own bytes as a conflict copy and adopt the committed content.
ver=$(auth "$BASE/api/v1/manifest" | jq -r '.files["report (conflict copy).txt"].version')
printf 'edit from B' >"$WORK/b-edit.txt"
code=$(auth -o /dev/null -w '%{http_code}' -X PUT -H "If-Match: \"$ver\"" \
    --data-binary @"$WORK/b-edit.txt" "$BASE/api/v1/files/report%20(conflict%20copy).txt")
[ "$code" = "200" ] || fail "B's edit was refused: $code"
printf 'edit from A' >"$A/report (conflict copy).txt"
code=$(auth -o /dev/null -w '%{http_code}' -X PUT -H "If-Match: \"$ver\"" \
    --data-binary @"$A/report (conflict copy).txt" "$BASE/api/v1/files/report%20(conflict%20copy).txt")
[ "$code" = "412" ] || fail "concurrent edit was not refused: $code"
client_pull "$A"
[ "$(cat "$A/report (conflict copy).txt")" = "edit from B" ] || fail "A did not adopt the committed edit"
[ "$(cat "$A/report (conflict copy) (conflict copy).txt")" = "edit from A" ] ||
    fail "A lost its own edit"
echo "OK: simultaneous edits preserve both sides"

echo "VERIFY_OK"
