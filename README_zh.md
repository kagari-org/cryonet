# Cryonet

Cryonet 是一个去中心化组网工具。

## 概述

节点通过 WebSocket 相互连接，当节点间组成连通图时 Cryonet 会自动组成转发网络，使得任意两个节点之间可以相互通信，以此作为控制平面。通过控制平面，节点与所有其他节点自动建立基于 WebRTC ICE 的全连接，对每个节点创建 TUN 接口，形成数据平面。Cryonet 将会尽量建立 n(n-1)/2 条连接，以利用网络中所有链路。在配置了 TURN 服务器的情况下，节点间若 NAT 打洞失败，还可通过 TURN 服务器进行中继转发。

Cryonet 期望用户在接口上再运行一个路由协议（如 OSPF、Babel 等），将最优路径的选择交给路由协议来完成。

## 节点 ID

默认情况下，Cryonet 每次启动都会随机生成节点 ID。传入 `--persist-id` 可以持久化并在后续启动中复用：默认保存在 `cryonet.ctl` 同目录下的 `id`，也可以用 `--persist-id-file <file>` 指定路径；未开启 `--persist-id` 时 `--persist-id-file` 会被忽略。`--id` 显式指定 ID，不能与 `--persist-id` 同时使用。也可以通过环境变量 `PERSIST_ID`（布尔值）和 `PERSIST_ID_FILE`（文件路径）配置。设置 `--ipv6-prefix` 时，接口标识由节点 ID 派生，因此持久化 ID 也会让 IPv6 地址保持稳定。

在 systemd 下，控制 socket 通常位于 `RuntimeDirectory`，服务停止时该目录会被删除。若希望 ID 在服务重启后保留，可以在 unit 中设置 `RuntimeDirectoryPreserve=yes`；若要跨系统重启保留，还需要把 `--persist-id` 指到持久化位置（如 `/var/lib/cryonet/id`）。

## 加密

Cryonet 通过控制平面交换 ECDH 公钥，使用 AES-GCM 对数据进行加密。nonce 使用计数器生成，并定期重新交换密钥。默认情况下，Cryonet 不会对内网流量进行加密，可以通过选项修改这一行为。

## TUN 与 TAP 模式

默认情况下，Cryonet 为每个对端创建一个 TUN 设备。接口命名为 `<interface-prefix><node-id>`，其中对端的 64 位节点 ID 使用小写 Crockford Base32 编码，最多 13 个字符，因此接口名在对端重连或守护进程重启后保持不变。Linux 限制接口名最长 15 个字符，所以 `--interface-prefix` 最多 2 个字符，默认为 `cn`。

在 TAP 模式下 Cryonet 实现了伪二层，仅会创建一个 TAP 设备，节点间会通过控制平面广播自己网络接口上的 IP 地址，并对 ARP/NDP 请求进行代答。Cryonet 维护了一套节点 ID 与 MAC 地址之间的映射，通过 MAC 地址即可计算出目标节点 ID，从而直接将数据包转发到目标节点。如果进入 TAP 设备的包的源 MAC 并非 Cryonet 所期望的 MAC，该包将被丢弃，因此你无法将此二层接口桥接到其他网络接口。对于广播包和组播包，Cryonet 会将其转发到所有节点。

在 TAP 模式下，你可以选择不在接口上运行路由协议。`--ipv6-prefix` 会从指定前缀（长度不能超过 /64）为每个节点分配地址并配置到接口上；地址默认按 /128 配置（`--ipv6-subnet 128`），此时对端的可达性依赖路由协议（如 BIRD）通告的 /128 主机路由，这也是配合 namae 这类基于路由发现邻居的工具时的用法。如果使用 `--ipv6-prefix` 但不运行 IGP，需要显式加上 `--ipv6-subnet 64`，让地址以 on-link 的 /64 配置到接口上，节点即可直接通过同一子网通信。

Cryonet 的 TAP 模式的数据包与 TUN 模式的数据包相同，因此网络中的节点可以混合使用 TUN 模式和 TAP 模式。

## TLS

Cryonet 的 `--listen` 是普通 WebSocket 监听，不提供 TLS。TLS 由反向代理终结，节点通过 `wss://` 连接反向代理。节点使用 `--servers wss://cryonet.example.com/`。认证 token 在 WebSocket 连接内传输。

## MPLS

在开启 packet information 的情况下，Cryonet 支持传输 MPLS 包。TUN 设备在开启 packet information 的情况下可以正确处理 MPLS 包（尽管抓包工具可能无法正确解析）。

同时传入 `--enable-mpls` 与 `--enable-packet-information` 后，Cryonet 会自动配置所需的 MPLS sysctl：必要时将 `net.mpls.platform_labels` 从 0 提高，并为它创建的每个接口开启 `net.mpls.conf.<interface>.input`。

## 使用方法

请使用 `--help` 选项查看使用方法。你还可以使用 `cryoc` 命令行工具与 Cryonet 守护进程通信，查询运行状态。
