# Cryonet

[简体中文](README_zh.md)

Cryonet is a decentralized networking daemon. It connects nodes over WebSocket for control, establishes direct UDP paths for data, and creates TUN interfaces so nodes can communicate as if they were on a local network. Cryonet is intended to be used together with a routing protocol such as OSPF or Babel.

Connections are direct; there is no relay or TURN fallback. Networks with restrictive NAT should include at least one publicly reachable node. Data traffic is encrypted by default; `--no-encrypt-local` disables encryption for private-network peers.

## Node ID

Cryonet generates a random node ID on every start by default. Use `--persist-id` to keep it across restarts, or `--id` to set it explicitly.

## Configuration

STUN servers can be configured with `--stun-servers stun:host[:port][,...]`. See `--help` for the full set of options.

## TUN mode

By default Cryonet creates one TUN interface per peer. Use `--interface-prefix` to control the interface name prefix.

`--mtu` overrides the automatically calculated TUN MTU. Without it, Cryonet assumes a 1500-byte underlay MTU.

`--ipv6-prefix` can assign a per-node IPv6 address. By default the address is configured as a /128 and peer reachability is left to the routing protocol; use `--ipv6-subnet 64` if the address should be on-link.

## TLS

Cryonet's `--listen` is a plain WebSocket listener. TLS is expected to be terminated by a reverse proxy, with peers connecting through `wss://`.

## MPLS

MPLS forwarding is available when packet information is enabled. Use `--enable-mpls` together with `--enable-packet-information`.

## Usage

Use `--help` to see usage instructions. The `cryoc` command-line tool can be used to query a running Cryonet daemon.
