# Cryonet

[简体中文](README_zh.md)

Cryonet is a decentralized networking daemon.

## Overview

Nodes connect to each other via WebSocket. When the nodes form a connected graph, Cryonet automatically builds a forwarding network so that any two nodes can communicate with each other — this serves as the control plane. Using the control plane, a full mesh of WebRTC ICE connections is automatically established between a node and all other nodes. A TUN interface is created for each node, forming the data plane. Cryonet attempts to establish n(n-1)/2 connections in order to utilize all available links in the network. If a TURN server is configured and NAT hole-punching fails, nodes can still relay traffic through the TURN server.

Cryonet expects users to run a routing protocol (such as OSPF, Babel, etc.) on top of the interfaces, delegating the path selection to the routing protocol.

## Node ID

By default, Cryonet generates a random node ID on every start. Pass `--persist-id` to persist it across restarts; the ID is stored in `id` next to `cryonet.ctl` unless `--persist-id-file <file>` is used. `--persist-id-file` is ignored when `--persist-id` is not set. `--id` sets the ID explicitly and cannot be combined with `--persist-id`. The `PERSIST_ID` (boolean) and `PERSIST_ID_FILE` (file path) environment variables are also supported. When `--ipv6-prefix` is set, the interface identifier is derived from the node ID, so a persisted ID also keeps the IPv6 address stable.

Under systemd the control socket normally lives in a `RuntimeDirectory`, which is removed when the service stops. If the ID should survive service restarts, add `RuntimeDirectoryPreserve=yes` to the unit; to survive reboots as well, point `--persist-id` at persistent storage such as `/var/lib/cryonet/id`.

## Encryption

Cryonet exchanges ECDH public keys via the control plane and encrypts data using AES-GCM. A counter is used to generate nonces, and keys are periodically re-negotiated. By default, Cryonet does not encrypt intra-network traffic; this behavior can be changed through an option.

## TUN and TAP modes

By default, Cryonet creates a TUN device for each peer. Interfaces are named `<interface-prefix><node-id>`, where the peer's 64-bit node ID is encoded in lowercase Crockford base32 and therefore takes at most 13 characters. The name is stable across reconnects and daemon restarts. Linux limits interface names to 15 characters, so `--interface-prefix` may be at most 2 characters; the default is `cn`.

In TAP mode, Cryonet implements a pseudo-Layer 2 and creates only a single TAP device. Nodes broadcast the IP addresses on their network interfaces through the control plane and proxy ARP/NDP requests on behalf of other nodes. Cryonet maintains a mapping between node IDs and MAC addresses, so the destination node ID can be derived directly from a MAC address, allowing the packet to be forwarded straight to the target node. If a packet entering the TAP device has a source MAC address that is not the one expected by Cryonet, the packet will be dropped; therefore, you cannot bridge this Layer 2 interface to other network interfaces. Broadcast and multicast packets are forwarded to all nodes.

In TAP mode, you can choose not to run a routing protocol on the interface. `--ipv6-prefix` allocates a per-node address from that prefix (the prefix length must be at most /64) and assigns it to the interface. The address is configured as a /128 by default (`--ipv6-subnet 128`), so peer reachability is left to the routes advertised by a routing protocol such as BIRD; this is the mode used with route-driven discovery tools such as namae. If you use `--ipv6-prefix` without running an IGP, add `--ipv6-subnet 64` so the address is configured as on-link and nodes can communicate directly over the shared subnet.

Packets in TAP mode are identical to those in TUN mode, so nodes in the network can mix TUN mode and TAP mode.

## TLS

Cryonet's `--listen` is a plain WebSocket listener; it does not provide TLS. TLS termination is handled by a reverse proxy, and peers connect to the proxy with `wss://`. Peers use `--servers wss://cryonet.example.com/`. The authentication token is carried inside the WebSocket connection.

## MPLS

When packet information is enabled, Cryonet supports forwarding MPLS packets. With packet information enabled, the TUN device can correctly handle MPLS packets (though packet capture tools may not parse them correctly).

Pass `--enable-mpls` together with `--enable-packet-information` to have Cryonet configure the required MPLS sysctls: it raises `net.mpls.platform_labels` from zero if needed and enables `net.mpls.conf.<interface>.input` on every interface it creates.

## Usage

Use the `--help` option to see usage instructions. You can also use the `cryoc` command-line tool to communicate with the Cryonet daemon and query its running status.
