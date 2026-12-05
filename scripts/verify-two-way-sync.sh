#!/bin/sh
# Two-way sync scenario over the real server binary. Clients A and B keep a mirror directory, a
# baseline (path -> hash of the last synchronized content) and a cursor, mirroring the desktop
# client: whichever side wrote last wins, so a remote change replaces local bytes only when the
# local copy is not newer.
set -eu
# Build the server first: (cd server-rs && cargo build --release), then
#   SERVER_BIN=server-rs/target/release/nodrive-server sh scripts/verify-two-way-sync.sh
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
drop_baseline() {
    grep -v "^$2 " "$1.baseline" 2>/dev/null >"$1.baseline.tmp" || true
    mv "$1.baseline.tmp" "$1.baseline"
}
# incoming_wins <file> <rfc3339 stamp>: true when the server write is at least as new as the local
# file, which is the rule the desktop client applies. One second of slack absorbs clock skew.
incoming_wins() {
    [ -f "$1" ] || { echo yes; return; }
    local_ts=$(date -r "$1" +%s)
    server_ts=$(date -d "$2" +%s 2>/dev/null || echo 0)
    [ $((server_ts + 1)) -ge "$local_ts" ] && echo yes || echo no
}

# client_pull <client>: apply changes after the stored cursor.
client_pull() {
    dir=$1
    cur=$(cat "$dir.cursor" 2>/dev/null || echo 0)
    auth "$BASE/api/v1/changes?after=$cur" >"$WORK/changes.json"
    # A unit separator, not a tab: IFS treats a tab as whitespace, and a delete row carries an
    # empty hash, so consecutive tab separators collapse and shift every later field.
    US=$(printf '')
    jq -r --arg sep "$US" '.changes[] | [.change_id,.path,.action,.version,(.is_directory // false),(.hash // ""),(.timestamp // "")] | join($sep)' \
        "$WORK/changes.json" | tr -d "
" >"$WORK/list"
    while IFS="$US" read -r id path action version isdir hash stamp; do
        skip=no
        case "$action" in
            upload|restore|mkdir)
                if [ "$isdir" = "true" ]; then
                    mkdir -p "$dir/$path"
                else
                    if [ -f "$dir/$path" ]; then
                        local_hash=$(sha256sum "$dir/$path" | cut -d' ' -f1)
                        base=$(baseline_hash "$dir" "$path")
                        # An edit newer than this version is the later write: keep it and let the
                        # push pass send it, instead of downloading over it.
                        if [ "$local_hash" != "$base" ] && [ "$(incoming_wins "$dir/$path" "$stamp")" = no ]; then
                            skip=yes
                        fi
                    fi
                    if [ "$skip" = no ]; then
                        mkdir -p "$dir/$(dirname "$path")"
                        code=$(auth -o "$dir/.download" -w '%{http_code}' -H "If-Match: \"$version\"" \
                            "$BASE/api/v1/files/$(enc "$path")")
                        if [ "$code" = "412" ] || [ "$code" = "404" ]; then
                            # A replayed row: the path moved on since it was written. Fetch the
                            # current version, which is what the desktop client's manifest gives it.
                            version=$(auth "$BASE/api/v1/manifest" | jq -r --arg p "$path" '.files[$p].version // empty')
                            code=$(auth -o "$dir/.download" -w '%{http_code}' -H "If-Match: \"$version\"" \
                                "$BASE/api/v1/files/$(enc "$path")")
                        fi
                        [ "$code" = "200" ] || fail "download $path -> $code: $(cat "$dir/.download")"
                        mv "$dir/.download" "$dir/$path"
                        set_baseline "$dir" "$path" "$(sha256sum "$dir/$path" | cut -d' ' -f1)"
                    fi
                fi ;;
            rename)
                from=$(jq -r --arg id "$id" '.changes[] | select(.change_id==$id) | .from // ""' "$WORK/changes.json")
                if [ "$isdir" = "true" ]; then
                    if [ -n "$from" ] && [ -d "$dir/$from" ]; then
                        mkdir -p "$(dirname "$dir/$path")"
                        mv "$dir/$from" "$dir/$path"
                    else
                        mkdir -p "$dir/$path"
                    fi
                    # Children move individually, so the old name can be left empty behind them.
                    [ -n "$from" ] && rmdir "$dir/$from" 2>/dev/null || true
                else
                    if [ -n "$from" ] && [ -f "$dir/$from" ]; then
                        mkdir -p "$(dirname "$dir/$path")"
                        # A move takes over the destination name. When this device wrote newer bytes
                        # there, the move waits: the local file is the later write.
                        if [ -f "$dir/$path" ]; then
                            dest_hash=$(sha256sum "$dir/$path" | cut -d' ' -f1)
                            if [ "$dest_hash" != "$hash" ] && [ "$(incoming_wins "$dir/$path" "$stamp")" = no ]; then
                                skip=yes
                            fi
                        fi
                        if [ "$skip" = no ]; then
                            mv "$dir/$from" "$dir/$path"
                            old_hash=$(baseline_hash "$dir" "$from")
                            drop_baseline "$dir" "$from"
                            [ -n "$old_hash" ] && set_baseline "$dir" "$path" "$old_hash"
                        fi
                    elif [ ! -f "$dir/$path" ]; then
                        # The device never had the source: fetch the bytes the move row names.
                        mkdir -p "$(dirname "$dir/$path")"
                        code=$(auth -o "$dir/$path" -w '%{http_code}' -H "If-Match: \"$version\"" \
                            "$BASE/api/v1/files/$(enc "$path")")
                        [ "$code" = "200" ] || fail "download moved $path -> $code"
                        set_baseline "$dir" "$path" "$(sha256sum "$dir/$path" | cut -d' ' -f1)"
                    fi
                fi ;;
            delete)
                if [ "$isdir" = "true" ]; then
                    rmdir "$dir/$path" 2>/dev/null || true
                elif [ -f "$dir/$path" ]; then
                    local_hash=$(sha256sum "$dir/$path" | cut -d' ' -f1)
                    base=$(baseline_hash "$dir" "$path")
                    # A local edit newer than the delete is the later write, so it goes back up
                    # instead of being erased here.
                    if [ "$local_hash" != "$base" ] && [ "$(incoming_wins "$dir/$path" "$stamp")" = no ]; then
                        skip=yes
                    else
                        rm -f "$dir/$path"
                        drop_baseline "$dir" "$path"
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
    # Empty folders live only as directory rows, so a push has to carry them too: the desktop cycle
    # does the same in both of its reconcile paths.
    (cd "$dir" && find . -mindepth 1 -type d | sed 's|^\./||') >"$WORK/localdirs"
    while read -r dpath; do
        [ -n "$dpath" ] || continue
        # A missing entry turns `.deleted` into null, so test for a live row explicitly: testing
        # "!= true" skipped the create for every folder the server had never seen.
        jq -e --arg p "$dpath" '(.directories[$p] != null) and ((.directories[$p].deleted // false) == false)' "$WORK/manifest.json" >/dev/null && continue
        code=$(auth -o /dev/null -w '%{http_code}' -X POST -d "{\"path\":\"$dpath\"}" "$BASE/api/v1/folders")
        case "$code" in 200|201) ;; *) fail "mkdir $dpath -> $code" ;; esac
    done <"$WORK/localdirs"
    jq -r '.files | to_entries[] | select(.value.deleted != true) | [.key,.value.version] | @tsv' \
        "$WORK/manifest.json" | tr -d '\r' >"$WORK/remote"
    while IFS='	' read -r path version; do
        [ -n "$path" ] || continue
        [ -e "$dir/$path" ] && continue
        grep -qxF "$path" "$WORK/local" && continue
        code=$(auth -o /dev/null -w '%{http_code}' -X DELETE -H "If-Match: \"$version\"" \
            "$BASE/api/v1/files/$(enc "$path")")
        case "$code" in 200|404|412) ;; *) fail "delete $path -> $code" ;; esac
        drop_baseline "$dir" "$path"
    done <"$WORK/remote"
    # Everything this client just wrote is now represented by the server, so its cursor starts
    # after those changes (the desktop cycle does the same at the end of a full reconcile).
    auth "$BASE/api/v1/manifest" | jq -r .change_id >"$dir.cursor"
}

