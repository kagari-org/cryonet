# Cryonet

Cryonet 是一个去中心化组网工具。节点通过 WebSocket 交换控制信息，并建立直连 UDP 数据通道；Cryonet 会创建 TUN 接口，让节点像在同一个本地网络中一样通信。它通常与 OSPF、Babel 等路由协议配合使用。

连接是直连的，没有中继或 TURN 回退。NAT 较严格的网络应至少包含一个公网可达节点。数据流量默认加密；对私有网络对端可以使用 `--no-encrypt-local` 关闭加密。

## 节点 ID

默认情况下，Cryonet 每次启动都会生成随机节点 ID。使用 `--persist-id` 可以在重启后保留 ID，使用 `--id` 可以显式指定 ID。

## 配置

可以通过 `--stun-servers stun:host[:port][,...]` 配置 STUN 服务器。完整选项请查看 `--help`。

## TUN 模式

默认情况下，Cryonet 为每个对端创建一个 TUN 接口。可以使用 `--interface-prefix` 控制接口名前缀。

`--mtu` 可以直接指定 TUN 接口 MTU；不指定时按外层 1500 字节 MTU 自动计算。

`--ipv6-prefix` 可以为每个节点分配 IPv6 地址。地址默认按 /128 配置，对端可达性交给路由协议处理；如果希望地址以 on-link 方式配置，可以加 `--ipv6-subnet 64`。

## TLS

Cryonet 的 `--listen` 是普通 WebSocket 监听。TLS 应由反向代理终结，节点通过 `wss://` 连接。

## MPLS

开启 packet information 后可以使用 MPLS 转发。需要同时传入 `--enable-mpls` 与 `--enable-packet-information`。

## 使用方法

请使用 `--help` 查看使用方法。可以使用 `cryoc` 命令行工具查询运行中的 Cryonet 守护进程。
