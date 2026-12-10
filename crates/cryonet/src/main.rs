#![feature(try_blocks)]
#![allow(clippy::new_ret_no_self)]
use std::{
    collections::HashMap,
    env::var,
    future::pending,
    net::{Ipv6Addr, SocketAddr},
    path::PathBuf,
    rc::Rc,
    str::FromStr,
    sync::Arc,
};

use crate::{
    connection::ConnManager,
    fullmesh::{FullMesh, registry::Registry, tun::TunManager},
    mesh::{Mesh, igp::Igp},
};
use anyhow::{Result, bail};
use cidr::{AnyIpCidr, Ipv6Cidr};
use clap::Parser;
use cryonet_uapi::DaemonInfo;
use tokio::{sync::Mutex, task::LocalSet};
use tracing::warn;
use tracing_subscriber::EnvFilter;

mod connection;
mod errors;
mod fullmesh;
mod mesh;
mod metrics;
mod state;
mod transport;
mod uapi;
mod utils;

use crate::uapi::Uapi;

#[derive(Debug, Parser)]
struct Args {
    #[clap(env = "NODE_NAME", long)]
    name: Option<String>,
    #[clap(env = "NODE_ID", long, value_parser = clap_num::maybe_hex::<u64>)]
    id: Option<u64>,
    /// Persist the generated node ID across restarts.
    ///
    /// The ID is stored in `id` next to the control socket unless
    /// `--persist-id-file` is set. Cannot be combined with `--id`.
    #[clap(env, long, conflicts_with = "id")]
    persist_id: bool,
    /// File used by `--persist-id`; ignored when `--persist-id` is not set.
    #[clap(env, long, value_name = "FILE")]
    persist_id_file: Option<PathBuf>,
    /// Shared token for mutual authentication of WebSocket links.
    ///
    /// Every node in the mesh must use the same token. It is never sent over
    /// the wire; peers prove knowledge of it with an HMAC challenge-response.
    #[clap(env, long, short)]
    token: Option<String>,
    #[clap(env, long, short, default_value = "0.0.0.0:2333")]
    listen: SocketAddr,
    #[clap(env, long, short, value_delimiter = ',')]
    servers: Vec<String>,
    #[clap(env, long, value_delimiter = ',')]
    stun_servers: Vec<String>,
    #[clap(env, long, short, value_parser = AnyIpCidr::from_str, value_delimiter = ',')]
    candidate_filter_prefixes: Vec<AnyIpCidr>,
    #[clap(
        env,
        long,
        default_value = "cn",
        help = "Prefix of per-peer TUN interface names; the node ID is appended in base32, so at most 2 characters fit"
    )]
    interface_prefix: String,
    #[clap(env, long, default_value_t = false)]
    enable_packet_information: bool,
    #[clap(env, long, default_value_t = false)]
    enable_mpls: bool,
    /// MPLS label/PW headroom reserved from the IP-side MTU.
    #[clap(env, long, default_value_t = 0)]
    mpls_headroom: u16,
    /// Lower bound and black-hole fallback path MTU (default: IPv6 minimum).
    #[clap(env, long, default_value_t = 1280, value_parser = clap::value_parser!(u16).range(576..=9000))]
    pmtu_floor: u16,
    /// Disable path MTU probing and ICMP too-big generation.
    #[clap(env, long, default_value_t = false)]
    no_pmtu: bool,
    #[clap(env, long)]
    ipv6_prefix: Option<Ipv6Cidr>,
    #[clap(env, long, default_value_t = 128, value_parser = clap::value_parser!(u8).range(0..=128))]
    ipv6_subnet: u8,
    #[clap(env, long)]
    ctl_path: Option<PathBuf>,
    /// TUN interface MTU. Defaults to the value computed from a 1500-byte underlay.
    #[clap(env, long, value_parser = clap::value_parser!(u16).range(576..=65535))]
    mtu: Option<u16>,
    /// Disable encryption for private-network peers (insecure).
    #[clap(env, long, default_value_t = false)]
    no_encrypt_local: bool,
    /// Serve Prometheus metrics at this HTTP address.
    #[clap(env, long)]
    metrics_listen: Option<SocketAddr>,
}

fn default_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_default()
}

