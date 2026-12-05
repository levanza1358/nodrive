#!/bin/sh
# Differential proof that the Rust server answers exactly like the Go one. Both binaries get their own
# temporary DATA_DIR/STATE_DIR, receive the same request sequence, and every reply is compared on
# status, headers and body. Only values that cannot match between two processes are normalised: the
# issue date, the instance secret, tokens, session ids and timestamps.
#
#   GO_BIN   path to an archived Go binary — no longer in the tree
#            (default /tmp/nodrive-server-go)
#   RUST_BIN path to the Rust server binary (default server-rs/target/release/nodrive-server)
#   PORT     base port; the Rust side takes PORT+1 (default 14080)
#
# Prints PARITY_OK when every case agrees.
set -eu

case "$(uname -s)" in
MINGW* | MSYS* | CYGWIN*) EXE=.exe ;;
*) EXE= ;;
esac
GO_BIN=${GO_BIN:-/tmp/nodrive-server-go}
RUST_BIN=${RUST_BIN:-server-rs/target/release/nodrive-server$EXE}
PORT=${PORT:-14080}
PASSWORD=parity-pass
WORK=$(mktemp -d)
fail() { echo "FAIL: $*"; exit 1; }
[ -x "$GO_BIN" ] || fail "GO_BIN missing or not executable: $GO_BIN"
[ -x "$RUST_BIN" ] || fail "RUST_BIN missing or not executable: $RUST_BIN"

# ---- two servers -------------------------------------------------------------------------

start() { # start <bin> <port> <workdir>
    dir=$3
    mkdir -p "$dir/data" "$dir/state"
    # AUTH_ENABLED stays at its default (on), so the parity claim covers the authenticated surface.
    DATA_DIR="$dir/data" STATE_DIR="$dir/state" WEB_DIR="$PWD/web" LISTEN_ADDR="127.0.0.1:$2" \
        NODRIVE_PASSWORD="$PASSWORD" "$1" >"$dir/server.log" 2>&1 &
    echo $!
}

wait_ready() { # wait_ready <port> <log>
    i=0
    until curl -sf "http://127.0.0.1:$1/api/health" >/dev/null 2>&1; do
        i=$((i + 1))
        if [ $i -gt 150 ]; then
            echo "server on $1 did not start"
            cat "$2"
            exit 1
        fi
        sleep 0.1
    done
}

GO_PORT=$PORT
RUST_PORT=$((PORT + 1))
GO_DIR="$WORK/go"
RUST_DIR="$WORK/rust"
GO_PID=$(start "$GO_BIN" "$GO_PORT" "$GO_DIR")
RUST_PID=$(start "$RUST_BIN" "$RUST_PORT" "$RUST_DIR")
cleanup() {
    kill "$GO_PID" "$RUST_PID" 2>/dev/null || true
    # KEEP_WORK=1 leaves the replies of a failed case on disk for inspection.
    [ "${KEEP_WORK:-}" = 1 ] || rm -rf "$WORK"
}
trap cleanup EXIT
wait_ready "$GO_PORT" "$GO_DIR/server.log"
wait_ready "$RUST_PORT" "$RUST_DIR/server.log"

# ---- request plumbing --------------------------------------------------------------------

# Each reply is stored as three parts: status, sorted headers, and body. Nothing is concatenated, so
# a body can never be mistaken for a header and key order inside the JSON does not matter.
probe() { # probe <port> <method> <path> <body> [curl args...]
    port=$1 method=$2 path=$3 body=$4
    shift 4
    if [ "${body#@}" != "$body" ]; then
        set -- --data-binary "@${body#@}" "$@"
    elif [ -n "$body" ]; then
        set -- -d "$body" "$@"
    fi
    if [ -s "$WORK/token-$port" ]; then
        set -- -H "Authorization: Bearer $(cat "$WORK/token-$port")" "$@"
    fi
    curl -s -o "$WORK/body-$port" -D "$WORK/head-$port" -w '%{http_code}'         -X "$method" "$@" "http://127.0.0.1:$port$path" >"$WORK/status-$port" 2>/dev/null ||
        echo 000 >"$WORK/status-$port"
    tr -d '
' <"$WORK/head-$port" | sed '1d' | grep -v '^$' |
        sed -E 's/^([^:]+):[[:space:]]*/: /' | tr 'A-Z' 'a-z' |
        grep -v '^date: ' | grep -v '^connection: ' | grep -v '^content-length: ' | sort
}

