use std::{
    collections::{HashMap, HashSet},
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use tokio::{
    net::{UdpSocket, lookup_host},
    sync::{Mutex, RwLock, mpsc},
    task::JoinHandle,
    time::{self, Instant},
};
use tracing::{debug, trace, warn};

use super::{
    batch::{RecvSlot, recv_mmsg, send_mmsg},
    candidate::{Candidate, CandidateId, CandidateType},
    config::{StunServer, TransportConfig},
    iface, stun,
};

const ROUTE_QUEUE: usize = 8;
const RECV_BUF: usize = 2048;

pub struct Transport {
    inner: Arc<Inner>,
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

pub struct RouteHandle {
    inner: Arc<Route>,
    key: (usize, SocketAddr),
    mux: Arc<Inner>,
}

#[derive(Clone, Debug)]
pub struct ProbePair {
    pub local: String,
    pub remote: String,
    pub score: u64,
    pub local_id: CandidateId,
    pub remote_addr: SocketAddr,
    pub local_mapped: Option<String>,
    pub remote_observed: Option<SocketAddr>,
}

#[derive(Clone, Copy, Debug)]
struct ProbeSuccess {
    index: usize,
    mapped: SocketAddr,
    observed: SocketAddr,
}

pub struct ProbeRegistration {
    inner: Arc<Inner>,
    id: String,
    password: String,
    success_tx: mpsc::Sender<ProbeSuccess>,
    success_rx: mpsc::Receiver<ProbeSuccess>,
}

struct Inner {
    sockets: Vec<Arc<UdpSocket>>,
    candidates: Vec<Candidate>,
    by_addr: HashMap<SocketAddr, CandidateId>,
    routes: RwLock<HashMap<(usize, SocketAddr), Arc<Route>>>,
    probes: Mutex<HashMap<String, String>>,
    probe_txs: Mutex<HashMap<[u8; 12], ProbeTx>>,
    pmtu_supported: bool,
}

struct Route {
    socket: usize,
    remote: SocketAddr,
    tx: mpsc::Sender<Vec<Bytes>>,
    rx: Mutex<Option<mpsc::Receiver<Vec<Bytes>>>>,
}

struct ProbeTx {
    id: String,
    pair: usize,
    password: String,
    tx: mpsc::Sender<ProbeSuccess>,
}

impl Transport {
    pub async fn gather(config: TransportConfig) -> Result<Self> {
        let mut ips = iface::local_ipv4(config.include_loopback)?;
        if config.include_loopback && !ips.contains(&Ipv4Addr::LOCALHOST) {
            ips.push(Ipv4Addr::LOCALHOST);
        }
        let mut sockets = Vec::new();
        let mut pmtu_supported = config.pmtu;
        let mut raw_candidates =
            Vec::<(SocketAddr, CandidateType, Option<SocketAddr>, usize)>::new();
        for ip in ips {
            let socket = UdpSocket::bind(SocketAddr::new(ip.into(), 0))
                .await
                .with_context(|| format!("failed to bind UDP socket on {ip}"))?;
            set_buffers(&socket, config.socket_buffer_bytes);
            if config.pmtu && !set_pmtu(&socket) {
                pmtu_supported = false;
            }
            let socket = Arc::new(socket);
            let local = socket.local_addr()?;
            let socket_idx = sockets.len();
            raw_candidates.push((local, CandidateType::Host, None, socket_idx));
            sockets.push(socket);
        }

        if !sockets.is_empty() && !config.stun_servers.is_empty() {
            let _ = time::timeout(
                config.gather_timeout,
                gather_srflx(&sockets, &config.stun_servers, &mut raw_candidates),
            )
            .await;
        }

        let mut seen = HashSet::new();
        raw_candidates.retain(|(address, _, _, _)| seen.insert(*address));
        raw_candidates.retain(|(address, _, _, _)| {
            !config
                .candidate_filter_prefixes
                .iter()
                .any(|prefix| prefix.contains(&address.ip()))
        });
        let mut candidates = Vec::with_capacity(raw_candidates.len());
        let mut by_addr = HashMap::new();
        for (id, (address, typ, related, socket)) in raw_candidates.into_iter().enumerate() {
            by_addr.insert(address, id);
            candidates.push(Candidate::new(id, address, typ, related, socket));
        }

        let inner = Arc::new(Inner {
            sockets,
            candidates,
            by_addr,
            routes: RwLock::new(HashMap::new()),
            probes: Mutex::new(HashMap::new()),
            probe_txs: Mutex::new(HashMap::new()),
            pmtu_supported,
        });
        let mut tasks = Vec::new();
        for (idx, socket) in inner.sockets.iter().enumerate() {
            let inner = inner.clone();
            let socket = socket.clone();
            let batch = config.batch_size.max(1);
            tasks.push(tokio::spawn(async move {
                read_loop(inner, idx, socket, batch).await;
            }));
        }
        Ok(Self {
            inner,
            tasks: std::sync::Mutex::new(tasks),
        })
    }

    pub fn candidates(&self) -> &[Candidate] {
        &self.inner.candidates
    }

    pub fn candidates_sdp(&self) -> Vec<String> {
        self.inner
            .candidates
            .iter()
            .map(Candidate::to_sdp)
            .collect()
    }

    pub fn candidate_id(&self, addr: SocketAddr) -> Option<CandidateId> {
        self.inner.by_addr.get(&addr).copied()
    }

    pub fn pmtu_supported(&self) -> bool {
        self.inner.pmtu_supported
    }

    pub async fn open_route(&self, local: CandidateId, remote: SocketAddr) -> Result<RouteHandle> {
        let candidate = self
            .inner
            .candidates
            .get(local)
            .ok_or_else(|| anyhow!("unknown local candidate {local}"))?;
        let key = (candidate.socket, remote);
        if let Some(route) = self.inner.routes.read().await.get(&key).cloned() {
            return Ok(RouteHandle {
                inner: route,
                key,
                mux: self.inner.clone(),
            });
        }
        let (tx, rx) = mpsc::channel(ROUTE_QUEUE);
        let route = Arc::new(Route {
            socket: candidate.socket,
            remote,
            tx,
            rx: Mutex::new(Some(rx)),
        });
        self.inner.routes.write().await.insert(key, route.clone());
        Ok(RouteHandle {
            inner: route,
            key,
            mux: self.inner.clone(),
        })
    }

    pub async fn register_probe(&self, id: String, password: String) -> ProbeRegistration {
        let (tx, rx) = mpsc::channel(64);
        self.inner
            .probes
            .lock()
            .await
            .insert(id.clone(), password.clone());
        ProbeRegistration {
            inner: self.inner.clone(),
            id,
            password,
            success_tx: tx,
            success_rx: rx,
        }
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.tasks.lock() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
    }
}

impl RouteHandle {
    pub fn remote(&self) -> SocketAddr {
        self.inner.remote
    }

    pub async fn send_batch(&self, packets: &[Bytes]) -> io::Result<usize> {
        let socket = &self.mux.sockets[self.inner.socket];
        let mut sent = 0;
        while sent < packets.len() {
            let messages = packets[sent..]
                .iter()
                .map(|packet| (self.inner.remote, packet.as_ref()))
                .collect::<Vec<_>>();
            let n = send_mmsg(socket, &messages).await?;
            if n == 0 {
                return Ok(sent);
            }
            sent += n;
        }
        Ok(sent)
    }

    pub async fn recv_batch(&self) -> io::Result<Vec<Bytes>> {
        let mut guard = self.inner.rx.lock().await;
        let Some(rx) = guard.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "route already closed",
            ));
        };
        rx.recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "route closed"))
    }

    pub async fn close(&self) {
        self.mux.routes.write().await.remove(&self.key);
    }
}

