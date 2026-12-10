use std::{
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use tokio::{
    net::{UdpSocket, lookup_host},
    sync::{Mutex, RwLock, mpsc, oneshot},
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
const SELECT_GRACE: Duration = Duration::from_secs(1);

pub struct Transport {
    inner: Arc<Inner>,
    updates: StdMutex<Option<mpsc::UnboundedReceiver<Candidate>>>,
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
    candidates: StdRwLock<Vec<Candidate>>,
    by_addr: StdRwLock<HashMap<SocketAddr, CandidateId>>,
    filter: Vec<cidr::AnyIpCidr>,
    stun_servers: Vec<StunServer>,
    routes: RwLock<HashMap<(usize, SocketAddr), Arc<Route>>>,
    probes: Mutex<HashMap<String, String>>,
    probe_txs: Mutex<HashMap<[u8; 12], ProbeTx>>,
    stun_txs: Mutex<HashMap<[u8; 12], oneshot::Sender<SocketAddr>>>,
    candidate_tx: mpsc::UnboundedSender<Candidate>,
    srflx_refreshing: std::sync::atomic::AtomicBool,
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
        let ips = iface::local_ips(config.include_loopback)?;
        let mut sockets = Vec::new();
        let mut pmtu_supported = config.pmtu;
        let mut candidates = Vec::new();
        let mut by_addr = HashMap::new();
        let mut seen = HashSet::new();
        for ip in ips {
            let socket = UdpSocket::bind(SocketAddr::new(ip, 0))
                .await
                .with_context(|| format!("failed to bind UDP socket on {ip}"))?;
            set_buffers(&socket, config.socket_buffer_bytes);
            if config.pmtu && !set_pmtu(&socket) {
                pmtu_supported = false;
            }
            let socket = Arc::new(socket);
            let local = socket.local_addr()?;
            let socket_idx = sockets.len();
            if seen.insert(local)
                && !config
                    .candidate_filter_prefixes
                    .iter()
                    .any(|prefix| prefix.contains(&local.ip()))
            {
                let id = candidates.len();
                by_addr.insert(local, id);
                candidates.push(Candidate::new(
                    id,
                    local,
                    CandidateType::Host,
                    None,
                    socket_idx,
                ));
            }
            sockets.push(socket);
        }

        let (update_tx, update_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            sockets,
            candidates: StdRwLock::new(candidates),
            by_addr: StdRwLock::new(by_addr),
            filter: config.candidate_filter_prefixes.clone(),
            stun_servers: config.stun_servers.clone(),
            routes: RwLock::new(HashMap::new()),
            probes: Mutex::new(HashMap::new()),
            probe_txs: Mutex::new(HashMap::new()),
            stun_txs: Mutex::new(HashMap::new()),
            candidate_tx: update_tx.clone(),
            srflx_refreshing: std::sync::atomic::AtomicBool::new(false),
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
        if !inner.sockets.is_empty() && !inner.stun_servers.is_empty() {
            let inner = inner.clone();
            tasks.push(tokio::spawn(async move {
                gather_srflx_stream(inner, update_tx).await;
            }));
        }
        Ok(Self {
            inner,
            updates: StdMutex::new(Some(update_rx)),
            tasks: std::sync::Mutex::new(tasks),
        })
    }

    pub fn take_candidate_updates(&self) -> Option<mpsc::UnboundedReceiver<Candidate>> {
        self.updates.lock().unwrap().take()
    }

    pub fn refresh_srflx(&self) {
        use std::sync::atomic::Ordering;
        if self.inner.sockets.is_empty() || self.inner.stun_servers.is_empty() {
            return;
        }
        if self.inner.srflx_refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = self.inner.clone();
        tokio::spawn(async move {
            gather_srflx_stream(inner.clone(), inner.candidate_tx.clone()).await;
            inner.srflx_refreshing.store(false, Ordering::Release);
        });
    }

    pub fn candidates(&self) -> Vec<Candidate> {
        self.inner.candidates.read().unwrap().clone()
    }

    pub fn candidates_sdp(&self) -> Vec<String> {
        self.inner
            .candidates
            .read()
            .unwrap()
            .iter()
            .map(Candidate::to_sdp)
            .collect()
    }

    pub fn candidate_id(&self, addr: SocketAddr) -> Option<CandidateId> {
        self.inner.by_addr.read().unwrap().get(&addr).copied()
    }

    pub(crate) fn allows_candidate(&self, addr: SocketAddr) -> bool {
        !self
            .inner
            .filter
            .iter()
            .any(|prefix| prefix.contains(&addr.ip()))
    }

    pub fn pmtu_supported(&self) -> bool {
        self.inner.pmtu_supported
    }

    pub async fn open_route(&self, local: CandidateId, remote: SocketAddr) -> Result<RouteHandle> {
        let candidate = self
            .inner
            .candidates
            .read()
            .unwrap()
            .get(local)
            .cloned()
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
        let mut routes = self.mux.routes.write().await;
        if routes
            .get(&self.key)
            .is_some_and(|route| Arc::ptr_eq(route, &self.inner))
        {
            routes.remove(&self.key);
        }
    }
}

impl ProbeRegistration {
    pub async fn probe(
        &mut self,
        mut pairs: Vec<ProbePair>,
        mut updates: mpsc::Receiver<Vec<ProbePair>>,
        window: Duration,
        interval: Duration,
    ) -> Result<Vec<ProbePair>> {
        pairs.sort_by_key(|pair| std::cmp::Reverse(pair.score));
        let deadline = Instant::now() + window;
        let mut successes = HashMap::<usize, ProbePair>::new();
        let mut wait = interval;
        let mut next_send = Instant::now();
        let mut select_at: Option<Instant> = None;
        let mut updates_open = true;
        loop {
            let now = Instant::now();
            if now >= deadline || select_at.is_some_and(|at| now >= at) {
                break;
            }
            if now >= next_send {
                self.send_round(&pairs, true).await?;
                next_send = now + wait;
                wait = (wait * 2).min(Duration::from_secs(1));
            }
            let wake = next_send.min(select_at.unwrap_or(deadline)).min(deadline);
            tokio::select! {
                Some(success) = self.success_rx.recv() => {
                    if let Some(pair) = pairs.get(success.index) {
                        let mut pair = pair.clone();
                        pair.local_mapped = self
                            .inner
                            .candidates
                            .read()
                            .unwrap()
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
                    if success.index == 0 {
                        break;
                    }
                    select_at.get_or_insert_with(|| Instant::now() + SELECT_GRACE);
                }
                new = updates.recv(), if updates_open => {
                    match new {
                        Some(new) => merge_pairs(&mut pairs, new),
                        None => updates_open = false,
                    }
                }
                _ = time::sleep_until(wake) => {
                    if select_at.is_some_and(|at| Instant::now() >= at) {
                        break;
                    }
                }
            }
        }
        self.clear_transactions().await;
        Ok(successes.into_values().collect())
    }

    pub async fn open(
        &self,
        mut pairs: Vec<ProbePair>,
        mut updates: mpsc::Receiver<Vec<ProbePair>>,
        window: Duration,
        interval: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + window;
        let mut wait = interval;
        let mut updates_open = true;
        loop {
            self.send_round(&pairs, false).await?;
            tokio::select! {
                new = updates.recv(), if updates_open => {
                    match new {
                        Some(new) => merge_pairs(&mut pairs, new),
                        None => updates_open = false,
                    }
                }
                _ = time::sleep(wait) => {
                    wait = (wait * 2).min(Duration::from_secs(1));
                }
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
            let socket_idx = {
                let candidates = self.inner.candidates.read().unwrap();
                candidates
                    .get(pair.local_id)
                    .map(|candidate| candidate.socket)
            };
            let Some(socket_idx) = socket_idx else {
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
                .entry(socket_idx)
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

fn merge_pairs(pairs: &mut Vec<ProbePair>, new: Vec<ProbePair>) {
    for pair in new {
        if !pairs.iter().any(|existing| {
            existing.local_id == pair.local_id && existing.remote_addr == pair.remote_addr
        }) {
            pairs.push(pair);
        }
    }
}

fn insert_candidate(
    inner: &Arc<Inner>,
    address: SocketAddr,
    related: Option<SocketAddr>,
    socket: usize,
) -> Option<Candidate> {
    if inner
        .filter
        .iter()
        .any(|prefix| prefix.contains(&address.ip()))
    {
        return None;
    }
    let mut by_addr = inner.by_addr.write().unwrap();
    if by_addr.contains_key(&address) {
        return None;
    }
    let id = inner.candidates.read().unwrap().len();
    let candidate = Candidate::new(id, address, CandidateType::ServerReflexive, related, socket);
    inner.candidates.write().unwrap().push(candidate.clone());
    by_addr.insert(address, id);
    Some(candidate)
}

async fn gather_srflx_stream(inner: Arc<Inner>, updates: mpsc::UnboundedSender<Candidate>) {
    let mut tasks = tokio::task::JoinSet::new();
    for server in &inner.stun_servers {
        let addrs = match lookup_host((server.host.as_str(), server.port)).await {
            Ok(addrs) => addrs.collect::<Vec<_>>(),
            Err(err) => {
                warn!("failed to resolve STUN server {}: {err}", server.host);
                continue;
            }
        };
        for (socket_idx, socket) in inner.sockets.iter().enumerate() {
            let socket = socket.clone();
            let addrs = addrs.clone();
            let inner = inner.clone();
            let updates = updates.clone();
            tasks.spawn(async move {
                let ipv6 = socket.local_addr().is_ok_and(|addr| addr.is_ipv6());
                let Some(server_addr) = addrs.into_iter().find(|addr| addr.is_ipv6() == ipv6)
                else {
                    return;
                };
                let txid = stun::random_txid();
                let Ok(request) = stun::binding_request(txid) else {
                    return;
                };
                let (tx, rx) = oneshot::channel();
                inner.stun_txs.lock().await.insert(txid, tx);
                if let Err(err) = socket.send_to(&request, server_addr).await {
                    debug!("failed to send STUN Binding to {server_addr}: {err}");
                    inner.stun_txs.lock().await.remove(&txid);
                    return;
                }
                let mapped = match time::timeout(Duration::from_secs(2), rx).await {
                    Ok(Ok(mapped)) => Some(mapped),
                    _ => None,
                };
                inner.stun_txs.lock().await.remove(&txid);
                let Some(mapped) = mapped else {
                    debug!("STUN query to {server_addr} failed");
                    return;
                };
                let related = socket.local_addr().ok();
                if let Some(candidate) = insert_candidate(&inner, mapped, related, socket_idx) {
                    debug!("STUN server {server_addr} mapped us to {mapped}");
                    let _ = updates.send(candidate);
                }
            });
        }
    }
    while tasks.join_next().await.is_some() {}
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
                debug!("malformed STUN probe request from {from}");
                return;
            };
            let password = inner.probes.lock().await.get(&username).cloned();
            let Some(password) = password else {
                debug!("STUN probe from {from} has no registration for {username}");
                return;
            };
            if stun::verify_probe_request(bytes, &password).is_err() {
                debug!("STUN probe from {from} failed integrity for {username}");
                return;
            }
            if let Ok(response) = stun::probe_response(txid, from, &password) {
                if let Err(err) = socket.send_to(&response, from).await {
                    debug!("failed to send STUN probe response to {from}: {err}");
                } else {
                    trace!("sent STUN probe response to {from} for {username}");
                }
            }
        }
        stun_codec::MessageClass::SuccessResponse => {
            let probe = inner.probe_txs.lock().await.remove(&txid);
            if let Some(tx) = probe {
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
                return;
            }
            if let Some((_, mapped)) = stun::parse_binding_response(bytes) {
                let stun = inner.stun_txs.lock().await.remove(&txid);
                if let Some(tx) = stun {
                    let _ = tx.send(mapped);
                }
            }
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
    let ipv6 = socket.local_addr().is_ok_and(|addr| addr.is_ipv6());
    let (level, option, value) = if ipv6 {
        (
            libc::IPPROTO_IPV6,
            libc::IPV6_MTU_DISCOVER,
            libc::IPV6_PMTUDISC_DO,
        )
    } else {
        (
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            libc::IP_PMTUDISC_DO,
        )
    };
    let result = unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            &value as *const _ as *const _,
            std::mem::size_of::<libc::c_int>() as _,
        )
    };
    if result != 0 {
        warn!(
            "failed to enable MTU discovery on UDP socket: {}",
            std::io::Error::last_os_error()
        );
    }
    result == 0
}

use std::os::fd::AsRawFd;