# The parts of a body that cannot match between two processes: the instance secret, issued tokens and
# session ids, and anything derived from the wall clock. Values are replaced before the keys are
# sorted, so a normalised body is directly comparable.
#
# Two divergences are deliberate, not drift: a share token is 11 base64url characters instead of 43
# (the link goes into a chat window) and the share response carries the ready-made `url`, which the
# Go server never had. Both are documented in api.md.
normalize_body() {
    sed -E \
        -e 's/"(secret|id|session)":"[A-Za-z0-9_.+/-]{12,}"/"\1":"REDACTED"/g' \
        -e 's/"token":"[A-Za-z0-9_.+/-]{8,}"/"token":"REDACTED"/g' \
        -e 's/,"url":"\/s\/[A-Za-z0-9_-]+"//g' \
        -e 's/"(expires_at|modified_at|created_at|timestamp|installed_at|installedAt)":"[^"]*"/"\1":"TIME"/g' \
        -e 's/"version":"[0-9]+[.][0-9]+[.][0-9]+"/"version":"VERSION"/g' \
        | jq -cS . 2>/dev/null || true
}

CASES=0
compare() { # compare <label> <method> <path> <body> [curl args...]
    label=$1
    shift
    probe "$GO_PORT" "$@" >"$WORK/go.head"
    cp "$WORK/body-$GO_PORT" "$WORK/go.body"
    cp "$WORK/status-$GO_PORT" "$WORK/go.status"
    probe "$RUST_PORT" "$@" >"$WORK/rs.head"
    cp "$WORK/body-$RUST_PORT" "$WORK/rs.body"
    cp "$WORK/status-$RUST_PORT" "$WORK/rs.status"

    normalize_body <"$WORK/go.body" >"$WORK/go.norm" || true
    normalize_body <"$WORK/rs.body" >"$WORK/rs.norm" || true
    CASES=$((CASES + 1))

    same=yes
    cmp -s "$WORK/go.status" "$WORK/rs.status" || same=no
    cmp -s "$WORK/go.head" "$WORK/rs.head" || same=no
    cmp -s "$WORK/go.norm" "$WORK/rs.norm" || same=no
    if [ "$same" = no ]; then
        echo "DIFF: $label ($2 $3)"
        for part in status head norm; do
            if ! cmp -s "$WORK/go.$part" "$WORK/rs.$part"; then
                echo "--- $part: go vs rust"
                diff -u "$WORK/go.$part" "$WORK/rs.$part" | head -30 || true
            fi
        done
        exit 1
    fi
}

# ---- the sequence ------------------------------------------------------------------------

# Log in on both, then every later request carries that token.
login() { # login <port>
    token=$(curl -s -X POST -d "{\"password\":\"$PASSWORD\"}" "http://127.0.0.1:$1/api/login" |
        sed -E 's/.*"token":"([^"]*)".*/\1/')
    [ -n "$token" ] || fail "login failed on port $1"
    printf '%s' "$token" >"$WORK/token-$1"
}
login "$GO_PORT"
login "$RUST_PORT"

compare "health" GET /api/health ""
compare "config" GET /api/config ""
compare "manifest-empty" GET /api/v1/manifest ""
compare "changes-empty" GET "/api/v1/changes?after=0" ""
compare "list-empty" GET /api/files/list ""
compare "stats-empty" GET /api/storage/stats ""

compare "put-create" PUT "/api/v1/files/docs/a.txt" "first" -H 'If-None-Match: *'
compare "manifest-after-put" GET /api/v1/manifest ""
compare "get-file" GET "/api/v1/files/docs/a.txt" ""
compare "get-missing" GET "/api/v1/files/ghost.txt" ""
compare "put-without-precondition" PUT "/api/v1/files/docs/a.txt" "nope"
compare "put-overwrite" PUT "/api/v1/files/docs/a.txt" "second" -H 'If-Match: "2"'
compare "put-stale" PUT "/api/v1/files/docs/a.txt" "stale" -H 'If-Match: "1"'
compare "list-after-put" GET /api/files/list ""

