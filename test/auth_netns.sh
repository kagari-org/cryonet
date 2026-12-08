#!/usr/bin/env bash
# End-to-end authentication test for WebSocket links.
#
# Run as root: sudo test/run-netns.sh test/auth_netns.sh
#
# Starts daemons on loopback inside the private network namespace created by
# run-netns.sh and checks that
#   1. nodes sharing a token form a link,
#   2. a node with the wrong token is rejected,
#   3. a node without a token is rejected when its peer requires one.
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/release/cryonet}
CRYOC=${CRYOC:-$ROOT/target/release/cryoc}
OUT=${OUT:-$ROOT/test/results/auth-$(date +%Y%m%d-%H%M%S)}
TOKEN=${TOKEN:-auth-e2e-token}
WAIT=${WAIT:-30}

[ "$(id -u)" = 0 ] || { echo "must run as root" >&2; exit 1; }
[ -x "$BIN" ] || { echo "missing $BIN (build with cargo build --release)" >&2; exit 1; }
[ -x "$CRYOC" ] || { echo "missing $CRYOC (build with cargo build --release)" >&2; exit 1; }

mkdir -p "$OUT"
exec > >(tee -a "$OUT/run.log") 2>&1

PIDS=()
cleanup() {
    for pid in "${PIDS[@]}"; do
        kill "$pid" 2>/dev/null
    done
    wait 2>/dev/null
}
trap cleanup EXIT INT TERM

fail() { echo "FAIL: $*"; exit 1; }
log() { echo "[$(date +%H:%M:%S)] $*"; }

start_node() {
    local name=$1 id=$2 port=$3
    shift 3
    "$BIN" --name "$name" --id "$id" --listen "127.0.0.1:$port" \
        --candidate-filter-prefixes 0.0.0.0/0,::/0 \
        --ctl-path "$OUT/$name.ctl" "$@" >"$OUT/$name.log" 2>&1 &
    PIDS+=("$!")
    log "started $name (pid $!) on 127.0.0.1:$port"
}

wait_ctl() {
    local name=$1 i
    for i in $(seq 1 100); do
        [ -S "$OUT/$name.ctl" ] && return 0
        sleep 0.1
    done
    return 1
}

link_count() {
    timeout 5 "$CRYOC" -c "$OUT/$1.ctl" links 2>/dev/null \
        | sed -n 's/^LINKS (\([0-9]*\)).*/\1/p'
}

wait_links() {
    local name=$1 want=$2 i count
    for i in $(seq 1 $((WAIT * 10))); do
        count=$(link_count "$name")
        [ "${count:-0}" -ge "$want" ] && return 0
        sleep 0.1
    done
    return 1
}

wait_log() {
    local name=$1 pattern=$2 i
    for i in $(seq 1 $((WAIT * 10))); do
        grep -q "$pattern" "$OUT/$name.log" 2>/dev/null && return 0
        sleep 0.1
    done
    return 1
}

ip link set lo up

log "out=$OUT"
start_node a 1 23331 --token "$TOKEN"
wait_ctl a || fail "node a did not create its control socket"
start_node b 2 23332 --token "$TOKEN" --servers ws://127.0.0.1:23331
wait_ctl b || fail "node b did not create its control socket"

wait_links a 1 && wait_links b 1 \
    || fail "nodes with the same token did not form a link"
grep -q "Connected to server" "$OUT/b.log" \
    || fail "node b never reported an authenticated connection"
grep -q "Accepted new connection" "$OUT/a.log" \
    || fail "node a never accepted the authenticated connection"
log "PASS: matching tokens form a link"

start_node wrong 3 23333 --token "$TOKEN-wrong" --servers ws://127.0.0.1:23331
wait_ctl wrong || fail "node wrong did not create its control socket"
wait_log wrong "failed to prove knowledge" \
    || fail "wrong token was not rejected by the dialer"
wait_log a "failed to prove knowledge" \
    || fail "wrong token was not rejected by the acceptor"
[ "$(link_count wrong)" = 0 ] || fail "wrong token produced a link"
log "PASS: wrong token is rejected"

start_node none 4 23334 --servers ws://127.0.0.1:23331
wait_ctl none || fail "node none did not create its control socket"
wait_log none "requires authentication" \
    || fail "missing token was not rejected by the dialer"
wait_log a "does not authenticate itself" \
    || fail "missing token was not rejected by the acceptor"
[ "$(link_count none)" = 0 ] || fail "missing token produced a link"
log "PASS: missing token is rejected"

wait_links a 1 || fail "the original link was lost"
wait_links b 1 || fail "the original link was lost"
log "PASS: all authentication e2e checks passed"
