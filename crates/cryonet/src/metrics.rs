use std::{fmt::Write as _, net::SocketAddr, time::Instant};

use anyhow::{Context, Result};
use cryonet_uapi::{ConnState, DaemonInfo, FullMeshStatus, Stats};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tracing::{debug, info, warn};

use crate::{
    fullmesh::{FullMeshHandle, registry::RegistryHandle},
    mesh::{MeshHandle, igp::IgpHandle},
    uapi::collect_stats,
};

const MAX_HEADER_BYTES: usize = 8 * 1024;

#[derive(Clone)]
pub(crate) struct MetricsState {
    mesh: MeshHandle,
    igp: IgpHandle,
    fm: FullMeshHandle,
    registry: RegistryHandle,
    info: DaemonInfo,
    started_at: Instant,
}

impl MetricsState {
    pub(crate) fn new(
        mesh: MeshHandle,
        igp: IgpHandle,
        fm: FullMeshHandle,
        registry: RegistryHandle,
        info: DaemonInfo,
        started_at: Instant,
    ) -> Self {
        Self {
            mesh,
            igp,
            fm,
            registry,
            info,
            started_at,
        }
    }

    async fn render(&self) -> Result<String> {
        let peers = self.fm.get_peers().await?;
        let uptime_ms = self.started_at.elapsed().as_millis() as u64;
        let stats =
            collect_stats(&self.mesh, &self.igp, &self.fm, &self.registry, uptime_ms).await?;
        Ok(render_metrics(&self.info, &stats, &peers))
    }
}

pub(crate) async fn start(addr: SocketAddr, state: MetricsState) -> Result<()> {
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind Prometheus metrics listener on {addr}"))?;
    info!("Prometheus metrics available at http://{addr}/metrics");
    tokio::task::spawn_local(serve(listener, state));
    Ok(())
}

async fn serve(listener: TcpListener, state: MetricsState) -> Result<()> {
    loop {
        let (stream, peer) = listener.accept().await.context("metrics accept")?;
        let state = state.clone();
        tokio::task::spawn_local(async move {
            if let Err(err) = handle(stream, state).await {
                debug!("metrics request from {peer} failed: {err:#}");
            }
        });
    }
}

async fn handle(mut stream: TcpStream, state: MetricsState) -> Result<()> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            respond(&mut stream, "431 Request Header Fields Too Large", "").await?;
            return Ok(());
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let request = String::from_utf8_lossy(&buf[..header_end]);
    let mut parts = request.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let path = target.split('?').next().unwrap_or(target);

    if method != "GET" {
        respond(&mut stream, "405 Method Not Allowed", "").await?;
        return Ok(());
    }
    if path != "/metrics" {
        respond(&mut stream, "404 Not Found", "").await?;
        return Ok(());
    }

    let body = match state.render().await {
        Ok(body) => body,
        Err(err) => {
            warn!("failed to collect Prometheus metrics: {err:#}");
            respond(&mut stream, "500 Internal Server Error", "").await?;
            return Ok(());
        }
    };
    respond(&mut stream, "200 OK", &body).await
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) -> Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/plain; version=0.0.4; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

