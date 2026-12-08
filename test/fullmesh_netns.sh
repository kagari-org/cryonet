#!/usr/bin/env bash
# N-node full mesh data-plane smoke test on a shared LAN.
# Run as root: sudo test/run-netns.sh test/fullmesh_netns.sh
# Env:
#   N=4            number of nodes (2..10)
#   CHURN=0        restart node N this many times and check RSS/reconvergence
#   HOLD=0         keep the mesh running this many seconds after the checks
#   TOKEN=         shared token for mutual link authentication
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-$ROOT/target/release/cryonet}
CRYOC=${CRYOC:-$ROOT/target/release/cryoc}
N=${N:-4}
CHURN=${CHURN:-0}
HOLD=${HOLD:-0}
WAIT_MESH=${WAIT_MESH:-120}
TOKEN=${TOKEN:-}
AUTH=off
[ -n "$TOKEN" ] && AUTH=on
OUT=${OUT:-$ROOT/test/results/fullmesh-${N}node-$(date +%Y%m%d-%H%M%S)}
BR=br-fm-$$
TA=10.100.0.1
TB=10.100.0.2
PREFIXES=(a b c d e f g h i j)
declare -a PIDS

[ "$(id -u)" = 0 ] || { echo "must run as root" >&2; exit 1; }
[ -x "$BIN" ] || { echo "missing $BIN" >&2; exit 1; }
[ -x "$CRYOC" ] || { echo "missing $CRYOC" >&2; exit 1; }
[ "$N" -ge 2 ] || { echo "N must be at least 2" >&2; exit 1; }
[ "$N" -le 10 ] || { echo "N must be at most 10" >&2; exit 1; }
mkdir -p "$OUT"

log() { echo "[$(date +%H:%M:%S)] $*"; }
rss_kb() { awk '/VmRSS/{print $2}' "/proc/$1/status" 2>/dev/null || echo 0; }
cleanup() {
    for i in $(seq 1 "$N"); do
        ip netns pids "fm$i-$$" 2>/dev/null | xargs -r kill -9 2>/dev/null
    done
    for i in $(seq 1 "$N"); do
        ip netns del "fm$i-$$" 2>/dev/null
        ip link del "v$i-$$" 2>/dev/null
    done
    ip link del "$BR" 2>/dev/null
}
trap cleanup EXIT INT TERM

start_node() {
    local i=$1 ns="fm$1-$$" prefix=${PREFIXES[$((i - 1))]}
    local extra=()
    if [ "$i" -ne 1 ]; then
        extra=(--servers ws://10.0.0.1:2333)
    fi
    [ -n "$TOKEN" ] && extra+=(--token "$TOKEN")
    RUST_LOG=warn ip netns exec "$ns" "$BIN" \
        --id "$i" --interface-prefix "$prefix" \
        --listen "10.0.0.$i:2333" --ctl-path "$OUT/node$i.ctl" \
        "${extra[@]}" >"$OUT/node$i.log" 2>&1 &
    PIDS[$i]=$!
}

cleanup
ip link add "$BR" type bridge
ip addr add 10.0.0.254/24 dev "$BR"
ip link set "$BR" up

log "N=$N auth=$AUTH"
for i in $(seq 1 "$N"); do
    ns="fm$i-$$"
    ip netns add "$ns"
    ip link add "v$i-$$" type veth peer name "e$i-$$"
    ip link set "e$i-$$" netns "$ns"
    ip link set "v$i-$$" master "$BR"
    ip link set "v$i-$$" up
    ip -n "$ns" link set lo up
    ip -n "$ns" addr add "10.0.0.$i/24" dev "e$i-$$"
    ip -n "$ns" link set "e$i-$$" up
    ip -n "$ns" route add default via 10.0.0.254
    start_node "$i"
done

wait_for_mesh() {
    for _ in $(seq 1 "$WAIT_MESH"); do
        ok=1
        for i in $(seq 1 "$N"); do
            count=$(timeout 5 "$CRYOC" -c "$OUT/node$i.ctl" full-mesh-peers 2>/dev/null | grep -c 'connected')
            if [ "$count" -lt $((N - 1)) ]; then
                ok=0
                break
            fi
        done
        [ "$ok" = 1 ] && return 0
        sleep 1
    done
    return 1
}

if ! wait_for_mesh; then
    log "full mesh did not converge"
    for i in $(seq 1 "$N"); do
        echo "--- node$i ---"
        timeout 5 "$CRYOC" -c "$OUT/node$i.ctl" full-mesh-peers 2>&1 || true
    done
    exit 1
fi
log "full mesh converged: $(($N * (N - 1))) directed peers Connected"

# Exercise the data path on node 1 <-> node 2 using their mutual TUN devices.
ip -n "fm1-$$" addr add "$TA/24" dev "${PREFIXES[0]}2"
ip -n "fm1-$$" link set "${PREFIXES[0]}2" up mtu 1280
ip -n "fm2-$$" addr add "$TB/24" dev "${PREFIXES[1]}1"
ip -n "fm2-$$" link set "${PREFIXES[1]}1" up mtu 1280
ok=0
for _ in $(seq 1 30); do
    if ip netns exec "fm1-$$" ping -c1 -W1 -q "$TB" >/dev/null 2>&1; then
        ok=1
        break
    fi
    sleep 0.5
done
log "node1 -> node2 data path up=$ok"
[ "$ok" = 1 ] || { tail -40 "$OUT"/node*.log; exit 1; }

log "node1 rss before churn: $(rss_kb "${PIDS[1]}") kB"
for round in $(seq 1 "$CHURN"); do
    victim=${PIDS[${N}]:-}
    [ -n "$victim" ] && kill "$victim" 2>/dev/null
    wait "$victim" 2>/dev/null || true
    sleep 1
    start_node "$N"
    if ! wait_for_mesh; then
        log "mesh did not reconverge after churn round $round"
        exit 1
    fi
    log "churn round $round: node$N restarted, node1 rss $(rss_kb "${PIDS[1]}") kB"
done
if [ "$HOLD" -gt 0 ]; then
    sleep "$HOLD"
    log "after hold: node1 rss $(rss_kb "${PIDS[1]}") kB"
fi

for i in $(seq 1 "$N"); do
    timeout 5 "$CRYOC" -c "$OUT/node$i.ctl" full-mesh-peers >"$OUT/peers$i.txt" 2>&1 || true
done
log "out=$OUT"
