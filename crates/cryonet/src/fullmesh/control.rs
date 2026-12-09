use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU16, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::{BufMut, Bytes, BytesMut};

const MAGIC: &[u8; 8] = b"\0\0\0\0CNCT";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 10;
const PROBE_HEADER_LEN: usize = 20;
const KIND_KEEPALIVE: u8 = 1;
const KIND_PROBE: u8 = 2;
const KIND_ACK: u8 = 3;
const KEEPALIVE_FRAME: [u8; HEADER_LEN] =
    [0, 0, 0, 0, b'C', b'N', b'C', b'T', VERSION, KIND_KEEPALIVE];

pub(crate) const PMTU_FLOOR: u16 = 576;
pub(crate) const PMTU_INTERVAL: Duration = Duration::from_secs(60);
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_millis(300);
pub(crate) const PROBE_TRIES: u8 = 2;
pub(crate) const PROBE_TICK: Duration = Duration::from_millis(100);
const SEARCH_STEP: u16 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlFrame {
    Keepalive,
    Probe { token: u64, size: u16 },
    Ack { token: u64, size: u16 },
    Unknown,
}

pub(crate) fn keepalive() -> Bytes {
    Bytes::from_static(&KEEPALIVE_FRAME)
}

pub(crate) fn encode_probe(total_len: u16, token: u64) -> Bytes {
    let len = usize::from(total_len);
    let mut buf = BytesMut::with_capacity(len);
    buf.extend_from_slice(MAGIC);
    buf.put_u8(VERSION);
    buf.put_u8(KIND_PROBE);
    buf.put_u64(token);
    buf.put_u16(total_len);
    buf.resize(len, 0);
    buf.freeze()
}

pub(crate) fn encode_ack(token: u64, size: u16) -> Bytes {
    let mut buf = BytesMut::with_capacity(PROBE_HEADER_LEN);
    buf.extend_from_slice(MAGIC);
    buf.put_u8(VERSION);
    buf.put_u8(KIND_ACK);
    buf.put_u64(token);
    buf.put_u16(size);
    buf.freeze()
}