# ago <seconds> <file>: backdate a file so a test can say which side wrote last.
ago() { touch -d "@$(( $(date +%s) - $1 ))" "$2"; }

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

# Remote delete while A holds an older local edit: the delete is the later write, so it applies.
ver=$(auth "$BASE/api/v1/manifest" | jq -r '.files["report.txt"].version')
printf 'old local edit' >"$A/report.txt"
ago 600 "$A/report.txt"
code=$(auth -o /dev/null -w '%{http_code}' -X DELETE -H "If-Match: \"$ver\"" \
    "$BASE/api/v1/files/report.txt")
[ "$code" = "200" ] || fail "delete failed: $code"
client_pull "$A"
[ -e "$A/report.txt" ] && fail "an older local edit survived a newer remote delete"
echo "OK: a remote delete replaces an older local edit"

# The other way round: a local edit written after the remote delete is the later write, so it stays
# and goes back to the server. No conflict copy is made and nothing is asked of the user.
printf 'back again' >"$A/report.txt"
client_push "$A"
client_pull "$B"
ver=$(auth "$BASE/api/v1/manifest" | jq -r '.files["report.txt"].version')
code=$(auth -o /dev/null -w '%{http_code}' -X DELETE -H "If-Match: \"$ver\"" \
    "$BASE/api/v1/files/report.txt")
