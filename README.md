<div align="center">

# Cryonet

Cryonet is a decentralized networking daemon that tries to connect machines
over direct links.

[Quick start](#quick-start) · [CLI](#cli) · [Build](#build)

</div>

---

Cryonet tries to connect every pair of nodes directly. It creates a TUN
interface for each peer and leaves path selection to a routing protocol.

Direct connectivity is not guaranteed: NAT and firewall combinations may
prevent a pair from connecting. A routing protocol is required for end-to-end
connectivity; Cryonet provides links, not routes.

## Quick start

Run the same command shape on every node:

```bash
cryonet \
  --listen 0.0.0.0:2333 \
  --servers ws://seed.example.com:2333 \
  --stun-servers stun:stun.example.com:3478
```

`--servers` points at one or more nodes that are already reachable; at least
one must be reachable to bootstrap the control plane. Every node also listens
for incoming links.

Once the interfaces are up, run a routing protocol such as OSPF or Babel on
them. Cryonet does not route between nodes itself, and some direct links may
never establish. A publicly reachable node can help the routing protocol
bridge pairs that cannot connect directly.

## CLI

Control plane:

```text
cryoc links       WebSocket links between nodes
cryoc routes      mesh routes
cryoc igp-routes  routes learned from the routing protocol
cryoc igp-status  routing protocol state
cryoc nodes       known nodes
cryoc servers     configured WebSocket servers
```

Data plane:

```text
cryoc full-mesh-peers   per-peer direct paths, interfaces, and counters
```

`cryoc info` shows general daemon status.

## Metrics

Pass `--metrics-listen` to expose Prometheus metrics:

```bash
cryonet --metrics-listen 127.0.0.1:9101 ...
curl http://127.0.0.1:9101/metrics
```

The endpoint exposes mesh, IGP, full-mesh, registry, and per-peer counters.
It is disabled unless `--metrics-listen` is set.

## Build

```bash
nix build .#default
```

or:

```bash
cargo build --release
```
