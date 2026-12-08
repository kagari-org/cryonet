use std::{
    collections::VecDeque,
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use aes_gcm::{Aes128Gcm, Key, KeyInit, Nonce, aead::Aead};
use anyhow::{Result, bail};
use bytes::{Bytes, BytesMut};
use tokio::sync::watch;
use tracing::debug;

const DEFAULT_UNDERLAY_MTU: u16 = 1500;
const ENCRYPTED_OVERHEAD: u16 = 4 + 16 + 28;
const PLAINTEXT_OVERHEAD: u16 = 4 + 28;

use crate::transport::RouteHandle;
use crate::{mesh::packet::NodeId, utils::Instant};

#[derive(Debug, Clone, Copy)]
pub(crate) struct PathKey {
    pub(crate) index: bool,
    pub(crate) key: Key<Aes128Gcm>,
}

pub(crate) enum ProbeRole {
    Initiator,
    Responder,
}

#[derive(Clone)]
pub(crate) struct Traffic {
    sent: Arc<AtomicU64>,
    received: Arc<AtomicU64>,
    last_rx: Arc<AtomicU64>,
    epoch: Instant,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TrafficSnapshot {
    pub(crate) sent: u64,
    pub(crate) received: u64,
    pub(crate) last_rx: Option<Instant>,
}

impl Traffic {
    pub(crate) fn new() -> Self {
        Self {
            sent: Arc::new(AtomicU64::new(0)),
            received: Arc::new(AtomicU64::new(0)),
            last_rx: Arc::new(AtomicU64::new(0)),
            epoch: Instant::now(),
        }
    }

    fn mark_sent(&self, len: usize) {
        self.sent.fetch_add(len as u64, Ordering::Relaxed);
    }

    fn mark_received(&self, len: usize) {
        self.received.fetch_add(len as u64, Ordering::Relaxed);
        self.last_rx
            .store(self.epoch.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> TrafficSnapshot {
        let last = self.last_rx.load(Ordering::Relaxed);
        TrafficSnapshot {
            sent: self.sent.load(Ordering::Relaxed),
            received: self.received.load(Ordering::Relaxed),
            last_rx: (last != 0).then(|| self.epoch + Duration::from_nanos(last)),
        }
    }
}

pub(crate) struct PathSender {
    id: NodeId,
    peer_id: NodeId,
    route: Arc<RouteHandle>,
    key: watch::Receiver<Option<PathKey>>,
    aes: Aes128Gcm,
    counter: u32,
    encrypt_local: bool,
    traffic: Traffic,
}

impl PathSender {
    pub(crate) fn new(
        id: NodeId,
        peer_id: NodeId,
        route: Arc<RouteHandle>,
        key: watch::Receiver<Option<PathKey>>,
        traffic: Traffic,
        encrypt_local: bool,
    ) -> Self {
        let mut aes = Aes128Gcm::new(&[0u8; 16].into());
        if let Some(key) = *key.borrow() {
            aes = Aes128Gcm::new(&key.key);
        }
        Self {
            id,
            peer_id,
            route,
            key,
            aes,
            counter: 1,
            encrypt_local,
            traffic,
        }
    }

    fn should_encrypt(&self) -> bool {
        self.encrypt_local || !is_private(self.route.remote())
    }

    pub(crate) fn tun_mtu(&self) -> u16 {
        let overhead = if self.should_encrypt() {
            ENCRYPTED_OVERHEAD
        } else {
            PLAINTEXT_OVERHEAD
        };
        DEFAULT_UNDERLAY_MTU.saturating_sub(overhead)
    }

    fn sync_key(&mut self) -> Result<bool> {
        if !self.key.has_changed()? {
            return Ok(false);
        }
        let Some(key) = *self.key.borrow_and_update() else {
            bail!("encryption key is not set");
        };
        self.aes = Aes128Gcm::new(&key.key);
        self.counter = 1;
        Ok(true)
    }

    pub(crate) async fn send(&mut self, data: Bytes) -> Result<usize> {
        let sent = self.send_batch(std::slice::from_ref(&data)).await?;
        Ok(sent)
    }

    pub(crate) async fn send_batch(&mut self, data: &[Bytes]) -> Result<usize> {
        let encrypt = self.should_encrypt();
        if encrypt {
            self.sync_key()?;
        }
        let key = self.key.borrow().as_ref().copied();
        let mut packets = Vec::with_capacity(data.len());
        for data in data {
            if encrypt {
                let key = key.ok_or_else(|| anyhow::anyhow!("encryption key is not set"))?;
                if self.counter >= 0b00011111_11111111_11111111_11111111 {
                    bail!("counter overflow");
                }
                let mut nonce_header = 0b10000000_00000000_00000000_00000000 | self.counter;
                if self.id > self.peer_id {
                    nonce_header |= 0b01000000_00000000_00000000_00000000;
                }
                if key.index {
                    nonce_header |= 0b00100000_00000000_00000000_00000000;
                }
                let nonce_header = nonce_header.to_be_bytes();
                let mut nonce = [0u8; 12];
                nonce[8..].copy_from_slice(&nonce_header);
                let nonce = Nonce::from_slice(&nonce);
                let encrypted = self
                    .aes
                    .encrypt(nonce, data.as_ref())
                    .map_err(|_| anyhow::anyhow!("encryption failed"))?;
                self.counter += 1;
                let mut packet = BytesMut::with_capacity(nonce_header.len() + encrypted.len());
                packet.extend_from_slice(&nonce_header);
                packet.extend_from_slice(&encrypted);
                self.traffic.mark_sent(data.len());
                packets.push(packet.freeze());
            } else {
                let header = 0b10000000_00000000_00000000_00000000u32.to_be_bytes();
                let mut packet = BytesMut::with_capacity(header.len() + data.len());
                packet.extend_from_slice(&header);
                packet.extend_from_slice(data);
                self.traffic.mark_sent(data.len());
                packets.push(packet.freeze());
            }
        }
        self.route.send_batch(&packets).await?;
        Ok(packets.len())
    }
}

pub(crate) struct PathReceiver {
    route: Arc<RouteHandle>,
    key: watch::Receiver<Option<PathKey>>,
    aes: [Aes128Gcm; 2],
    replay: [ReplayWindow; 2],
    traffic: Traffic,
    pending: VecDeque<Bytes>,
    encrypt_local: bool,
}

impl PathReceiver {
    pub(crate) fn new(
        route: Arc<RouteHandle>,
        key: watch::Receiver<Option<PathKey>>,
        traffic: Traffic,
        encrypt_local: bool,
    ) -> Self {
        let mut receiver = Self {
            route,
            key,
            aes: [
                Aes128Gcm::new(&[0u8; 16].into()),
                Aes128Gcm::new(&[0u8; 16].into()),
            ],
            replay: [ReplayWindow::new(), ReplayWindow::new()],
            traffic,
            pending: VecDeque::new(),
            encrypt_local,
        };
        if let Some(key) = *receiver.key.borrow() {
            receiver.aes[usize::from(key.index)] = Aes128Gcm::new(&key.key);
        }
        receiver
    }

    fn sync_key(&mut self) -> Result<()> {
        if self.key.has_changed()?
            && let Some(key) = *self.key.borrow_and_update()
        {
            let index = usize::from(key.index);
            self.aes[index] = Aes128Gcm::new(&key.key);
            self.replay[index].reset();
        }
        Ok(())
    }

    fn decrypt(&mut self, data: Bytes) -> Result<Bytes> {
        if data.len() < 4 {
            bail!("received packet is too short");
        }
        let counter = u32::from_be_bytes([data[0], data[1], data[2], data[3]])
            & 0b00011111_11111111_11111111_11111111;
        if counter == 0 {
            if self.encrypt_local || !is_private(self.route.remote()) {
                bail!("received unexpected unencrypted packet");
            }
            self.traffic.mark_received(data.len() - 4);
            return Ok(data.slice(4..));
        }
        let index = usize::from((data[0] >> 5) & 1 == 1);
        let mut nonce = [0u8; 12];
        nonce[8..].copy_from_slice(&data[0..4]);
        let nonce = Nonce::from_slice(&nonce);
        let decrypted = self.aes[index]
            .decrypt(nonce, &data[4..])
            .map_err(|_| anyhow::anyhow!("decryption failed"))?;
        if !self.replay[index].check(counter) {
            bail!("received replayed or stale packet");
        }
        self.traffic.mark_received(decrypted.len());
        Ok(Bytes::from(decrypted))
    }

    pub(crate) async fn recv(&mut self) -> Result<(Bytes, std::net::SocketAddr)> {
        if let Some(packet) = self.pending.pop_front() {
            return Ok((packet, self.route.remote()));
        }
        let mut batch = self.recv_batch().await?;
        if batch.is_empty() {
            bail!("empty batch");
        }
        let first = batch.remove(0);
        self.pending.extend(batch);
        Ok((first, self.route.remote()))
    }

    pub(crate) async fn recv_batch(&mut self) -> Result<Vec<Bytes>> {
        let packets = self.route.recv_batch().await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                anyhow::Error::new(crate::errors::CryonetError::ChannelClosed)
            } else {
                anyhow::Error::from(err)
            }
        })?;
        self.sync_key()?;
        let mut out = Vec::with_capacity(packets.len());
        for packet in packets {
            match self.decrypt(packet) {
                Ok(packet) => out.push(packet),
                Err(err) => debug!("dropping invalid data packet: {err}"),
            }
        }
        Ok(out)
    }
}

fn is_private(addr: std::net::SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback() || ip.is_unicast_link_local(),
    }
}

