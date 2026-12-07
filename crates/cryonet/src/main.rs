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
    fullmesh::{
        DeviceManager, IceServer, manager::FullMesh, registry::Registry, tap::TapManager,
        tun::TunManager,
    },
    mesh::{Mesh, igp::Igp},
};
use anyhow::{Result, bail};
use cidr::{AnyIpCidr, Ipv6Cidr};
use clap::Parser;
use cryonet_uapi::DaemonInfo;
use tokio::{sync::Mutex, task::LocalSet};
use tracing_subscriber::EnvFilter;

mod connection;
mod errors;
mod fullmesh;
mod mesh;
mod state;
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
    #[clap(env, long, short)]
    token: Option<String>,
    #[clap(env, long, short, default_value = "0.0.0.0:2333")]
    listen: SocketAddr,
    #[clap(env, long, short, value_delimiter = ',')]
    servers: Vec<String>,
    #[clap(env, long, short, value_parser = parse_rtc_ice_server, value_delimiter = ',')]
    ice_servers: Vec<IceServer>,
    #[clap(env, long, short, value_parser = AnyIpCidr::from_str, value_delimiter = ',')]
    candidate_filter_prefixes: Vec<AnyIpCidr>,
    #[clap(env, long, default_value_t = false)]
    encrypt_local_packets: bool,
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
    #[clap(env, long)]
    ipv6_prefix: Option<Ipv6Cidr>,
    #[clap(env, long, default_value_t = 128, value_parser = clap::value_parser!(u8).range(0..=128))]
    ipv6_subnet: u8,
    #[clap(env, long)]
    ctl_path: Option<PathBuf>,

    #[clap(env, long, default_value_t = false)]
    tap_mode: bool,
    #[clap(env, long, default_value = "cn0")]
    tap_interface_name: String,
}

fn parse_rtc_ice_server(input: &str) -> Result<IceServer> {
    let parts: Vec<_> = input.split('|').collect();
    if parts.len() == 1 {
        Ok(IceServer {
            url: parts[0].to_string(),
            ..Default::default()
        })
    } else if parts.len() == 3 {
        Ok(IceServer {
            url: parts[0].to_string(),
            username: Some(parts[1].to_string()),
            credential: Some(parts[2].to_string()),
        })
    } else {
        bail!("Unexpected ice server: {input}");
    }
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
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,rustrtc=off")),
        )
        .init();
    let args = Args::parse();
    if args.enable_mpls && !args.enable_packet_information {
        bail!("--enable-mpls requires --enable-packet-information");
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
                let (mode, interface) = if args.tap_mode {
                    ("tap".to_owned(), args.tap_interface_name.clone())
                } else {
                    ("tun".to_owned(), format!("{}<id>", args.interface_prefix))
                };
                let info = DaemonInfo {
                    id,
                    name: name.clone(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    uptime_ms: 0,
                    mode,
                    interface,
                    mtu: 1280,
                    listen: args.listen.to_string(),
                    ctl_path: ctl_path.display().to_string(),
                    encrypt_local_packets: args.encrypt_local_packets,
                    packet_information: args.enable_packet_information,
                    mpls: args.enable_mpls,
                    ice_servers: args
                        .ice_servers
                        .iter()
                        .map(|server| server.url.clone())
                        .collect(),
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
                let dm: Rc<Mutex<Box<dyn DeviceManager>>> = if args.tap_mode {
                    Rc::new(Mutex::new(Box::new(TapManager::new(
                        args.tap_interface_name,
                        args.enable_packet_information,
                        args.enable_mpls,
                        ips.clone(),
                        ipv6,
                        args.ipv6_subnet,
                    )?)))
                } else {
                    Rc::new(Mutex::new(Box::new(TunManager::new(
                        args.interface_prefix,
                        args.enable_packet_information,
                        args.enable_mpls,
                        ipv6,
                        args.ipv6_subnet,
                    )?)))
                };
                let registry = Registry::new(id, mesh.clone(), dm.clone(), name, ips).await?;
                let fm = FullMesh::new(
                    id,
                    mesh.clone(),
                    registry.clone(),
                    dm.clone(),
                    args.ice_servers,
                    args.candidate_filter_prefixes,
                    args.encrypt_local_packets,
                )
                .await?;
                let _uapi =
                    Uapi::new(mesh, igp, fm, registry, mgr, info, started_at, ctl_path).await?;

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
