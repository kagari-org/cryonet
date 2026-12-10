#!/usr/bin/env bash
# Change a node's underlay IPv4 address and verify that the next reconnect
# re-gathers candidates and restores the data path.
# Run as root: sudo test/run-netns.sh test/ip_change_netns.sh
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/release/cryonet}
CRYOC=${CRYOC:-$ROOT/target/release/cryoc}
OLD_IP=10.90.0.2
NEW_IP=10.90.0.12
WAIT=${WAIT:-180}
OUT=${OUT:-$ROOT/test/results/ip-change-$(date +%Y%m%d-%H%M%S)}
NS_A=ipc-a-$$
NS_B=ipc-b-$$
V_A=ipc-va-$$
V_B=ipc-vb-$$

[ "$(id -u)" = 0 ] || { echo "must run as root" >&2; exit 1; }
[ -x "$BIN" ] || { echo "missing $BIN" >&2; exit 1; }
[ -x "$CRYOC" ] || { echo "missing $CRYOC" >&2; exit 1; }
mkdir -p "$OUT"

log() { echo "[$(date +%H:%M:%S)] $*"; }
cleanup() {
    for ns in "$NS_A" "$NS_B"; do
        ip netns pids "$ns" 2>/dev/null | xargs -r kill -9 2>/dev/null
        ip netns del "$ns" 2>/dev/null
    done
    ip link del "$V_A" 2>/dev/null
}
trap cleanup EXIT INT TERM
cleanup

ip netns add "$NS_A"
ip netns add "$NS_B"
ip link add "$V_A" type veth peer name "$V_B"
ip link set "$V_A" netns "$NS_A"
ip link set "$V_B" netns "$NS_B"
for ns in "$NS_A" "$NS_B"; do
    ip -n "$ns" link set lo up
done
ip -n "$NS_A" addr add 10.90.0.1/24 dev "$V_A"
ip -n "$NS_A" link set "$V_A" up
ip -n "$NS_B" addr add "$OLD_IP/24" dev "$V_B"
ip -n "$NS_B" link set "$V_B" up

RUST_LOG=warn ip netns exec "$NS_A" "$BIN" \
    --id 1 --interface-prefix p --listen 10.90.0.1:2333 \
    --ctl-path "$OUT/a.ctl" >"$OUT/a.log" 2>&1 &
RUST_LOG=warn ip netns exec "$NS_B" "$BIN" \
    --id 2 --interface-prefix p --servers ws://10.90.0.1:2333 \
    --listen 0.0.0.0:2333 --ctl-path "$OUT/b.ctl" >"$OUT/b.log" 2>&1 &

wait_connected() {
    local candidate=${1:-}
    for _ in $(seq 1 "$WAIT"); do
        peers=$("$CRYOC" -c "$OUT/a.ctl" full-mesh-peers 2>/dev/null || true)
        if printf '%s' "$peers" | grep -q connected \
            && { [ -z "$candidate" ] || printf '%s' "$peers" | grep -q "$candidate"; }; then
            return 0
        fi
        sleep 1
    done
    return 1
}

if ! wait_connected; then
    log "initial mesh did not converge"
    tail -n 40 "$OUT/a.log" "$OUT/b.log"
    exit 1
fi
log "initial mesh connected"

iface_a=$(ip -n "$NS_A" -o link show | sed -n 's/.*: \(p[0-9a-z]*\):.*/\1/p' | head -1)
iface_b=$(ip -n "$NS_B" -o link show | sed -n 's/.*: \(p[0-9a-z]*\):.*/\1/p' | head -1)
[ -n "$iface_a" ] && [ -n "$iface_b" ] || { log "missing TUN devices"; exit 1; }
ip -n "$NS_A" addr replace 10.100.0.1/24 dev "$iface_a"
ip -n "$NS_A" link set "$iface_a" up mtu 1280
ip -n "$NS_B" addr replace 10.100.0.2/24 dev "$iface_b"
ip -n "$NS_B" link set "$iface_b" up mtu 1280

ok=0
for _ in $(seq 1 30); do
    if ip netns exec "$NS_A" ping -c1 -W1 -q 10.100.0.2 >/dev/null 2>&1; then
        ok=1
        break
    fi
    sleep 0.5
done
[ "$ok" = 1 ] || { log "initial data path failed"; exit 1; }
log "initial data path up"

log "changing $NS_B underlay $OLD_IP -> $NEW_IP"
# Deleting the last address that owns the subnet route drops the route with it,
# so put it back explicitly after the swap.
ip -n "$NS_B" addr del "$OLD_IP/24" dev "$V_B"
ip -n "$NS_B" addr add "$NEW_IP/24" dev "$V_B"
ip -n "$NS_B" route replace 10.90.0.0/24 dev "$V_B" src "$NEW_IP"

if ! wait_connected "$NEW_IP"; then
    log "mesh did not reconnect with $NEW_IP"
    "$CRYOC" -c "$OUT/a.ctl" full-mesh-peers 2>&1 || true
    tail -n 60 "$OUT/a.log" "$OUT/b.log"
    exit 1
fi
log "mesh reconnected with new candidate $NEW_IP"

# The TUN devices normally survive reconnection; restore the test addresses
# in case the peer was recreated.
ip -n "$NS_A" addr replace 10.100.0.1/24 dev "$iface_a" 2>/dev/null || true
ip -n "$NS_B" addr replace 10.100.0.2/24 dev "$iface_b" 2>/dev/null || true

ok=0
for _ in $(seq 1 60); do
    if ip netns exec "$NS_A" ping -c1 -W1 -q 10.100.0.2 >/dev/null 2>&1; then
        ok=1
        break
    fi
    sleep 0.5
done
[ "$ok" = 1 ] || {
    log "data path did not recover after IP change"
    "$CRYOC" -c "$OUT/a.ctl" full-mesh-peers 2>&1 || true
    exit 1
}
log "data path recovered after IP change"
"$CRYOC" -c "$OUT/a.ctl" full-mesh-peers
log "out=$OUT"
