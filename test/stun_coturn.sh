#!/usr/bin/env bash
# Verify that Transport::gather() obtains a srflx candidate from a real coturn
# STUN server through a NAT.
# Run as root: sudo test/run-netns.sh test/stun_coturn.sh
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/release/cryonet}
STUNBIN=${STUNBIN:-$(command -v turnserver 2>/dev/null || ls -d /nix/store/*coturn-*/bin/turnserver 2>/dev/null | head -1)}
IPTABLES=${IPTABLES:-iptables}
STUN_PORT=${STUN_PORT:-3478}
STUN_USER=${STUN_USER:-test}
STUN_PASS=${STUN_PASS:-test}
STUN_REALM=${STUN_REALM:-test}
SRV=10.10.0.2
CLI=10.20.0.2
RTR_PUB=10.10.0.1
RTR_LAN=10.20.0.1
OUT=${OUT:-$ROOT/test/results/stun-coturn-$(date +%Y%m%d-%H%M%S)}
NS_SRV=srv-$$
NS_RTR=rtr-$$
NS_CLI=cli-$$
V_SRV=vs-$$
V_RTR1=vr1-$$
V_CLI=vc-$$
V_RTR2=vr2-$$

[ "$(id -u)" = 0 ] || { echo "must run as root" >&2; exit 1; }
[ -x "$BIN" ] || { echo "missing $BIN" >&2; exit 1; }
[ -n "$STUNBIN" ] || { echo "missing turnserver; set STUNBIN" >&2; exit 1; }
mkdir -p "$OUT"

log() { echo "[$(date +%H:%M:%S)] $*"; }
cleanup() {
    for ns in "$NS_SRV" "$NS_RTR" "$NS_CLI"; do
        ip netns pids "$ns" 2>/dev/null | xargs -r kill -9 2>/dev/null
    done
    for ns in "$NS_SRV" "$NS_RTR" "$NS_CLI"; do
        ip netns del "$ns" 2>/dev/null
    done
    ip link del "$V_SRV" 2>/dev/null
    ip link del "$V_CLI" 2>/dev/null
}
trap cleanup EXIT INT TERM

cleanup
ip netns add "$NS_SRV"
ip netns add "$NS_RTR"
ip netns add "$NS_CLI"
ip link add "$V_SRV" type veth peer name "$V_RTR1"
ip link add "$V_CLI" type veth peer name "$V_RTR2"
ip link set "$V_SRV" netns "$NS_SRV"
ip link set "$V_RTR1" netns "$NS_RTR"
ip link set "$V_CLI" netns "$NS_CLI"
ip link set "$V_RTR2" netns "$NS_RTR"
for ns in "$NS_SRV" "$NS_RTR" "$NS_CLI"; do
    ip -n "$ns" link set lo up
done
ip -n "$NS_SRV" addr add "$SRV/24" dev "$V_SRV"
ip -n "$NS_SRV" link set "$V_SRV" up
ip -n "$NS_RTR" addr add "$RTR_PUB/24" dev "$V_RTR1"
ip -n "$NS_RTR" link set "$V_RTR1" up
ip -n "$NS_CLI" addr add "$CLI/24" dev "$V_CLI"
ip -n "$NS_CLI" link set "$V_CLI" up
ip -n "$NS_RTR" addr add "$RTR_LAN/24" dev "$V_RTR2"
ip -n "$NS_RTR" link set "$V_RTR2" up
ip -n "$NS_CLI" route add default via "$RTR_LAN"
ip netns exec "$NS_RTR" sysctl -qw net.ipv4.ip_forward=1
ip netns exec "$NS_RTR" "$IPTABLES" -A FORWARD -j ACCEPT
ip netns exec "$NS_RTR" "$IPTABLES" -t nat -A POSTROUTING \
    -s 10.20.0.0/24 -o "$V_RTR1" -j MASQUERADE

log "start coturn STUN server"
ip netns exec "$NS_SRV" "$STUNBIN" \
    -a -u "$STUN_USER:$STUN_PASS" -r "$STUN_REALM" \
    --cli-password "$STUN_PASS" \
    -L "$SRV" -E "$SRV" -p "$STUN_PORT" \
    --no-tcp --no-tls --no-dtls --no-stdout-log \
    --log-file "$OUT/stun.log" --pidfile "$OUT/stun.pid" -n \
    >"$OUT/stun-stdout.log" 2>&1 &
STUN_PID=$!
sleep 1
kill -0 "$STUN_PID" 2>/dev/null || { log "coturn failed"; tail -30 "$OUT"/stun*.log; exit 1; }

log "gather through NAT"
RUST_LOG=debug ip netns exec "$NS_CLI" "$BIN" \
    --id 1 --listen 127.0.0.1:0 --ctl-path "$OUT/node.ctl" \
    --stun-servers "stun:$SRV:$STUN_PORT" >"$OUT/node.log" 2>&1 &
NODE_PID=$!
FOUND=0
for _ in $(seq 1 50); do
    if grep -q "mapped us to $RTR_PUB:" "$OUT/node.log"; then
        FOUND=1
        break
    fi
    sleep 0.2
done
kill "$NODE_PID" 2>/dev/null
wait "$NODE_PID" 2>/dev/null || true
if [ "$FOUND" != 1 ]; then
    log "no srflx mapping observed"
    tail -40 "$OUT/node.log"
    exit 1
fi
grep "mapped us to $RTR_PUB:" "$OUT/node.log" | tail -1
log "srflx candidate ok"
log "out=$OUT"