fn render_metrics(info: &DaemonInfo, stats: &Stats, peers: &FullMeshStatus) -> String {
    let mut out = String::with_capacity(8 * 1024);
    let node_id = format!("{:X}", info.id);
    let labels = format!(
        "node_id=\"{node_id}\",node_name=\"{}\",version=\"{}\"",
        escape_label(&info.name),
        escape_label(&info.version)
    );

    metric(
        &mut out,
        "cryonet_build_info",
        "Build and node identity.",
        "gauge",
    );
    let _ = writeln!(out, "cryonet_build_info{{{labels}}} 1");

    metric(
        &mut out,
        "cryonet_uptime_seconds",
        "Process uptime in seconds.",
        "gauge",
    );
    let _ = writeln!(
        out,
        "cryonet_uptime_seconds{{{labels}}} {:.3}",
        stats.uptime_ms as f64 / 1000.0
    );

    let mesh = &stats.mesh;
    gauge(
        &mut out,
        "cryonet_mesh_links",
        "Number of mesh links.",
        mesh.links,
    );
    gauge(
        &mut out,
        "cryonet_mesh_routes",
        "Number of installed mesh routes.",
        mesh.routes,
    );
    counter(
        &mut out,
        "cryonet_mesh_received_bytes_total",
        "Bytes received from mesh links.",
        mesh.received,
    );
    counter(
        &mut out,
        "cryonet_mesh_sent_bytes_total",
        "Bytes sent to mesh links.",
        mesh.sent,
    );
    counter(
        &mut out,
        "cryonet_mesh_forwarded_packets_total",
        "Packets forwarded for other nodes.",
        mesh.forwarded,
    );
    counter(
        &mut out,
        "cryonet_mesh_dropped_ttl_total",
        "Packets dropped because the TTL expired.",
        mesh.dropped_ttl,
    );
    counter(
        &mut out,
        "cryonet_mesh_dropped_duplicate_total",
        "Duplicate reliable packets dropped.",
        mesh.dropped_duplicate,
    );
    counter(
        &mut out,
        "cryonet_mesh_dropped_unreachable_total",
        "Packets dropped without a route.",
        mesh.dropped_unreachable,
    );
    counter(
        &mut out,
        "cryonet_mesh_dropped_dispatch_full_total",
        "Packets dropped because a local dispatcher was full.",
        mesh.dropped_dispatch_full,
    );
    gauge(
        &mut out,
        "cryonet_mesh_reliable_pending",
        "Reliable packets waiting for an ACK.",
        mesh.reliable_pending,
    );
    counter(
        &mut out,
        "cryonet_mesh_reliable_retries_total",
        "Reliable packet retransmissions.",
        mesh.reliable_retries,
    );
    counter(
        &mut out,
        "cryonet_mesh_reliable_given_up_total",
        "Reliable packets abandoned after retries.",
        mesh.reliable_given_up,
    );
    counter(
        &mut out,
        "cryonet_mesh_reliable_acked_total",
        "Reliable packets acknowledged.",
        mesh.reliable_acked,
    );

    let igp = &stats.igp;
    gauge(&mut out, "cryonet_igp_routes", "IGP routes.", igp.routes);
    gauge(
        &mut out,
        "cryonet_igp_selected_routes",
        "Selected IGP routes.",
        igp.selected,
    );
    gauge(
        &mut out,
        "cryonet_igp_neighbors",
        "IGP neighbors.",
        igp.neighbors,
    );
    gauge(&mut out, "cryonet_igp_sources", "IGP sources.", igp.sources);
    gauge(
        &mut out,
        "cryonet_igp_requests",
        "Outstanding IGP route requests.",
        igp.requests,
    );
    counter(
        &mut out,
        "cryonet_igp_hellos_sent_total",
        "IGP hello packets sent.",
        igp.hellos_sent,
    );
    counter(
        &mut out,
        "cryonet_igp_hellos_received_total",
        "IGP hello packets received.",
        igp.hellos_received,
    );
    counter(
        &mut out,
        "cryonet_igp_updates_sent_total",
        "IGP updates sent.",
        igp.updates_sent,
    );
    counter(
        &mut out,
        "cryonet_igp_updates_received_total",
        "IGP updates received.",
        igp.updates_received,
    );
    counter(
        &mut out,
        "cryonet_igp_route_requests_total",
        "IGP route requests sent.",
        igp.route_requests,
    );
    counter(
        &mut out,
        "cryonet_igp_seqno_requests_total",
        "IGP sequence-number requests sent.",
        igp.seqno_requests,
    );

    let fm = &stats.fullmesh;
    gauge(
        &mut out,
        "cryonet_fullmesh_peers",
        "Full-mesh peers.",
        fm.peers,
    );
    gauge(
        &mut out,
        "cryonet_fullmesh_connected_peers",
        "Connected full-mesh peers.",
        fm.connected,
    );
    gauge(
        &mut out,
        "cryonet_fullmesh_connecting_peers",
        "Full-mesh peers currently connecting.",
        fm.connecting,
    );
    gauge(
        &mut out,
        "cryonet_fullmesh_pending_peers",
        "Full-mesh peers waiting for backoff.",
        fm.pending,
    );
    counter(
        &mut out,
        "cryonet_fullmesh_sent_bytes_total",
        "Bytes sent over full-mesh paths.",
        fm.sent,
    );
    counter(
        &mut out,
        "cryonet_fullmesh_received_bytes_total",
        "Bytes received over full-mesh paths.",
        fm.received,
    );

    gauge(
        &mut out,
        "cryonet_registry_nodes",
        "Nodes in the registry.",
        stats.registry.nodes,
    );
    gauge(
        &mut out,
        "cryonet_registry_ips",
        "IPs in the registry.",
        stats.registry.ips,
    );

    let _ = writeln!(
        out,
        "# HELP cryonet_peer_up Whether the full-mesh peer is connected."
    );
    let _ = writeln!(out, "# TYPE cryonet_peer_up gauge");
    let _ = writeln!(
        out,
        "# HELP cryonet_peer_sent_bytes_total Bytes sent to a full-mesh peer."
    );
    let _ = writeln!(out, "# TYPE cryonet_peer_sent_bytes_total counter");
    let _ = writeln!(
        out,
        "# HELP cryonet_peer_received_bytes_total Bytes received from a full-mesh peer."
    );
    let _ = writeln!(out, "# TYPE cryonet_peer_received_bytes_total counter");
    let _ = writeln!(
        out,
        "# HELP cryonet_peer_path_mtu_bytes Current path MTU for a full-mesh peer."
    );
    let _ = writeln!(out, "# TYPE cryonet_peer_path_mtu_bytes gauge");
    let _ = writeln!(
        out,
        "# HELP cryonet_peer_mtu_state Current PMTU state for a full-mesh peer."
    );
    let _ = writeln!(out, "# TYPE cryonet_peer_mtu_state gauge");
    let _ = writeln!(
        out,
        "# HELP cryonet_peer_conn_gen Full-mesh connection generation for a peer."
    );
    let _ = writeln!(out, "# TYPE cryonet_peer_conn_gen gauge");

    for peer in &peers.peers {
        let node = format!("{:X}", peer.node);
        let interface = peer.interface.as_deref().unwrap_or("");
        let peer_labels = format!(
            "node_id=\"{node}\",interface=\"{}\"",
            escape_label(interface)
        );
        let up = u8::from(peer.state == ConnState::Connected);
        let _ = writeln!(out, "cryonet_peer_up{{{peer_labels}}} {up}");
        let _ = writeln!(
            out,
            "cryonet_peer_sent_bytes_total{{{peer_labels}}} {}",
            peer.sent
        );
        let _ = writeln!(
            out,
            "cryonet_peer_received_bytes_total{{{peer_labels}}} {}",
            peer.received
        );
        let _ = writeln!(
            out,
            "cryonet_peer_conn_gen{{{peer_labels}}} {}",
            peer.conn_gen
        );
        if let Some(mtu) = peer.path_mtu {
            let _ = writeln!(out, "cryonet_peer_path_mtu_bytes{{{peer_labels}}} {mtu}");
        }
        let _ = writeln!(
            out,
            "cryonet_peer_mtu_state{{{peer_labels},state=\"{}\"}} 1",
            escape_label(&peer.mtu_state)
        );
    }

    out
}

