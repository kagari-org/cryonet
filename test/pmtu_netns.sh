#!/usr/bin/env bash
# Two-node PMTU smoke test on a veth with a configurable MTU.
# Run as root: sudo UNDERLAY_MTU=1400 test/pmtu_netns.sh
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/release/cryonet}
CRYOC=${CRYOC:-$ROOT/target/release/cryoc}
UNDERLAY_MTU=${UNDERLAY_MTU:-1400}
SHRINK_MTU=${SHRINK_MTU:-}
PI=${PI:-0}
PMTU_FLOOR=${PMTU_FLOOR:-}
MPLS_HEADROOM=${MPLS_HEADROOM:-}
MPLS_DATA=${MPLS_DATA:-}
NETEM_DELAY=${NETEM_DELAY:-}
NETEM_LOSS=${NETEM_LOSS:-}
NETEM_DELAY_AFTER=${NETEM_DELAY_AFTER:-}
WAIT=${WAIT:-60}
OUT=${OUT:-$ROOT/test/results/pmtu-${UNDERLAY_MTU}-$(date +%Y%m%d-%H%M%S)}
NS1="pm1-$$"
NS2="pm2-$$"
V1="vp1-$$"
V2="vp2-$$"

[ "$(id -u)" = 0 ] || { echo "must run as root" >&2; exit 1; }
[ -x "$BIN" ] || { echo "missing $BIN" >&2; exit 1; }
[ -x "$CRYOC" ] || { echo "missing $CRYOC" >&2; exit 1; }
mkdir -p "$OUT"

log() { echo "[$(date +%H:%M:%S)] $*"; }
cleanup() {
    ip netns pids "$NS1" 2>/dev/null | xargs -r kill -9 2>/dev/null
    ip netns pids "$NS2" 2>/dev/null | xargs -r kill -9 2>/dev/null
    ip netns del "$NS1" 2>/dev/null
    ip netns del "$NS2" 2>/dev/null
    ip link del "$V1" 2>/dev/null
}
trap cleanup EXIT INT TERM
cleanup

ip netns add "$NS1"
ip netns add "$NS2"
ip link add "$V1" type veth peer name "$V2"
ip link set "$V1" netns "$NS1"
ip link set "$V2" netns "$NS2"
ip -n "$NS1" addr add 10.90.0.1/24 dev "$V1"
ip -n "$NS2" addr add 10.90.0.2/24 dev "$V2"
ip -n "$NS1" link set "$V1" up mtu "$UNDERLAY_MTU"
ip -n "$NS2" link set "$V2" up mtu "$UNDERLAY_MTU"
ip -n "$NS1" link set lo up
ip -n "$NS2" link set lo up