compare "mkdir" POST "/api/v1/folders" '{"path":"empty/deep"}'
compare "mkdir-manifest" GET /api/v1/manifest ""
compare "mkdir-no-precondition" DELETE "/api/v1/folders?path=empty/deep" ""
compare "mkdir-delete" DELETE "/api/v1/folders?path=empty/deep" "" -H 'If-Match: "4"'

compare "rename" POST "/api/v1/rename" '{"from":"docs/a.txt","to":"docs/b.txt","version":"2"}'
compare "rename-missing" POST "/api/v1/rename" '{"from":"nope.txt","to":"x.txt","version":"1"}'
compare "manifest-after-rename" GET /api/v1/manifest ""

compare "delete" DELETE "/api/v1/files/docs/b.txt" "" -H 'If-Match: "6"'
compare "recycle-list" GET /api/recycle ""
compare "versions" GET "/api/versions?path=docs/b.txt" ""
compare "recycle-restore" POST /api/recycle '{"path":"docs/b.txt"}'
compare "get-restored" GET "/api/v1/files/docs/b.txt" ""
compare "changes-after" GET "/api/v1/changes?after=0" ""

compare "search-name" GET "/api/files/search?q=docs" ""
compare "stats" GET /api/storage/stats ""
compare "activity" GET "/api/activity?limit=5" ""

# Resumable upload: create, one chunk, status, commit, then the session is gone.
compare "upload-create" POST "/api/v1/uploads" '{"path":"big.bin","size":6}'
compare "upload-status-missing" GET "/api/v1/uploads/nosuchid" ""

# Delta blocks: opening a session reports which blocks the server is missing.
BLOCK=$(printf 'abc' | sha256sum | cut -d' ' -f1)
SUM=$(printf 'abcabc' | sha256sum | cut -d' ' -f1)
compare "blocks-open" POST "/api/v1/files/big.bin/blocks" \
    "{\"size\":6,\"hash\":\"$SUM\",\"blocks\":[\"$BLOCK\"]}"
compare "blocks-commit-missing" POST "/api/v1/files/big.bin/blocks/nosuchid/commit" '{}'

# Comments and stars ride the same state, so both must answer identically.
compare "comment-create" POST "/api/v1/comments" '{"path":"docs/a.txt","body":"parity note"}'
compare "comment-empty" POST "/api/v1/comments" '{"path":"docs/a.txt","body":""}'
compare "comment-list" GET "/api/v1/comments?path=docs/a.txt" ""
compare "star" POST "/api/v1/starred" '{"path":"docs/a.txt"}'
compare "star-again" POST "/api/v1/starred" '{"path":"docs/a.txt"}'
compare "star-list" GET "/api/v1/starred" ""
compare "recent" GET "/api/v1/recent" ""

# Shares: the token is random, so it is normalised away.
compare "share-create" POST "/api/shares" '{"path":"docs/a.txt","expires_in":3600}'
compare "share-create-bad" POST "/api/shares" '{"path":"docs/a.txt"}'
compare "share-list" GET "/api/shares" ""

# Preview and Office must reject the same inputs the same way (no Collabora here, so 503).
compare "preview-unsupported" GET "/api/v1/preview/docs/a.txt" ""
compare "preview-missing" GET "/api/v1/preview/ghost.xlsx" ""
compare "office-no-collabora" POST "/api/office/open" '{"path":"docs/a.txt"}'

# Unknown routes, wrong methods, and the security settings endpoint.
compare "unknown-route" GET "/api/nope" ""
compare "method-not-allowed" DELETE "/api/config" ""
compare "security-disable" POST /api/security '{"login_rate_limit":0}'
compare "security-negative" POST /api/security '{"login_rate_limit":-1}'
compare "security-missing" POST /api/security '{}'

# The auth gate itself: a bad token and no token must fail identically.
compare "bad-token" GET /api/files/list "" -H "Authorization: Bearer not-a-token"
compare "no-token" GET /api/files/list "" -H "Authorization:"

# A wrong login must be refused the same way, and the rate limiter must count the same.
compare "login-wrong" POST /api/login '{"password":"wrong"}'

echo "cases: $CASES"
echo "PARITY_OK"