fn metric(out: &mut String, name: &str, help: &str, kind: &str) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
}

fn gauge(out: &mut String, name: &str, help: &str, value: u64) {
    metric(out, name, help, "gauge");
    let _ = writeln!(out, "{name} {value}");
}

fn counter(out: &mut String, name: &str, help: &str, value: u64) {
    metric(out, name, help, "counter");
    let _ = writeln!(out, "{name} {value}");
}

fn escape_label(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use cryonet_uapi::{FullMeshStats, IgpStats, MeshStats, RegistryStats};

    fn stats() -> Stats {
        Stats {
            uptime_ms: 1234,
            mesh: MeshStats {
                links: 2,
                routes: 3,
                received: 4,
                sent: 5,
                forwarded: 6,
                dropped_ttl: 7,
                dropped_duplicate: 8,
                dropped_unreachable: 9,
                dropped_dispatch_full: 10,
                reliable_pending: 11,
                reliable_retries: 12,
                reliable_given_up: 13,
                reliable_acked: 14,
            },
            igp: IgpStats {
                routes: 1,
                selected: 2,
                neighbors: 3,
                sources: 4,
                requests: 5,
                hellos_sent: 6,
                hellos_received: 7,
                updates_sent: 8,
                updates_received: 9,
                route_requests: 10,
                seqno_requests: 11,
            },
            fullmesh: FullMeshStats {
                peers: 1,
                connected: 1,
                connecting: 0,
                pending: 0,
                sent: 100,
                received: 200,
            },
            registry: RegistryStats { nodes: 1, ips: 2 },
        }
    }

    #[test]
    fn renders_prometheus_names_and_escapes_labels() {
        let info = DaemonInfo {
            id: 0x12,
            name: "node\"a".to_owned(),
            version: "test".to_owned(),
            uptime_ms: 0,
            interface: "cn".to_owned(),
            mtu: 0,
            listen: "0.0.0.0:2333".to_owned(),
            ctl_path: "x".to_owned(),
            packet_information: false,
            mpls: false,
            pmtu: true,
            mpls_headroom: 0,
            stun_servers: Vec::new(),
            candidate_filter_prefixes: Vec::new(),
            local_ips: Vec::new(),
        };
        let peers = FullMeshStatus {
            session: 1,
            peers: Vec::new(),
            pending: Vec::new(),
        };
        let out = render_metrics(&info, &stats(), &peers);
        assert!(out.contains("cryonet_build_info{"));
        assert!(out.contains("node_name=\"node\\\"a\""));
        assert!(out.contains("cryonet_mesh_routes 3"));
        assert!(out.contains("cryonet_fullmesh_sent_bytes_total 100"));
        assert!(out.contains("cryonet_uptime_seconds{"));
    }
}