struct ReplayWindow {
    max: u32,
    bitmap: [u64; 16],
}

impl ReplayWindow {
    fn new() -> Self {
        Self {
            max: 0,
            bitmap: [0; 16],
        }
    }

    fn reset(&mut self) {
        self.max = 0;
        self.bitmap.fill(0);
    }

    fn check(&mut self, counter: u32) -> bool {
        if counter > self.max {
            let shift = (counter - self.max) as usize;
            if shift >= 1024 {
                self.bitmap.fill(0);
            } else {
                self.shift(shift);
            }
            self.max = counter;
            self.bitmap[0] |= 1;
            return true;
        }
        let diff = (self.max - counter) as usize;
        if diff >= 1024 {
            return false;
        }
        let word = diff / 64;
        let bit = diff % 64;
        if self.bitmap[word] & (1 << bit) != 0 {
            return false;
        }
        self.bitmap[word] |= 1 << bit;
        true
    }

    fn shift(&mut self, shift: usize) {
        if shift == 0 {
            return;
        }
        let word_shift = shift / 64;
        let bit_shift = shift % 64;
        let mut next = [0u64; 16];
        for (i, slot) in next.iter_mut().enumerate() {
            if i < word_shift {
                continue;
            }
            let source = i - word_shift;
            *slot = self.bitmap[source] << bit_shift;
            if bit_shift != 0 && source > 0 {
                *slot |= self.bitmap[source - 1] >> (64 - bit_shift);
            }
        }
        self.bitmap = next;
    }
}