fn ipv6_address(prefix: Ipv6Cidr, id: u64) -> Result<Ipv6Addr> {
    if prefix.network_length() > 64 {
        bail!("IPv6 prefix must be at most /64");
    }
    let mut octets = prefix.first_address().octets();
    // Derive the interface identifier from the node ID so the address stays
    // the same across restarts.
    octets[8..].copy_from_slice(&id.to_be_bytes());
    Ok(Ipv6Addr::from(octets))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    if args.enable_mpls && !args.enable_packet_information {
        bail!("--enable-mpls requires --enable-packet-information");
    }
    let pmtu = !args.no_pmtu;
    if pmtu && args.mtu.is_some_and(|mtu| mtu > 1500) {
        bail!("--mtu above 1500 is not supported while PMTU is enabled");
    }
    if args.mpls_headroom > 0 && args.mtu.is_some_and(|mtu| mtu <= args.mpls_headroom) {
        bail!("--mtu must be greater than --mpls-headroom");
    }
    if args.enable_mpls && pmtu && args.mpls_headroom == 0 {
        warn!(
            "--enable-mpls without --mpls-headroom: full-size IP packets may not fit after label imposition"
        );
    }
    let ctl_path = match (
        args.ctl_path,
        var("RUNTIME_DIRECTORY"),
        var("XDG_RUNTIME_DIR"),
    ) {
        (Some(path), _, _) => path,
        (None, Ok(dir), _) => PathBuf::from(dir).join("cryonet.ctl"),
        (None, Err(_), Ok(dir)) => PathBuf::from(dir).join("cryonet").join("cryonet.ctl"),
        (None, Err(_), Err(_)) => PathBuf::from("cryonet.ctl"),
    };

    LocalSet::new()
        .run_until(async move {
            let result: Result<()> = try {
                let started_at = std::time::Instant::now();
                let id = state::resolve_node_id(
                    args.id,
                    args.persist_id,
                    args.persist_id_file,
                    &ctl_path,
                )?;
                let name = args
                    .name
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(default_name);
                let name: String = name.trim().chars().take(64).collect();
                let ipv6 = args
                    .ipv6_prefix
                    .map(|prefix| ipv6_address(prefix, id))
                    .transpose()?;
                let info = DaemonInfo {
                    id,
                    name: name.clone(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    uptime_ms: 0,
                    interface: format!("{}<id>", args.interface_prefix),
                    mtu: u32::from(args.mtu.unwrap_or(0)),
                    listen: args.listen.to_string(),
                    ctl_path: ctl_path.display().to_string(),
                    packet_information: args.enable_packet_information,
                    mpls: args.enable_mpls,
                    pmtu,
                    mpls_headroom: u32::from(args.mpls_headroom),
                    stun_servers: args.stun_servers.clone(),
                    candidate_filter_prefixes: args
                        .candidate_filter_prefixes
                        .iter()
                        .map(|prefix| prefix.to_string())
                        .collect(),
                    local_ips: Vec::new(),
                };
                if args.enable_mpls {
                    utils::init_mpls()?;
                }
                let mesh = Mesh::new(id);
                let igp = Igp::new(id, mesh.clone()).await?;
                let mgr = ConnManager::new(id, mesh.clone(), args.token, args.servers, args.listen)
                    .await?;
                let ips = Arc::new(Mutex::new(HashMap::new()));
                let dm = Rc::new(Mutex::new(TunManager::new(
                    args.interface_prefix,
                    args.enable_packet_information,
                    args.enable_mpls,
                    args.mpls_headroom,
                    args.pmtu_floor,
                    ipv6,
                    args.ipv6_subnet,
                    args.mtu,
                )?));
                let transport_config = crate::transport::TransportConfig {
                    stun_servers: args
                        .stun_servers
                        .iter()
                        .map(|server| crate::transport::StunServer::parse(server))
                        .collect::<Result<Vec<_>>>()?,
                    candidate_filter_prefixes: args.candidate_filter_prefixes.clone(),
                    pmtu,
                    ..Default::default()
                };
                let registry = Registry::new(id, mesh.clone(), dm.clone(), name, ips).await?;
                let fm = FullMesh::new(
                    id,
                    mesh.clone(),
                    registry.clone(),
                    dm.clone(),
                    transport_config,
                    !args.no_encrypt_local,
                    pmtu,
                )
                .await?;
                let metrics = args.metrics_listen.map(|addr| {
                    let state = metrics::MetricsState::new(
                        mesh.clone(),
                        igp.clone(),
                        fm.clone(),
                        registry.clone(),
                        info.clone(),
                        started_at,
                    );
                    (addr, state)
                });
                let _uapi =
                    Uapi::new(mesh, igp, fm, registry, mgr, info, started_at, ctl_path).await?;
                if let Some((addr, state)) = metrics {
                    metrics::start(addr, state).await?;
                }

                pending().await
            };
            result
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_interface_id_is_derived_from_the_node_id() {
        let prefix: Ipv6Cidr = "2001:db8::/64".parse().unwrap();
        assert_eq!(
            ipv6_address(prefix, 0x1234).unwrap(),
            "2001:db8::1234".parse::<Ipv6Addr>().unwrap()
        );
        assert_eq!(
            ipv6_address(prefix, 0).unwrap(),
            "2001:db8::".parse::<Ipv6Addr>().unwrap()
        );
        assert_eq!(
            ipv6_address(prefix, u64::MAX).unwrap(),
            "2001:db8::ffff:ffff:ffff:ffff".parse::<Ipv6Addr>().unwrap()
        );
    }

    #[test]
    fn ipv6_prefixes_longer_than_a_64_are_rejected() {
        let prefix: Ipv6Cidr = "2001:db8::/65".parse().unwrap();
        assert!(ipv6_address(prefix, 1).is_err());
    }
}
