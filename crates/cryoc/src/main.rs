use std::{
    collections::HashMap,
    env::var,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use clap::Parser;
use clap_num::maybe_hex;
use cryonet_uapi::{
    ConnState, CryonetUapi, DaemonInfo, FullMeshStatus, IgpRoute, IgpStatus, LinkInfo, NodeId,
    NodeInfo, ServerInfo, Stats,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

fn format_state(state: ConnState) -> &'static str {
    match state {
        ConnState::Connecting => "connecting",
        ConnState::Connected => "connected",
        ConnState::Closed => "closed",
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    for unit in UNITS {
        if value < 1024.0 {
            return format!("{value:.2} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.2} PiB")
}

fn format_ms(ms: i64) -> String {
    let (sign, ms) = if ms < 0 {
        ("-", ms.unsigned_abs())
    } else {
        ("", ms as u64)
    };
    let body = if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else if ms < 3_600_000 {
        let secs = ms / 1_000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        let secs = ms / 1_000;
        format!("{}h{:02}m", secs / 3_600, (secs % 3_600) / 60)
    };
    format!("{sign}{body}")
}

fn format_metric(metric: u32) -> String {
    if metric == u32::MAX {
        "inf".to_owned()
    } else {
        metric.to_string()
    }
}

fn format_cost(cost: u32) -> String {
    if cost == u32::MAX {
        "unknown".to_owned()
    } else {
        cost.to_string()
    }
}

fn node_label(names: &HashMap<NodeId, String>, node: NodeId) -> String {
    match names.get(&node) {
        Some(name) if !name.is_empty() => format!("{name} ({node:X})"),
        _ => format!("{node:X}"),
    }
}

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

async fn read_frame(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MESSAGE_BYTES {
        bail!("uapi message too large: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn write_request(stream: &mut UnixStream, request: &CryonetUapi) -> Result<()> {
    let payload = serde_json::to_vec(request)?;
    if payload.len() > MAX_MESSAGE_BYTES {
        bail!("uapi request too large: {} bytes", payload.len());
    }
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(&payload).await?;
    Ok(())
}

async fn request_once(
    ctl_path: &Path,
    request: &CryonetUapi,
    timeout: Duration,
) -> Result<CryonetUapi> {
    tokio::time::timeout(timeout, async {
        let mut stream = UnixStream::connect(ctl_path).await?;
        write_request(&mut stream, request).await?;
        let bytes = read_frame(&mut stream).await?;
        Ok::<_, anyhow::Error>(serde_json::from_slice(&bytes)?)
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for a response from the daemon"))?
}

async fn send_request(
    ctl_path: &Path,
    request: &CryonetUapi,
    timeout: Duration,
) -> Option<CryonetUapi> {
    request_once(ctl_path, request, timeout).await.ok()
}

async fn fetch_names(ctl_path: &Path, timeout: Duration) -> HashMap<NodeId, String> {
    let mut names = HashMap::new();
    if let Some(CryonetUapi::GetInfoResponse(info)) =
        send_request(ctl_path, &CryonetUapi::GetInfo, timeout).await
        && !info.name.is_empty()
    {
        names.insert(info.id, info.name);
    }
    if let Some(CryonetUapi::GetNodesResponse(nodes)) =
        send_request(ctl_path, &CryonetUapi::GetNodes, timeout).await
    {
        names.extend(
            nodes
                .into_iter()
                .filter(|node| !node.name.is_empty())
                .map(|node| (node.id, node.name)),
        );
    }
    names
}

fn table(headers: &[&str], rows: &[Vec<String>]) {
    let widths = headers
        .iter()
        .enumerate()
        .map(|(i, header)| {
            rows.iter()
                .map(|row| row[i].chars().count())
                .chain(std::iter::once(header.len()))
                .max()
                .unwrap_or(0)
        })
        .collect::<Vec<_>>();
    let render = |cells: &[String]| {
        let mut line = String::from("  ");
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                line.push_str("  ");
            }
            line.push_str(cell);
            if i + 1 < cells.len() {
                for _ in 0..widths[i].saturating_sub(cell.chars().count()) {
                    line.push(' ');
                }
            }
        }
        line
    };
    let header_cells = headers
        .iter()
        .map(|header| header.to_uppercase())
        .collect::<Vec<_>>();
    println!("{}", render(&header_cells));
    for row in rows {
        println!("{}", render(row));
    }
}

fn kv(label: &str, value: impl std::fmt::Display) {
    println!("  {label:<12}{value}");
}

fn join_or_dash(values: &[String]) -> String {
    if values.is_empty() {
        "-".to_owned()
    } else {
        values.join(", ")
    }
}

fn print_links(mut links: Vec<LinkInfo>, names: &HashMap<NodeId, String>) {
    links.sort_by_key(|link| link.node);
    println!("LINKS ({})", links.len());
    if links.is_empty() {
        println!("  (none)");
        return;
    }
    let rows = links
        .iter()
        .map(|link| {
            vec![
                node_label(names, link.node),
                if link.alive { "up" } else { "down" }.to_owned(),
                if link.last_recv_ms < 0 {
                    "-".to_owned()
                } else {
                    format_ms(link.last_recv_ms)
                },
                format_ms(link.idle_timeout_ms),
            ]
        })
        .collect::<Vec<_>>();
    table(&["NODE", "STATUS", "LAST RX", "IDLE"], &rows);
}

fn print_routes(hash_map: HashMap<NodeId, NodeId>, names: &HashMap<NodeId, String>) {
    let mut routes: Vec<_> = hash_map.into_iter().collect();
    routes.sort_by_key(|(dst, _)| *dst);
    println!("ROUTES ({})", routes.len());
    if routes.is_empty() {
        println!("  (none)");
        return;
    }
    let rows = routes
        .iter()
        .map(|(dst, next_hop)| vec![node_label(names, *dst), node_label(names, *next_hop)])
        .collect::<Vec<_>>();
    table(&["DST", "NEXT HOP"], &rows);
}

fn print_igp_routes(mut igp_routes: Vec<IgpRoute>, names: &HashMap<NodeId, String>) {
    igp_routes.sort_by_key(|route| (route.dst, route.from));
    println!("IGP ROUTES ({})", igp_routes.len());
    if igp_routes.is_empty() {
        println!("  (none)");
        return;
    }
    let rows = igp_routes
        .iter()
        .map(|route| {
            vec![
                node_label(names, route.dst),
                node_label(names, route.from),
                route.seq.to_string(),
                format_metric(route.metric),
                format_metric(route.computed_metric),
                if route.selected { "yes" } else { "no" }.to_owned(),
                format_ms(route.timeout_remaining_ms),
            ]
        })
        .collect::<Vec<_>>();
    table(
        &[
            "DST", "FROM", "SEQ", "METRIC", "COMPUTED", "SELECTED", "EXPIRES",
        ],
        &rows,
    );
}

fn print_igp_status(status: IgpStatus, names: &HashMap<NodeId, String>) {
    println!("IGP STATUS");
    kv("SELF SEQ", status.self_seq);
    kv(
        "TIMERS",
        format!(
            "hello {} · dump {} · gc {} · route {} · source {} · request {}",
            format_ms(status.hello_interval_ms as i64),
            format_ms(status.dump_interval_ms as i64),
            format_ms(status.gc_interval_ms as i64),
            format_ms(status.route_timeout_ms as i64),
            format_ms(status.source_timeout_ms as i64),
            format_ms(status.seqno_request_timeout_ms as i64),
        ),
    );
    kv(
        "PARAMETERS",
        format!(
            "diameter {} · update threshold {} · dump batch {}",
            status.diameter, status.update_threshold, status.dump_batch_size
        ),
    );
    println!();
    println!("NEIGHBORS ({})", status.neighbors.len());
    if status.neighbors.is_empty() {
        println!("  (none)");
    } else {
        let rows = status
            .neighbors
            .iter()
            .map(|neighbor| {
                vec![
                    node_label(names, neighbor.node),
                    format_cost(neighbor.cost),
                    format_ms(neighbor.last_hello_ms),
                ]
            })
            .collect::<Vec<_>>();
        table(&["NODE", "COST", "LAST HELLO"], &rows);
    }
    println!();
    println!("FEASIBILITY DISTANCES ({})", status.sources.len());
    if status.sources.is_empty() {
        println!("  (none)");
    } else {
        let rows = status
            .sources
            .iter()
            .map(|source| {
                vec![
                    node_label(names, source.dst),
                    source.seq.to_string(),
                    format_metric(source.metric),
                    format_ms(source.expires_in_ms),
                ]
            })
            .collect::<Vec<_>>();
        table(&["DST", "SEQ", "METRIC", "EXPIRES"], &rows);
    }
    println!();
    println!("PENDING SEQNO REQUESTS ({})", status.requests.len());
    if status.requests.is_empty() {
        println!("  (none)");
    } else {
        let rows = status
            .requests
            .iter()
            .map(|request| {
                vec![
                    node_label(names, request.dst),
                    request.seq.to_string(),
                    request.retries.to_string(),
                    format_ms(request.expires_in_ms),
                ]
            })
            .collect::<Vec<_>>();
        table(&["DST", "SEQ", "RETRIES", "EXPIRES"], &rows);
    }
}

fn print_full_mesh_peers(status: FullMeshStatus, names: &HashMap<NodeId, String>) {
    println!(
        "FULL MESH PEERS ({}, session 0x{:X})",
        status.peers.len(),
        status.session
    );
    if status.peers.is_empty() {
        println!("  (none)");
    } else {
        let rows = status
            .peers
            .iter()
            .map(|peer| {
                let rekey = format_ms(peer.last_rekey_ms);
                let mtu = match (peer.path_mtu, peer.mpls_mtu) {
                    (Some(path), Some(mpls)) if path != mpls => {
                        format!("{path}/mpls:{mpls} {}", peer.mtu_state)
                    }
                    (Some(path), _) => format!("{path} {}", peer.mtu_state),
                    _ => format!("- {}", peer.mtu_state),
                };
                vec![
                    node_label(names, peer.node),
                    peer.interface.as_deref().unwrap_or("-").to_owned(),
                    if peer.initiator {
                        "initiator"
                    } else {
                        "responder"
                    }
                    .to_owned(),
                    peer.conn_gen.to_string(),
                    format_state(peer.state).to_owned(),
                    mtu,
                    format_bytes(peer.sent),
                    format_bytes(peer.received),
                    format_ms(peer.last_recv_ms),
                    rekey,
                    peer.key_index
                        .map_or("-".to_owned(), |index| u8::from(index).to_string()),
                    peer.selected_candidate.as_deref().unwrap_or("-").to_owned(),
                ]
            })
            .collect::<Vec<_>>();
        table(
            &[
                "NODE",
                "IFACE",
                "ROLE",
                "GEN",
                "STATE",
                "MTU",
                "TX",
                "RX",
                "LAST RX",
                "REKEY",
                "KEY",
                "CANDIDATE",
            ],
            &rows,
        );
    }
    if !status.pending.is_empty() {
        println!();
        println!("PENDING ({})", status.pending.len());
        let rows = status
            .pending
            .iter()
            .map(|pending| {
                vec![
                    node_label(names, pending.node),
                    format_ms(pending.retry_in_ms),
                    format_ms(pending.backoff_ms as i64),
                ]
            })
            .collect::<Vec<_>>();
        table(&["NODE", "RETRY IN", "BACKOFF"], &rows);
    }
}

fn print_nodes(mut nodes: Vec<NodeInfo>) {
    nodes.sort_by_key(|node| node.id);
    println!("NODES ({})", nodes.len());
    if nodes.is_empty() {
        println!("  (none)");
        return;
    }
    let rows = nodes
        .iter()
        .map(|node| {
            let label = if node.name.is_empty() {
                format!("{:X}", node.id)
            } else {
                format!("{} ({:X})", node.name, node.id)
            };
            vec![label]
        })
        .collect::<Vec<_>>();
    table(&["NODE"], &rows);
}

fn print_servers(servers: Vec<ServerInfo>, names: &HashMap<NodeId, String>) {
    println!("SERVERS ({})", servers.len());
    if servers.is_empty() {
        println!("  (none)");
        return;
    }
    let rows = servers
        .iter()
        .map(|server| {
            let state = if server.connecting {
                "connecting"
            } else if server.connected {
                "connected"
            } else if server.node.is_some() {
                "resolved"
            } else {
                "pending"
            };
            vec![
                server.url.clone(),
                server
                    .node
                    .map_or_else(|| "-".to_owned(), |node| node_label(names, node)),
                state.to_owned(),
            ]
        })
        .collect::<Vec<_>>();
    table(&["URL", "NODE", "STATE"], &rows);
}

fn print_info(info: DaemonInfo) {
    println!("CRYONET {}", info.version);
    let node = if info.name.is_empty() {
        format!("0x{:X}", info.id)
    } else {
        format!("{} (0x{:X})", info.name, info.id)
    };
    kv("NODE", node);
    kv("UPTIME", format_ms(info.uptime_ms as i64));
    kv("INTERFACE", info.interface);
    kv(
        "MTU",
        if info.mtu == 0 {
            "auto".to_owned()
        } else {
            info.mtu.to_string()
        },
    );
    kv("LISTEN", info.listen);
    kv(
        "PACKET INFO",
        if info.packet_information { "on" } else { "off" },
    );
    kv("MPLS", if info.mpls { "on" } else { "off" });
    kv(
        "PMTU",
        if info.pmtu {
            format!("on (headroom {})", info.mpls_headroom)
        } else {
            "off".to_owned()
        },
    );
    kv("CONTROL", info.ctl_path);
    kv("LOCAL IPS", join_or_dash(&info.local_ips));
    kv("STUN SERVERS", join_or_dash(&info.stun_servers));
    kv("FILTERS", join_or_dash(&info.candidate_filter_prefixes));
}

fn print_stats(stats: Stats) {
    println!("STATS (uptime {})", format_ms(stats.uptime_ms as i64));
    let mesh = &stats.mesh;
    kv(
        "MESH",
        format!(
            "links {} · routes {} · rx {} · tx {} · forwarded {}",
            mesh.links, mesh.routes, mesh.received, mesh.sent, mesh.forwarded
        ),
    );
    kv(
        "DROPS",
        format!(
            "ttl {} · duplicate {} · unreachable {} · dispatch full {}",
            mesh.dropped_ttl,
            mesh.dropped_duplicate,
            mesh.dropped_unreachable,
            mesh.dropped_dispatch_full
        ),
    );
    kv(
        "RELIABLE",
        format!(
            "pending {} · retries {} · given up {} · acked {}",
            mesh.reliable_pending,
            mesh.reliable_retries,
            mesh.reliable_given_up,
            mesh.reliable_acked
        ),
    );
    let igp = &stats.igp;
    kv(
        "IGP",
        format!(
            "routes {} · selected {} · neighbors {} · sources {} · requests {}",
            igp.routes, igp.selected, igp.neighbors, igp.sources, igp.requests
        ),
    );
    kv(
        "IGP TX",
        format!(
            "hello {} · update {} · route request {} · seqno request {}",
            igp.hellos_sent, igp.updates_sent, igp.route_requests, igp.seqno_requests
        ),
    );
    kv(
        "IGP RX",
        format!(
            "hello {} · update {}",
            igp.hellos_received, igp.updates_received
        ),
    );
    let fullmesh = &stats.fullmesh;
    kv(
        "FULL MESH",
        format!(
            "peers {} · connected {} · connecting {} · pending {} · tx {} · rx {}",
            fullmesh.peers,
            fullmesh.connected,
            fullmesh.connecting,
            fullmesh.pending,
            format_bytes(fullmesh.sent),
            format_bytes(fullmesh.received)
        ),
    );
}

#[derive(Debug, Parser)]
struct Args {
    /// Path to the Cryonet control socket.
    #[arg(short, long, env, value_name = "FILE")]
    ctl_path: Option<PathBuf>,
    #[clap(subcommand)]
    subcommand: Subcommand,
}

#[derive(Debug, Parser)]
enum Subcommand {
    #[clap(alias = "l")]
    Links,
    #[clap(alias = "r")]
    Routes,
    #[clap(alias = "ir")]
    IgpRoutes,
    #[clap(alias = "is")]
    IgpStatus,
    #[clap(alias = "fmp")]
    FullMeshPeers,
    #[clap(alias = "i")]
    Info,
    #[clap(alias = "s")]
    Stats,
    #[clap(alias = "n")]
    Nodes,
    #[clap(alias = "sv")]
    Servers,
    Ping {
        #[clap(value_parser = maybe_hex::<NodeId>)]
        node_id: NodeId,
    },
}

fn resolve_ctl_path(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    let mut candidates = vec![PathBuf::from("/run/cryonet/cryonet.ctl")];
    if let Ok(dir) = var("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(dir).join("cryonet").join("cryonet.ctl"));
    }
    if let Some(path) = candidates.iter().find(|path| path.exists()) {
        return Ok(path.clone());
    }
    bail!(
        "no Cryonet control socket found, tried: {}",
        candidates
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let ctl_path = resolve_ctl_path(args.ctl_path)?;
    let names = fetch_names(&ctl_path, Duration::from_secs(5)).await;

    let time = Instant::now();
    let request = match args.subcommand {
        Subcommand::Links => CryonetUapi::GetLinks,
        Subcommand::Routes => CryonetUapi::GetRoutes,
        Subcommand::IgpRoutes => CryonetUapi::GetIgpRoutes,
        Subcommand::IgpStatus => CryonetUapi::GetIgpStatus,
        Subcommand::FullMeshPeers => CryonetUapi::GetFullMeshPeers,
        Subcommand::Info => CryonetUapi::GetInfo,
        Subcommand::Stats => CryonetUapi::GetStats,
        Subcommand::Nodes => CryonetUapi::GetNodes,
        Subcommand::Servers => CryonetUapi::GetServers,
        Subcommand::Ping { node_id } => CryonetUapi::Ping(node_id),
    };
    let timeout = match request {
        CryonetUapi::Ping(_) => Duration::from_secs(65),
        _ => Duration::from_secs(10),
    };
    let response = request_once(&ctl_path, &request, timeout).await?;

    match response {
        CryonetUapi::GetLinksResponse(links) => print_links(links, &names),
        CryonetUapi::GetRoutesResponse(routes) => print_routes(routes, &names),
        CryonetUapi::GetIgpRoutesResponse(routes) => print_igp_routes(routes, &names),
        CryonetUapi::GetIgpStatusResponse(status) => print_igp_status(status, &names),
        CryonetUapi::GetFullMeshPeersResponse(status) => print_full_mesh_peers(status, &names),
        CryonetUapi::GetNodesResponse(nodes) => print_nodes(nodes),
        CryonetUapi::GetServersResponse(servers) => print_servers(servers, &names),
        CryonetUapi::GetInfoResponse(info) => print_info(info),
        CryonetUapi::GetStatsResponse(stats) => print_stats(stats),
        CryonetUapi::Pong => {
            println!("PONG  {} ms", time.elapsed().as_millis());
        }
        CryonetUapi::Error(message) => {
            eprintln!("error: {message}");
            std::process::exit(1);
        }
        _ => println!("Unexpected response: {response:?}"),
    }

    Ok(())
}