impl ProbeRegistration {
    pub async fn probe(
        &mut self,
        pairs: &[ProbePair],
        window: Duration,
        interval: Duration,
    ) -> Result<Vec<ProbePair>> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let deadline = Instant::now() + window;
        let mut successes = HashMap::<usize, ProbePair>::new();
        let mut ticker = time::interval(interval);
        ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        loop {
            self.send_round(pairs, true).await?;
            tokio::select! {
                Some(success) = self.success_rx.recv() => {
                    if let Some(pair) = pairs.get(success.index) {
                        let mut pair = pair.clone();
                        pair.local_mapped = self
                            .inner
                            .candidates
                            .iter()
                            .find(|candidate| candidate.id == pair.local_id)
                            .map(|candidate| {
                                let mut candidate = candidate.clone();
                                candidate.address = success.mapped;
                                candidate.to_sdp()
                            });
                        pair.remote_observed = Some(success.observed);
                        successes.insert(success.index, pair);
                    }
                }
                _ = ticker.tick() => {}
                _ = time::sleep_until(deadline) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        self.clear_transactions().await;
        Ok(successes.into_values().collect())
    }

    pub async fn open(
        &self,
        pairs: &[ProbePair],
        window: Duration,
        interval: Duration,
    ) -> Result<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let deadline = Instant::now() + window;
        let mut ticker = time::interval(interval);
        ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        loop {
            self.send_round(pairs, false).await?;
            tokio::select! {
                _ = ticker.tick() => {}
                _ = time::sleep_until(deadline) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        Ok(())
    }

    async fn send_round(&self, pairs: &[ProbePair], collect: bool) -> Result<()> {
        let mut by_socket: HashMap<usize, Vec<(SocketAddr, Vec<u8>)>> = HashMap::new();
        for (index, pair) in pairs.iter().enumerate() {
            let Some(candidate) = self.inner.candidates.get(pair.local_id) else {
                continue;
            };
            let txid = stun::random_txid();
            let request = stun::probe_request(txid, &self.id, &self.password)?;
            if collect {
                self.inner.probe_txs.lock().await.insert(
                    txid,
                    ProbeTx {
                        id: self.id.clone(),
                        pair: index,
                        password: self.password.clone(),
                        tx: self.success_tx.clone(),
                    },
                );
            }
            by_socket
                .entry(candidate.socket)
                .or_default()
                .push((pair.remote_addr, request));
        }
        for (socket_idx, messages) in by_socket {
            debug!(
                "sending {} STUN probes from socket {}: {:?}",
                messages.len(),
                socket_idx,
                messages.iter().map(|(addr, _)| *addr).collect::<Vec<_>>()
            );
            let socket = &self.inner.sockets[socket_idx];
            let refs = messages
                .iter()
                .map(|(addr, data)| (*addr, data.as_slice()))
                .collect::<Vec<_>>();
            if let Err(err) = send_mmsg(socket, &refs).await {
                debug!("failed to send STUN probe batch: {err}");
            }
        }
        Ok(())
    }

    async fn clear_transactions(&self) {
        self.inner
            .probe_txs
            .lock()
            .await
            .retain(|_, tx| tx.id != self.id);
    }

    pub async fn close(&self) {
        self.clear_transactions().await;
        self.inner.probes.lock().await.remove(&self.id);
    }
}

async fn gather_srflx(
    sockets: &[Arc<UdpSocket>],
    servers: &[StunServer],
    candidates: &mut Vec<(SocketAddr, CandidateType, Option<SocketAddr>, usize)>,
) {
    let mut tasks = tokio::task::JoinSet::new();
    for server in servers {
        let addrs = match lookup_host((server.host.as_str(), server.port)).await {
            Ok(addrs) => addrs.collect::<Vec<_>>(),
            Err(err) => {
                warn!("failed to resolve STUN server {}: {err}", server.host);
                continue;
            }
        };
        let Some(server_addr) = addrs.into_iter().find(SocketAddr::is_ipv4) else {
            warn!("STUN server {} has no IPv4 address", server.host);
            continue;
        };
        for (socket_idx, socket) in sockets.iter().enumerate() {
            let socket = socket.clone();
            tasks.spawn(async move {
                match stun::discover(&socket, server_addr, Duration::from_secs(1)).await {
                    Ok(mapped) => {
                        debug!("STUN server {server_addr} mapped us to {mapped}");
                        Some((mapped, socket_idx, socket.local_addr().ok()))
                    }
                    Err(err) => {
                        debug!("STUN query to {server_addr} failed: {err:#}");
                        None
                    }
                }
            });
        }
    }
    while let Some(result) = tasks.join_next().await {
        if let Ok(Some((mapped, socket_idx, related))) = result {
            candidates.push((mapped, CandidateType::ServerReflexive, related, socket_idx));
        }
    }
}

async fn read_loop(inner: Arc<Inner>, socket_idx: usize, socket: Arc<UdpSocket>, batch: usize) {
    let mut slots = (0..batch)
        .map(|_| RecvSlot::new(RECV_BUF))
        .collect::<Vec<_>>();
    loop {
        let n = match recv_mmsg(&socket, &mut slots).await {
            Ok(n) => n,
            Err(err) => {
                debug!("UDP receive error on socket {socket_idx}: {err}");
                continue;
            }
        };
        let mut data = HashMap::<(usize, SocketAddr), Vec<Bytes>>::new();
        for slot in slots.iter_mut().take(n) {
            let bytes = &slot.buf[..slot.len];
            if stun::is_stun(bytes) {
                handle_stun(&inner, &socket, slot.addr, bytes).await;
                continue;
            }
            data.entry((socket_idx, slot.addr))
                .or_default()
                .push(Bytes::copy_from_slice(bytes));
        }
        if data.is_empty() {
            continue;
        }
        let routes = inner.routes.read().await;
        let targets = data
            .into_iter()
            .filter_map(|(key, packets)| routes.get(&key).cloned().map(|route| (route, packets)))
            .collect::<Vec<_>>();
        drop(routes);
        for (route, packets) in targets {
            if let Err(err) = route.tx.try_send(packets) {
                trace!("dropping ingress batch: {err}");
            }
        }
    }
}

async fn handle_stun(inner: &Arc<Inner>, socket: &Arc<UdpSocket>, from: SocketAddr, bytes: &[u8]) {
    let Some((class, txid)) = stun::peek(bytes) else {
        return;
    };
    match class {
        stun_codec::MessageClass::Request => {
            let Ok((_, username)) = stun::parse_probe_request(bytes) else {
                return;
            };
            let password = inner.probes.lock().await.get(&username).cloned();
            let Some(password) = password else {
                return;
            };
            if stun::verify_probe_request(bytes, &password).is_err() {
                return;
            }
            if let Ok(response) = stun::probe_response(txid, from, &password)
                && let Err(err) = socket.send_to(&response, from).await
            {
                debug!("failed to send STUN probe response to {from}: {err}");
            }
        }
        stun_codec::MessageClass::SuccessResponse => {
            let tx = inner.probe_txs.lock().await.remove(&txid);
            let Some(tx) = tx else {
                return;
            };
            let Ok((_, mapped)) = stun::parse_probe_response(bytes, &tx.password) else {
                return;
            };
            let _ = tx
                .tx
                .send(ProbeSuccess {
                    index: tx.pair,
                    mapped,
                    observed: from,
                })
                .await;
        }
        _ => {}
    }
}

fn set_buffers(socket: &UdpSocket, size: usize) {
    let fd = socket.as_raw_fd();
    let value = size as libc::c_int;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &value as *const _ as *const _,
            std::mem::size_of::<libc::c_int>() as _,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            &value as *const _ as *const _,
            std::mem::size_of::<libc::c_int>() as _,
        );
    }
}

fn set_pmtu(socket: &UdpSocket) -> bool {
    let fd = socket.as_raw_fd();
    let value = libc::IP_PMTUDISC_DO;
    let result = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            &value as *const _ as *const _,
            std::mem::size_of::<libc::c_int>() as _,
        )
    };
    if result != 0 {
        warn!(
            "failed to enable IP_MTU_DISCOVER on UDP socket: {}",
            std::io::Error::last_os_error()
        );
    }
    result == 0
}

use std::os::fd::AsRawFd;
