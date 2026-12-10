use std::net::{IpAddr, SocketAddr};

use anyhow::{Result, bail};

pub type CandidateId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateType {
    Host,
    ServerReflexive,
}

impl CandidateType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::ServerReflexive => "srflx",
        }
    }

    fn preference(self) -> u32 {
        match self {
            Self::Host => 126,
            Self::ServerReflexive => 100,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: CandidateId,
    pub address: SocketAddr,
    pub typ: CandidateType,
    pub priority: u32,
    pub related: Option<SocketAddr>,
    pub socket: usize,
}

impl Candidate {
    pub(crate) fn new(
        id: CandidateId,
        address: SocketAddr,
        typ: CandidateType,
        related: Option<SocketAddr>,
        socket: usize,
    ) -> Self {
        let priority = (typ.preference() << 24) | (65535 << 8) | 255;
        Self {
            id,
            address,
            typ,
            priority,
            related,
            socket,
        }
    }

    pub fn to_sdp(&self) -> String {
        let mut parts = vec![
            self.foundation(),
            "1".to_owned(),
            "udp".to_owned(),
            self.priority.to_string(),
            self.address.ip().to_string(),
            self.address.port().to_string(),
            "typ".to_owned(),
            self.typ.as_str().to_owned(),
        ];
        if let Some(related) = self.related {
            parts.push("raddr".to_owned());
            parts.push(related.ip().to_string());
            parts.push("rport".to_owned());
            parts.push(related.port().to_string());
        }
        parts.join(" ")
    }

    fn foundation(&self) -> String {
        format!("{:x}", self.priority as u64 ^ self.address.port() as u64)
    }
}

#[derive(Debug, Clone)]
pub struct RemoteCandidate {
    pub address: SocketAddr,
    pub priority: u32,
}

impl RemoteCandidate {
    pub fn from_sdp(sdp: &str) -> Result<Self> {
        let parts = sdp.split_whitespace().collect::<Vec<_>>();
        if parts.len() < 8 {
            bail!("invalid candidate: {sdp}");
        }
        let priority = parts[3].parse::<u32>()?;
        let address = parse_address(parts[4], parts[5])?;
        match parts[7] {
            "host" | "srflx" => {}
            other => bail!("unsupported candidate type: {other}"),
        }
        Ok(Self { address, priority })
    }
}

fn parse_address(ip: &str, port: &str) -> Result<SocketAddr> {
    let ip = ip.trim_start_matches("candidate:").parse::<IpAddr>()?;
    let port = port.parse::<u16>()?;
    Ok(SocketAddr::new(ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_roundtrips() {
        let c = Candidate::new(
            0,
            "192.0.2.1:5000".parse().unwrap(),
            CandidateType::Host,
            None,
            0,
        );
        let sdp = c.to_sdp();
        let r = RemoteCandidate::from_sdp(&sdp).unwrap();
        assert_eq!(r.address, c.address);
        assert_eq!(r.priority, c.priority);
    }

    #[test]
    fn srflx_parse() {
        let r = RemoteCandidate::from_sdp(
            "1 1 udp 16777215 203.0.113.1 6000 typ srflx raddr 192.0.2.1 rport 5000",
        )
        .unwrap();
        assert_eq!(r.address, "203.0.113.1:6000".parse().unwrap());
    }

    #[test]
    fn ipv6_candidate_roundtrips() {
        let c = Candidate::new(
            0,
            "[2001:db8::1]:5000".parse().unwrap(),
            CandidateType::Host,
            None,
            0,
        );
        let r = RemoteCandidate::from_sdp(&c.to_sdp()).unwrap();
        assert_eq!(r.address, c.address);
    }
}