pub(crate) fn parse(data: &[u8]) -> Option<ControlFrame> {
    if data.len() < HEADER_LEN || &data[..MAGIC.len()] != MAGIC.as_slice() {
        return None;
    }
    if data[8] != VERSION {
        return Some(ControlFrame::Unknown);
    }
    match data[9] {
        KIND_KEEPALIVE => Some(ControlFrame::Keepalive),
        kind @ (KIND_PROBE | KIND_ACK) => {
            if data.len() < PROBE_HEADER_LEN {
                return Some(ControlFrame::Unknown);
            }
            let token = u64::from_be_bytes(data[10..18].try_into().ok()?);
            let size = u16::from_be_bytes(data[18..20].try_into().ok()?);
            if kind == KIND_PROBE && usize::from(size) != data.len() {
                return Some(ControlFrame::Unknown);
            }
            if kind == KIND_PROBE {
                Some(ControlFrame::Probe { token, size })
            } else {
                Some(ControlFrame::Ack { token, size })
            }
        }
        _ => Some(ControlFrame::Unknown),
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MtuState {
    Unknown,
    Searching,
    Confirmed,
    Failed,
}

impl MtuState {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Searching,
            2 => Self::Confirmed,
            3 => Self::Failed,
            _ => Self::Unknown,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Searching => "searching",
            Self::Confirmed => "confirmed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MtuView {
    pub(crate) path_mtu: Option<u16>,
    pub(crate) mpls_mtu: Option<u16>,
    pub(crate) state: &'static str,
}

pub(crate) struct MtuSnapshot {
    limit: AtomicU16,
    state: AtomicU8,
    pi: u16,
    headroom: u16,
    mpls: bool,
}

impl MtuSnapshot {
    pub(crate) fn new(pi: u16, headroom: u16, mpls: bool) -> Self {
        Self {
            limit: AtomicU16::new(0),
            state: AtomicU8::new(0),
            pi,
            headroom,
            mpls,
        }
    }

    pub(crate) fn limit(&self) -> Option<u16> {
        match self.limit.load(Ordering::Relaxed) {
            0 => None,
            limit => Some(limit),
        }
    }

    pub(crate) fn state(&self) -> MtuState {
        MtuState::from_u8(self.state.load(Ordering::Relaxed))
    }

    fn set_state(&self, state: MtuState) {
        self.state.store(state as u8, Ordering::Relaxed);
    }

    fn set_limit(&self, limit: u16) {
        self.limit.store(limit, Ordering::Relaxed);
        self.set_state(MtuState::Confirmed);
    }

    pub(crate) fn view(&self) -> MtuView {
        let Some(limit) = self.limit() else {
            return MtuView {
                path_mtu: None,
                mpls_mtu: None,
                state: self.state().as_str(),
            };
        };
        let mpls_mtu = limit.saturating_sub(self.pi);
        let path_mtu = if self.mpls {
            mpls_mtu.saturating_sub(self.headroom)
        } else {
            mpls_mtu
        };
        MtuView {
            path_mtu: Some(path_mtu),
            mpls_mtu: Some(mpls_mtu),
            state: self.state().as_str(),
        }
    }

    fn is_mpls(&self, packet: &[u8]) -> bool {
        if self.pi == 0 || packet.len() < 4 {
            return false;
        }
        let proto = u16::from_be_bytes([packet[2], packet[3]]);
        proto == 0x8847 || proto == 0x8848
    }

    pub(crate) fn cap_for(&self, packet: &[u8]) -> Option<(usize, u16, bool)> {
        let limit = usize::from(self.limit()?);
        let is_mpls = self.is_mpls(packet);
        let l3 = limit.saturating_sub(usize::from(self.pi));
        let cap_l3 = if self.mpls && !is_mpls {
            l3.saturating_sub(usize::from(self.headroom))
        } else {
            l3
        };
        Some((cap_l3 + usize::from(self.pi), cap_l3 as u16, is_mpls))
    }
}

struct Probe {
    token: u64,
    size: u16,
    deadline: Instant,
    tries: u8,
}

pub(crate) struct MtuProber {
    floor: u16,
    ceiling: u16,
    lo: u16,
    hi: u16,
    active: Option<Probe>,
    next_round: Instant,
    confirm: u8,
    snapshot: Arc<MtuSnapshot>,
}

impl MtuProber {
    pub(crate) fn new(floor: u16, ceiling: u16, snapshot: Arc<MtuSnapshot>, now: Instant) -> Self {
        let floor = floor.max(PROBE_HEADER_LEN as u16).min(ceiling);
        snapshot.set_state(MtuState::Searching);
        Self {
            floor,
            ceiling,
            lo: floor,
            hi: ceiling,
            active: None,
            next_round: now,
            confirm: 0,
            snapshot,
        }
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Option<Bytes> {
        if let Some(active) = &mut self.active {
            if now < active.deadline {
                return None;
            }
            if active.tries < PROBE_TRIES {
                active.tries += 1;
                active.deadline = now + PROBE_TIMEOUT;
                return Some(encode_probe(active.size, active.token));
            }
            let size = active.size;
            self.active = None;
            self.confirm = 0;
            self.hi = size.saturating_sub(1);
        }

        if now < self.next_round {
            return None;
        }
        if self.hi < self.lo {
            self.fail(now);
            return None;
        }
        if self.hi - self.lo < SEARCH_STEP {
            if self.lo < self.hi {
                return Some(self.start(self.hi, now));
            }
            if self.confirm >= 2 {
                self.finish(now);
                return None;
            }
            return Some(self.start(self.lo, now));
        }
        let mid = self.lo + (self.hi - self.lo).div_ceil(2);
        Some(self.start(mid, now))
    }

    fn start(&mut self, size: u16, now: Instant) -> Bytes {
        let token = rand::random();
        self.active = Some(Probe {
            token,
            size,
            deadline: now + PROBE_TIMEOUT,
            tries: 0,
        });
        encode_probe(size, token)
    }

    pub(crate) fn on_ack(&mut self, token: u64, size: u16, now: Instant) {
        let Some(active) = &self.active else {
            return;
        };
        if active.token != token || active.size != size {
            return;
        }
        self.active = None;
        self.lo = self.lo.max(size);
        if self.hi - self.lo < SEARCH_STEP {
            self.confirm += 1;
            if self.confirm >= 2 {
                self.finish(now);
            }
        }
    }

    fn finish(&mut self, now: Instant) {
        self.snapshot.set_limit(self.lo);
        self.next_round = now + PMTU_INTERVAL;
        self.lo = self.floor;
        self.hi = self.ceiling;
        self.confirm = 0;
    }

    fn fail(&mut self, now: Instant) {
        self.snapshot.set_state(MtuState::Failed);
        self.next_round = now + PMTU_INTERVAL;
        self.lo = self.floor;
        self.hi = self.ceiling;
        self.confirm = 0;
        self.active = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_frames_roundtrip() {
        assert_eq!(parse(&keepalive()), Some(ControlFrame::Keepalive));

        let probe = encode_probe(1400, 42);
        assert_eq!(
            parse(&probe),
            Some(ControlFrame::Probe {
                token: 42,
                size: 1400
            })
        );
        assert_eq!(
            parse(&encode_ack(42, 1400)),
            Some(ControlFrame::Ack {
                token: 42,
                size: 1400
            })
        );
    }

    #[test]
    fn data_packets_are_not_control_frames() {
        assert_eq!(parse(&[0x45; 40]), None);
        assert_eq!(parse(&[0x60; 40]), None);
        let mut pi = vec![0u8; 44];
        pi[2] = 0x08;
        assert_eq!(parse(&pi), None);
    }

    #[test]
    fn cap_accounts_for_pi_and_mpls_headroom() {
        let snapshot = MtuSnapshot::new(4, 8, true);
        snapshot.set_limit(1452);

        let mut ip = vec![0u8; 4 + 20];
        ip[2] = 0x08;
        ip[3] = 0x00;
        let (cap_data, cap_l3, is_mpls) = snapshot.cap_for(&ip).unwrap();
        assert_eq!(cap_data, 4 + 1440);
        assert_eq!(cap_l3, 1440);
        assert!(!is_mpls);

        let mut mpls = vec![0u8; 4 + 20];
        mpls[2] = 0x88;
        mpls[3] = 0x47;
        let (cap_data, cap_l3, is_mpls) = snapshot.cap_for(&mpls).unwrap();
        assert_eq!(cap_data, 4 + 1448);
        assert_eq!(cap_l3, 1448);
        assert!(is_mpls);
    }

    #[test]
    fn prober_converges_to_a_reachable_size() {
        let snapshot = Arc::new(MtuSnapshot::new(0, 0, false));
        let mut prober = MtuProber::new(1280, 1452, snapshot.clone(), Instant::now());
        let mut now = Instant::now();
        for _ in 0..64 {
            if let Some(frame) = prober.poll(now) {
                let (token, size) = match parse(&frame).unwrap() {
                    ControlFrame::Probe { token, size } => (token, size),
                    _ => panic!("expected probe"),
                };
                prober.on_ack(token, size, now);
            } else if snapshot.state() == MtuState::Confirmed {
                break;
            }
            now += Duration::from_millis(10);
        }
        assert_eq!(snapshot.state(), MtuState::Confirmed);
        assert_eq!(snapshot.limit(), Some(1452));
    }

    #[test]
    fn prober_respects_a_lower_path_limit() {
        let snapshot = Arc::new(MtuSnapshot::new(0, 0, false));
        let mut prober = MtuProber::new(576, 1452, snapshot.clone(), Instant::now());
        let mut now = Instant::now();
        for _ in 0..256 {
            if let Some(frame) = prober.poll(now) {
                let (token, size) = match parse(&frame).unwrap() {
                    ControlFrame::Probe { token, size } => (token, size),
                    _ => panic!("expected probe"),
                };
                if size <= 1232 {
                    prober.on_ack(token, size, now);
                } else {
                    now += PROBE_TIMEOUT + Duration::from_millis(1);
                }
            } else if snapshot.state() == MtuState::Confirmed {
                break;
            }
            now += Duration::from_millis(10);
        }
        assert_eq!(snapshot.state(), MtuState::Confirmed);
        assert_eq!(snapshot.limit(), Some(1232));
    }
}