netem_args=()
[ -n "$NETEM_DELAY" ] && netem_args+=(delay "$NETEM_DELAY")
[ -n "$NETEM_LOSS" ] && netem_args+=(loss "$NETEM_LOSS")
if [ ${#netem_args[@]} -gt 0 ]; then
    ip netns exec "$NS1" tc qdisc add dev "$V1" root netem "${netem_args[@]}"
    ip netns exec "$NS2" tc qdisc add dev "$V2" root netem "${netem_args[@]}"
fi

extra=()
if [ "$PI" = 1 ]; then
    extra+=(--enable-packet-information)
fi
if [ -n "$PMTU_FLOOR" ]; then
    extra+=(--pmtu-floor "$PMTU_FLOOR")
fi
if [ -n "$MPLS_HEADROOM" ]; then
    extra+=(--enable-mpls --mpls-headroom "$MPLS_HEADROOM")
fi

RUST_LOG=warn ip netns exec "$NS1" "$BIN" \
    --id 1 --interface-prefix p --listen 10.90.0.1:2333 \
    --ctl-path "$OUT/n1.ctl" "${extra[@]}" >"$OUT/n1.log" 2>&1 &
RUST_LOG=warn ip netns exec "$NS2" "$BIN" \
    --id 2 --interface-prefix p --servers ws://10.90.0.1:2333 \
    --listen 10.90.0.2:2333 --ctl-path "$OUT/n2.ctl" "${extra[@]}" \
    >"$OUT/n2.log" 2>&1 &

expected=$((UNDERLAY_MTU - 48))
[ "$PI" = 1 ] && expected=$((expected - 4))
[ -n "$MPLS_HEADROOM" ] && expected=$((expected - MPLS_HEADROOM))

log "underlay=$UNDERLAY_MTU pi=$PI mpls_headroom=${MPLS_HEADROOM:-0} delay=${NETEM_DELAY:-none} loss=${NETEM_LOSS:-none} expected path_mtu=$expected"

iface1=
peers=
for _ in $(seq 1 $((WAIT * 2))); do
    peers=$("$CRYOC" -c "$OUT/n1.ctl" full-mesh-peers 2>/dev/null || true)
    iface1=$(ip -n "$NS1" -o link show | sed -n 's/.*: \(p[0-9a-z]*\):.*/\1/p' | head -1)
    if [ -n "$iface1" ] && printf '%s' "$peers" | grep -q "confirmed"; then
        break
    fi
    sleep 0.5
done

if [ -z "$iface1" ] || ! printf '%s' "$peers" | grep -q "confirmed"; then
    log "PMTU did not converge"
    cat "$OUT/n1.log" "$OUT/n2.log"
    "$CRYOC" -c "$OUT/n1.ctl" full-mesh-peers 2>&1 || true
    exit 1
fi

peers=$("$CRYOC" -c "$OUT/n1.ctl" full-mesh-peers 2>&1)
printf '%s\n' "$peers" >"$OUT/peers.txt"
log "$peers"
if ! printf '%s' "$peers" | grep -q "$expected"; then
    log "expected path_mtu $expected not found"
    exit 1
fi

iface2=$(ip -n "$NS2" -o link show | sed -n 's/.*: \(p[0-9a-z]*\):.*/\1/p' | head -1)
[ -n "$iface2" ] || { log "missing TUN on node2"; exit 1; }

ip -n "$NS1" addr add 10.100.0.1/24 dev "$iface1"
ip -n "$NS1" link set "$iface1" up
ip -n "$NS2" addr add 10.100.0.2/24 dev "$iface2"
ip -n "$NS2" link set "$iface2" up

if [ -n "$MPLS_DATA" ]; then
    ip -n "$NS2" addr add 10.99.0.1/32 dev lo
    if ! ip -n "$NS2" -f mpls route add 100 dev lo; then
        log "failed to install MPLS route on node2"
        exit 1
    fi
    if ! ip -n "$NS1" route add 10.99.0.1/32 encap mpls 100 via 10.100.0.2 dev "$iface1"; then
        log "failed to install MPLS encap route on node1"
        exit 1
    fi
    if ! ip netns exec "$NS1" ping -c 3 -W 2 10.99.0.1 >"$OUT/ping-mpls.txt" 2>&1; then
        log "MPLS data path ping failed"
        cat "$OUT/ping-mpls.txt"
        exit 1
    fi
    log "MPLS labeled data path OK"
fi

ping_ok() {
    ip netns exec "$NS1" ping -c 3 -W 2 -M do -s "$1" 10.100.0.2 >"$OUT/ping-$1.txt" 2>&1
}
if ! ping_ok $((expected - 28)); then
    log "ping at path_mtu failed"
    cat "$OUT/ping-$((expected - 28)).txt"
    exit 1
fi

if ping_ok $((expected - 27)); then
    log "oversized ping unexpectedly succeeded"
    exit 1
fi
if ! grep -qiE 'frag needed|message too long|packet too big' "$OUT/ping-$((expected - 27)).txt"; then
    log "oversized ping did not report a PMTU error"
    cat "$OUT/ping-$((expected - 27)).txt"
    exit 1
fi

if [ -n "$SHRINK_MTU" ]; then
    log "shrinking underlay to $SHRINK_MTU and waiting for black-hole detection"
    ip netns exec "$NS1" ping -i 0.2 -W 1 -M do -s $((expected - 28)) 10.100.0.2 \
        >"$OUT/ping-shrink-before.txt" 2>&1 &
    shrink_ping=$!
    sleep 2
    if [ -n "$NETEM_DELAY_AFTER" ]; then
        log "adding post-connect delay $NETEM_DELAY_AFTER"
        ip netns exec "$NS1" tc qdisc add dev "$V1" root netem delay "$NETEM_DELAY_AFTER"
        ip netns exec "$NS2" tc qdisc add dev "$V2" root netem delay "$NETEM_DELAY_AFTER"
    fi
    ip -n "$NS1" link set "$V1" mtu "$SHRINK_MTU"
    ip -n "$NS2" link set "$V2" mtu "$SHRINK_MTU"

    new_expected=$((SHRINK_MTU - 48 - PI * 4 - ${MPLS_HEADROOM:-0}))
    converged=0
    for _ in $(seq 1 $((WAIT * 2))); do
        peers=$("$CRYOC" -c "$OUT/n1.ctl" full-mesh-peers 2>/dev/null || true)
        if printf '%s' "$peers" | grep -q "$new_expected" \
            && printf '%s' "$peers" | grep -q "confirmed"; then
            converged=1
            break
        fi
        sleep 0.5
    done
    kill "$shrink_ping" 2>/dev/null
    wait "$shrink_ping" 2>/dev/null
    if [ "$converged" -ne 1 ]; then
        log "black-hole re-probe did not converge to $new_expected"
        cat "$OUT/n1.log" "$OUT/n2.log"
        "$CRYOC" -c "$OUT/n1.ctl" full-mesh-peers 2>&1 || true
        exit 1
    fi
    "$CRYOC" -c "$OUT/n1.ctl" full-mesh-peers >"$OUT/peers-shrunk.txt" 2>&1
    ip netns exec "$NS1" ip route flush cache
    ip netns exec "$NS2" ip route flush cache
    if ! ping_ok $((new_expected - 28)); then
        log "ping at shrunk path_mtu failed"
        cat "$OUT/ping-$((new_expected - 28)).txt"
        exit 1
    fi
    if ping_ok $((new_expected - 27)); then
        log "oversized ping at shrunk path_mtu unexpectedly succeeded"
        exit 1
    fi
    log "black-hole detection and re-probe OK"
fi

log "pmtu convergence, ICMP feedback, and data path OK"
cat "$OUT/peers.txt"