[ "$code" = "200" ] || fail "delete failed: $code"
# The client allows one second of clock skew, so wait past it: this write has to be unambiguously
# later than the delete for the check to mean anything.
sleep 2
printf 'local edit after remote delete' >"$A/report.txt"
client_pull "$A"
[ "$(cat "$A/report.txt")" = "local edit after remote delete" ] || fail "a newer local edit was destroyed by the remote delete"
client_push "$A"
[ "$(auth "$BASE/api/v1/manifest" | jq -r '.files["report.txt"].deleted // false')" = "false" ] ||
    fail "the newer local edit was not restored to the server"
echo "OK: a newer local edit survives a remote delete"

# Simultaneous edits: both sides start from the same version. B commits first, then A writes; A's
# copy is the later write, so it replaces the server version instead of being set aside.
auth "$BASE/api/v1/manifest" | jq -r '.files["report.txt"].version' >"$WORK/ver-race"
ver=$(cat "$WORK/ver-race")
printf 'edit from B' >"$WORK/b-edit.txt"
code=$(auth -o /dev/null -w '%{http_code}' -X PUT -H "If-Match: \"$ver\"" \
    --data-binary @"$WORK/b-edit.txt" "$BASE/api/v1/files/report.txt")
[ "$code" = "200" ] || fail "B's edit was refused: $code"
# Past the client's one-second skew allowance, so this write is unambiguously the later one.
sleep 2
printf 'edit from A, written later' >"$A/report.txt"
client_pull "$A"
[ "$(cat "$A/report.txt")" = "edit from A, written later" ] || fail "A's newer edit was overwritten by the older server copy"
client_push "$A"
[ "$(auth "$BASE/api/v1/manifest" | jq -r '.files["report.txt"].hash')" = "$(sha256sum "$A/report.txt" | cut -d' ' -f1)" ] ||
    fail "A's newer edit did not reach the server"
client_pull "$B"
[ "$(cat "$B/report.txt")" = "edit from A, written later" ] || fail "B did not adopt the later write"
[ -z "$(find "$A" "$B" -name '*conflict*' 2>/dev/null)" ] || fail "a conflict copy was made"
echo "OK: simultaneous edits converge on the later write"

# The same race decided the other way: A's local edit is older than B's commit, so A adopts it and
# its own bytes are replaced. Still no copy, no prompt.
ver=$(auth "$BASE/api/v1/manifest" | jq -r '.files["report.txt"].version')
printf 'edit from B again' >"$WORK/b-edit2.txt"
code=$(auth -o /dev/null -w '%{http_code}' -X PUT -H "If-Match: \"$ver\"" \
    --data-binary @"$WORK/b-edit2.txt" "$BASE/api/v1/files/report.txt")
[ "$code" = "200" ] || fail "B's second edit was refused: $code"
printf 'edit from A, written earlier' >"$A/report.txt"
ago 600 "$A/report.txt"
client_pull "$A"
[ "$(cat "$A/report.txt")" = "edit from B again" ] || fail "A did not adopt the later server write"
echo "OK: the older local edit is replaced by the later server write"

# A move made in the web UI is one rename row. The file must end up under the new name on a device
# that already had it, and no delete row for the old name may reach the other device: that row used
# to remove the copy before the move arrived, leaving the file missing until a full reconcile.
printf 'movable' >"$A/move-me.txt"
client_push "$A"
client_pull "$B"
[ -f "$B/move-me.txt" ] || fail "B did not receive move-me.txt"
ver=$(auth "$BASE/api/v1/manifest" | jq -r '.files["move-me.txt"].version')
curl -sf -o /dev/null -H "Authorization: Bearer $TOKEN" -X POST     -d "{\"from\":\"move-me.txt\",\"to\":\"docs/move-me.txt\",\"version\":\"$ver\"}"     "$BASE/api/v1/rename" || fail "file move was refused"
auth "$BASE/api/v1/changes?after=0" | jq -e '[.changes[] | select(.path=="move-me.txt" and .action=="delete")] | length == 0' \
    >/dev/null || fail "the move published a delete change for its own source"