#[cfg(test)]
mod tests {
    use super::ReplayWindow;

    #[test]
    fn replay_window_rejects_duplicates() {
        let mut w = ReplayWindow::new();
        assert!(w.check(1));
        assert!(!w.check(1));
        assert!(w.check(2));
        assert!(w.check(100));
        assert!(!w.check(100));
        assert!(w.check(50));
    }

    #[test]
    fn replay_window_accepts_large_jump() {
        let mut w = ReplayWindow::new();
        assert!(w.check(1));
        assert!(w.check(10000));
        assert!(!w.check(1));
    }
}

#[cfg(test)]
mod encrypted_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::transport::{Transport, TransportConfig};
    use bytes::Bytes;

    use crate::fullmesh::session::Session;

    #[tokio::test]
    async fn encrypted_route_roundtrip() {
        let config = TransportConfig {
            include_loopback: true,
            ..Default::default()
        };
        let a = Transport::gather(config.clone()).await.unwrap();
        let b = Transport::gather(config).await.unwrap();
        let a_candidate = a.candidates()[0].clone();
        let b_candidate = b.candidates()[0].clone();
        let route_a = Arc::new(
            a.open_route(a_candidate.id, b_candidate.address)
                .await
                .unwrap(),
        );
        let route_b = Arc::new(
            b.open_route(b_candidate.id, a_candidate.address)
                .await
                .unwrap(),
        );
        let mut session_a = Session::new(1);
        let mut session_b = Session::new(1);
        session_a.derive(session_b.public_key()).unwrap();
        session_b.derive(session_a.public_key()).unwrap();
        let (mut sender, _, _) = session_a.attachment(1, 2, route_a, true);
        let (_, mut receiver, _) = session_b.attachment(2, 1, route_b, true);
        sender.send(Bytes::from_static(b"hello")).await.unwrap();
        let packets = tokio::time::timeout(Duration::from_secs(2), receiver.recv_batch())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(packets, vec![Bytes::from_static(b"hello")]);
    }
}

#[cfg(test)]
mod plaintext_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::transport::{Transport, TransportConfig};
    use bytes::Bytes;

    use crate::fullmesh::session::Session;

    #[tokio::test]
    async fn plaintext_route_roundtrip_for_private_peer() {
        let config = TransportConfig {
            include_loopback: true,
            ..Default::default()
        };
        let a = Transport::gather(config.clone()).await.unwrap();
        let b = Transport::gather(config).await.unwrap();
        let a_candidate = a.candidates()[0].clone();
        let b_candidate = b.candidates()[0].clone();
        let route_a = Arc::new(
            a.open_route(a_candidate.id, b_candidate.address)
                .await
                .unwrap(),
        );
        let route_b = Arc::new(
            b.open_route(b_candidate.id, a_candidate.address)
                .await
                .unwrap(),
        );
        let mut session_a = Session::new(1);
        let mut session_b = Session::new(1);
        session_a.derive(session_b.public_key()).unwrap();
        session_b.derive(session_a.public_key()).unwrap();
        let (mut sender, _, _) = session_a.attachment(1, 2, route_a, false);
        let (_, mut receiver, _) = session_b.attachment(2, 1, route_b, false);
        sender.send(Bytes::from_static(b"hello")).await.unwrap();
        let packets = tokio::time::timeout(Duration::from_secs(2), receiver.recv_batch())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(packets, vec![Bytes::from_static(b"hello")]);
    }
}

#[cfg(test)]
mod private_tests {
    use super::is_private;

    #[test]
    fn private_address_detection() {
        assert!(is_private("192.168.1.1:1".parse().unwrap()));
        assert!(is_private("10.0.0.1:1".parse().unwrap()));
        assert!(is_private("127.0.0.1:1".parse().unwrap()));
        assert!(!is_private("8.8.8.8:1".parse().unwrap()));
        assert!(!is_private("[2001:4860:4860::8888]:1".parse().unwrap()));
    }
}
