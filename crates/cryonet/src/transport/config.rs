use std::time::Duration;

use anyhow::{Result, bail};
use cidr::AnyIpCidr;

#[derive(Debug, Clone)]
pub struct StunServer {
    pub host: String,
    pub port: u16,
}

impl StunServer {
    pub fn parse(url: &str) -> Result<Self> {
        let rest = url
            .strip_prefix("stun:")
            .ok_or_else(|| anyhow::anyhow!("unsupported STUN URL: {url}"))?;
        let (host, port) = if let Some(rest) = rest.strip_prefix('[') {
            let (host, tail) = rest
                .split_once(']')
                .ok_or_else(|| anyhow::anyhow!("invalid STUN URL: {url}"))?;
            let port = match tail.strip_prefix(':') {
                Some(port) => port.parse::<u16>()?,
                None => 3478,
            };
            (host.to_owned(), port)
        } else if let Some((host, port)) = rest.rsplit_once(':') {
            (host.to_owned(), port.parse::<u16>()?)
        } else {
            (rest.to_owned(), 3478)
        };
        if host.is_empty() {
            bail!("empty STUN host: {url}");
        }
        Ok(Self { host, port })
    }
}

#[derive(Debug, Clone)]
pub struct TransportConfig {
    pub stun_servers: Vec<StunServer>,
    pub candidate_filter_prefixes: Vec<AnyIpCidr>,
    pub include_loopback: bool,
    pub batch_size: usize,
    pub socket_buffer_bytes: usize,
    pub gather_timeout: Duration,
    pub pmtu: bool,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            stun_servers: Vec::new(),
            candidate_filter_prefixes: Vec::new(),
            include_loopback: false,
            batch_size: 64,
            socket_buffer_bytes: 4 * 1024 * 1024,
            gather_timeout: Duration::from_secs(3),
            pmtu: true,
        }
    }
}