client_pull "$B"
[ -f "$B/docs/move-me.txt" ] || fail "B lost the moved file"
[ -e "$B/move-me.txt" ] && fail "B kept the old name after the move"
echo "OK: a server-side file move reaches a second device"

# A move that lands on a name this device already uses with older bytes: the move is the later
# write, so it takes the name and the older local bytes are replaced. No copy is kept.
printf 'moved onto a taken name' >"$A/src-two.txt"
client_push "$A"
client_pull "$B"
[ -f "$B/src-two.txt" ] || fail "B did not receive src-two.txt"
printf 'b old edit' >"$B/land.txt"
ago 600 "$B/land.txt"
ver=$(auth "$BASE/api/v1/manifest" | jq -r '.files["src-two.txt"].version')
curl -sf -o /dev/null -H "Authorization: Bearer $TOKEN" -X POST \
    -d "{\"from\":\"src-two.txt\",\"to\":\"land.txt\",\"version\":\"$ver\"}" \
    "$BASE/api/v1/rename" || fail "move onto an unused server name was refused"
client_pull "$B"
[ "$(cat "$B/land.txt")" = "moved onto a taken name" ] || fail "B did not apply the later write"
[ -e "$B/src-two.txt" ] && fail "B kept the source name after the move"
[ -z "$(find "$B" -name '*conflict*' 2>/dev/null)" ] || fail "the move kept a conflict copy"
echo "OK: a move replaces an older local file at the destination"

# And when the local file at the destination is the later write, the move waits and the local bytes
# go up instead: the newer content wins either way.
printf 'moved onto a taken name again' >"$A/src-three.txt"
client_push "$A"
client_pull "$B"
[ -f "$B/src-three.txt" ] || fail "B did not receive src-three.txt"
ver=$(auth "$BASE/api/v1/manifest" | jq -r '.files["src-three.txt"].version')
curl -sf -o /dev/null -H "Authorization: Bearer $TOKEN" -X POST \
    -d "{\"from\":\"src-three.txt\",\"to\":\"land.txt\",\"version\":\"$ver\"}" \
    "$BASE/api/v1/rename" || fail "second move was refused"
# The edit at the destination lands after the move and past the skew allowance, so it is the later
# write and the move must wait for it.
sleep 2
printf 'b newer edit' >"$B/land.txt"
client_pull "$B"
[ "$(cat "$B/land.txt")" = "b newer edit" ] || fail "the move overwrote the newer local bytes"
[ -f "$B/src-three.txt" ] || fail "the held-back move dropped the source file"
echo "OK: a move never overwrites a newer local file"

# The same for a folder move: every child arrives as a rename, the source folder must disappear,
# and a device that already held the tree must still hold it under the new name.
mkdir -p "$A/box"
printf 'inside' >"$A/box/inside.txt"
client_push "$A"
client_pull "$B"
[ -f "$B/box/inside.txt" ] || fail "B did not receive box/inside.txt"
ver=$(auth "$BASE/api/v1/manifest" | jq -r '.directories["box"].version')
curl -sf -o /dev/null -H "Authorization: Bearer $TOKEN" -X POST     -d "{\"from\":\"box\",\"to\":\"crate\",\"version\":\"$ver\"}"     "$BASE/api/v1/rename" || fail "folder move was refused"
client_pull "$B"
[ -f "$B/crate/inside.txt" ] || fail "B lost the files of the moved folder"
[ -e "$B/box" ] && fail "B kept the old folder after the move"
echo "OK: a server-side folder move reaches a second device"

# An empty folder the user creates locally must reach the server and the other device, not wait for
# a full reconcile. It exists only as a directory row, so it needs its own path through the cycle.
mkdir -p "$A/empty-one"
client_push "$A"
auth "$BASE/api/v1/manifest" | jq -e '(.directories["empty-one"] != null) and (.directories["empty-one"].deleted != true)' >/dev/null ||
    fail "a locally created empty folder was not announced"
client_pull "$B"
[ -d "$B/empty-one" ] || fail "B did not receive the empty folder"
echo "OK: a locally created empty folder reaches the other device"

echo "VERIFY_OK"
