use std::{
    any::Any,
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use crate::transport::{
    Candidate, ProbePair, ProbeRegistration, RouteHandle, Transport, TransportConfig,
};
use anyhow::{Result, anyhow};
use cryonet_uapi::{FullMeshStatus, PeerInfo, PendingPeer};
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
    time::{Interval, interval},
};
use tracing::{debug, warn};

use crate::{
    fullmesh::{
        ControlMessage, is_initiator,
        path::ProbeRole,
        peer::{PeerAction, PeerConfig, PeerEvent, PeerMachine},
        tun::TunManager,
    },
    mesh::{
        MeshHandle,
        packet::{NodeId, Packet},
    },
    utils::Instant,
};

pub(crate) struct FullMesh {
    id: NodeId,
    session: u64,
    mesh: MeshHandle,
    dm: Rc<Mutex<TunManager>>,
    transport_config: TransportConfig,
    transports: HashMap<NodeId, Arc<Transport>>,
    encrypt_local: bool,
    pmtu: bool,

    peers: HashMap<NodeId, PeerMachine>,
    known: HashMap<NodeId, Instant>,
    probes: HashMap<(NodeId, u64), Arc<Mutex<ProbeRegistration>>>,
    probe_tasks: HashMap<(NodeId, u64), JoinHandle<()>>,
    probe_pairs: HashMap<(NodeId, u64), mpsc::Sender<Vec<ProbePair>>>,
    candidate_rx: HashMap<NodeId, Arc<Mutex<mpsc::UnboundedReceiver<Candidate>>>>,
    candidate_tasks: HashMap<NodeId, JoinHandle<()>>,

    packet_rx: mpsc::Receiver<Packet>,
    cmd_rx: mpsc::Receiver<Command>,
    path_rx: mpsc::Receiver<PathEvent>,
    path_tx: mpsc::Sender<PathEvent>,

    next_conn_gen: u64,
    peer_tick: Interval,
    roster_tick: Interval,
    config: PeerConfig,
}

#[derive(Clone)]
pub(crate) struct FullMeshHandle {
    tx: mpsc::Sender<Command>,
}

enum Command {
    GetPeers(oneshot::Sender<Result<FullMeshStatus>>),
    GetLocalIps(oneshot::Sender<Result<Vec<String>>>),
}

const ROSTER_GRACE: Duration = Duration::from_secs(120);

enum PathEvent {
    ProbeDone {
        peer: NodeId,
        generation: u64,
        successes: Vec<ProbePair>,
    },
    ProbeFailed {
        peer: NodeId,
        generation: u64,
        reason: String,
    },
}

impl FullMesh {
    pub(crate) async fn new(
        id: NodeId,
        mesh: MeshHandle,
        dm: Rc<Mutex<TunManager>>,
        transport_config: TransportConfig,
        encrypt_local: bool,
        pmtu: bool,
    ) -> Result<FullMeshHandle> {
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (path_tx, path_rx) = mpsc::channel(256);
        let handle = FullMeshHandle { tx: cmd_tx };
        let session = new_session();
        let packet_rx = mesh
            .add_dispatchee(Box::new(|packet| {
                packet
                    .payload
                    .as_payload()
                    .is_some_and(|payload| (payload as &dyn Any).is::<ControlMessage>())
            }))
            .await?;
        let fm = FullMesh {
            id,
            session,
            mesh,
            dm,
            transport_config,
            transports: HashMap::new(),
            peers: HashMap::new(),
            known: HashMap::new(),
            probes: HashMap::new(),
            probe_tasks: HashMap::new(),
            probe_pairs: HashMap::new(),
            candidate_rx: HashMap::new(),
            candidate_tasks: HashMap::new(),
            packet_rx,
            cmd_rx,
            path_rx,
            path_tx,
            next_conn_gen: 1,
            peer_tick: interval(Duration::from_secs(1)),
            roster_tick: interval(Duration::from_secs(5)),
            config: PeerConfig::default(),
            encrypt_local,
            pmtu,
        };
        tokio::task::spawn_local(fm.run());
        Ok(handle)
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                packet = self.packet_rx.recv() => {
                    match packet {
                        Some(packet) => self.on_packet(packet).await,
                        None => break,
                    }
                }
                command = self.cmd_rx.recv() => {
                    match command {
                        Some(command) => if !self.on_command(command).await { break },
                        None => break,
                    }
                }
                event = self.path_rx.recv() => {
                    if let Some(event) = event {
                        self.on_path(event).await;
                    }
                }
                _ = self.peer_tick.tick() => self.on_peer_tick().await,
                _ = self.roster_tick.tick() => self.on_roster_tick().await,
            }
        }
    }

    async fn on_packet(&mut self, packet: Packet) {
        let src = packet.src;
        if src == self.id {
            warn!("received full mesh packet from self, ignoring");
            return;
        }
        let Some(payload) = packet
            .payload
            .as_payload()
            .and_then(|payload| (payload as &dyn Any).downcast_ref::<ControlMessage>())
            .cloned()
        else {
            return;
        };
        self.ensure_peer(src);
        if matches!(&payload, ControlMessage::Shake { .. })
            && !self.peers.get(&src).is_some_and(PeerMachine::is_active)
            && !self.prepare_transport(src).await
        {
            return;
        }
        let actions = self.feed(src, PeerEvent::Control { msg: payload }, Instant::now());
        self.execute_actions(src, actions).await;
    }

    async fn on_path(&mut self, event: PathEvent) {
        let (peer, event) = match event {
            PathEvent::ProbeDone {
                peer,
                generation,
                successes,
            } => (
                peer,
                PeerEvent::ProbeDone {
                    generation,
                    successes,
                },
            ),
            PathEvent::ProbeFailed {
                peer,
                generation,
                reason,
            } => (peer, PeerEvent::ProbeFailed { generation, reason }),
        };
        let actions = self.feed(peer, event, Instant::now());
        self.execute_actions(peer, actions).await;
    }

    async fn on_peer_tick(&mut self) {
        let now = Instant::now();
        let mut actions = Vec::new();
        for (peer, machine) in &mut self.peers {
            let result = machine.handle(PeerEvent::Tick, now);
            if !result.is_empty() {
                actions.push((*peer, result));
            }
        }
        for (peer, actions) in actions {
            self.execute_actions(peer, actions).await;
        }
    }

    async fn on_roster_tick(&mut self) {
        if let Err(err) = self.sync_roster().await {
            warn!("failed to sync full mesh roster: {err:?}");
        }
        self.on_peer_tick().await;
    }

    async fn on_command(&mut self, command: Command) -> bool {
        match command {
            Command::GetPeers(reply) => {
                let status = self.status().await;
                let _ = reply.send(status);
                true
            }
            Command::GetLocalIps(reply) => {
                let _ = reply.send(self.local_ips().await);
                true
            }
        }
    }

    async fn local_ips(&self) -> Result<Vec<String>> {
        let mut ips = self.dm.lock().await.ips().await?;
        ips.sort();
        ips.dedup();
        Ok(ips.into_iter().map(|ip| ip.to_string()).collect())
    }

    fn ensure_peer(&mut self, peer: NodeId) {
        if self.peers.contains_key(&peer) {
            return;
        }
        let machine = PeerMachine::new(
            peer,
            is_initiator(self.id, peer),
            self.session,
            Vec::new(),
            self.config,
        );
        self.peers.insert(peer, machine);
    }

    async fn prepare_transport(&mut self, peer: NodeId) -> bool {
        if let Some(task) = self.candidate_tasks.remove(&peer) {
            task.abort();
        }
        self.candidate_rx.remove(&peer);
        match Transport::gather(self.transport_config.clone()).await {
            Ok(transport) => {
                let updates = transport.take_candidate_updates();
                let transport = Arc::new(transport);
                if let Some(machine) = self.peers.get_mut(&peer) {
                    machine.set_local_candidates(transport.candidates_sdp());
                }
                if let Some(updates) = updates {
                    self.candidate_rx
                        .insert(peer, Arc::new(Mutex::new(updates)));
                }
                self.transports.insert(peer, transport);
                true
            }
            Err(err) => {
                debug!("failed to gather transport for {peer:X}: {err:#}");
                false
            }
        }
    }

    fn start_candidate_forwarder(&mut self, peer: NodeId, conn_gen: u64) {
        if let Some(task) = self.candidate_tasks.remove(&peer) {
            task.abort();
        }
        let Some(updates) = self.candidate_rx.get(&peer).cloned() else {
            return;
        };
        let mesh = self.mesh.clone();
        let task = tokio::spawn(async move {
            loop {
                let candidate = {
                    let mut updates = updates.lock().await;
                    updates.recv().await
                };
                let Some(candidate) = candidate else {
                    break;
                };
                let msg = ControlMessage::Candidates {
                    conn_gen,
                    candidates: vec![candidate.to_sdp()],
                };
                if mesh
                    .send_packet_reliable(peer, Box::new(msg))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        self.candidate_tasks.insert(peer, task);
    }

    fn feed(&mut self, peer: NodeId, event: PeerEvent, now: Instant) -> Vec<PeerAction> {
        self.peers
            .get_mut(&peer)
            .map_or_else(Vec::new, |machine| machine.handle(event, now))
    }

    async fn sync_roster(&mut self) -> Result<()> {
        let now = Instant::now();
        let mut live = self
            .mesh
            .get_routes()
            .await?
            .into_keys()
            .collect::<HashSet<_>>();
        live.extend(self.mesh.get_link_ids().await?);
        live.remove(&self.id);
        for peer in &live {
            self.known.insert(*peer, now);
        }
        self.known.retain(|peer, last_seen| {
            live.contains(peer) || now.duration_since(*last_seen) < ROSTER_GRACE
        });
        let live = self.known.keys().copied().collect::<HashSet<_>>();
        for peer in &live {
            self.ensure_peer(*peer);
            let was_desired = self.peers.get(peer).is_some_and(PeerMachine::is_desired);
            if let Some(machine) = self.peers.get_mut(peer) {
                machine.set_desired(true);
            }
            if !was_desired {
                let actions = self.feed(*peer, PeerEvent::Desired, now);
                self.execute_actions(*peer, actions).await;
            }
        }
        let removed = self
            .peers
            .keys()
            .filter(|peer| !live.contains(peer))
            .copied()
            .collect::<Vec<_>>();
        for peer in removed {
            if let Some(machine) = self.peers.get_mut(&peer) {
                machine.set_desired(false);
                if machine.is_active() {
                    continue;
                }
            }
            let actions = self.feed(peer, PeerEvent::Undesired, now);
            self.execute_actions(peer, actions).await;
            self.peers.remove(&peer);
            self.cleanup_peer(peer).await;
        }
        Ok(())
    }

    async fn execute_actions(&mut self, peer: NodeId, actions: Vec<PeerAction>) {
        let mut queue = VecDeque::from(actions);
        while let Some(action) = queue.pop_front() {
            let now = Instant::now();
            match action {
                PeerAction::RequestDial => {
                    if !self.prepare_transport(peer).await {
                        continue;
                    }
                    let generation = self.next_conn_gen;
                    self.next_conn_gen = self.next_conn_gen.wrapping_add(1);
                    let actions = self.feed(peer, PeerEvent::Dial { generation }, now);
                    queue.extend(actions);
                }
                PeerAction::Send { msg } => {
                    let msg = match msg {
                        ControlMessage::Shake {
                            candidates,
                            public_key,
                            session,
                            conn_gen,
                        } => {
                            let candidates = self
                                .transports
                                .get(&peer)
                                .map(|transport| transport.candidates_sdp())
                                .filter(|candidates| !candidates.is_empty())
                                .unwrap_or(candidates);
                            ControlMessage::Shake {
                                candidates,
                                public_key,
                                session,
                                conn_gen,
                            }
                        }
                        msg => msg,
                    };
                    let conn_gen = match &msg {
                        ControlMessage::Shake { conn_gen, .. } => Some(*conn_gen),
                        _ => None,
                    };
                    if let Err(err) = self.mesh.send_packet_reliable(peer, Box::new(msg)).await {
                        debug!("failed to send full mesh control to {peer:X}: {err:?}");
                        let generation = self
                            .peers
                            .get(&peer)
                            .and_then(PeerMachine::generation)
                            .unwrap_or(0);
                        let actions = self.feed(peer, PeerEvent::ControlFailed { generation }, now);
                        queue.extend(actions);
                    } else if let Some(conn_gen) = conn_gen {
                        self.start_candidate_forwarder(peer, conn_gen);
                    }
                }
                PeerAction::StartProbe {
                    generation,
                    role,
                    peer_candidates,
                } => {
                    self.start_probe(peer, generation, role, peer_candidates)
                        .await;
                }
                PeerAction::StopProbe { generation } => self.stop_probe(peer, generation).await,
                PeerAction::AddCandidates {
                    generation,
                    candidates,
                } => {
                    let Some(transport) = self.transports.get(&peer).cloned() else {
                        continue;
                    };
                    let pairs = build_pairs(&transport, &candidates);
                    if pairs.is_empty() {
                        continue;
                    }
                    let tx = self.probe_pairs.get(&(peer, generation)).cloned();
                    if let Some(tx) = tx {
                        let _ = tx.send(pairs).await;
                    }
                }
                PeerAction::OpenRoute {
                    generation,
                    local,
                    remote,
                } => {
                    let result = self.open_route(peer, local, remote).await;
                    let actions =
                        self.feed(peer, PeerEvent::RouteOpened { generation, result }, now);
                    queue.extend(actions);
                }
                PeerAction::Attach { generation, route } => {
                    let result = self.attach(peer, route).await;
                    let actions = self.feed(
                        peer,
                        match result {
                            Ok(traffic) => PeerEvent::Attached {
                                generation,
                                traffic,
                            },
                            Err(reason) => PeerEvent::AttachFailed { generation, reason },
                        },
                        now,
                    );
                    queue.extend(actions);
                }
                PeerAction::Detach => {
                    let mut dm = self.dm.lock().await;
                    if let Err(err) = dm.disconnected(peer).await {
                        warn!("failed to detach peer {peer:X}: {err:?}");
                    }
                }
                PeerAction::CloseRoute { route } => {
                    route.close().await;
                }
                PeerAction::Close => {
                    self.peers.remove(&peer);
                    self.cleanup_peer(peer).await;
                }
            }
        }
    }

    async fn start_probe(
        &mut self,
        peer: NodeId,
        generation: u64,
        role: ProbeRole,
        peer_candidates: Vec<String>,
    ) {
        let stale = self
            .probes
            .keys()
            .filter(|(node, _)| *node == peer)
            .copied()
            .collect::<Vec<_>>();
        for key in stale {
            self.stop_probe(key.0, key.1).await;
        }
        let Some(transport) = self.transports.get(&peer).cloned() else {
            let actions = self.feed(
                peer,
                PeerEvent::ProbeFailed {
                    generation,
                    reason: "transport is not ready".to_owned(),
                },
                Instant::now(),
            );
            Box::pin(self.execute_actions(peer, actions)).await;
            return;
        };
        let Some(machine) = self.peers.get(&peer) else {
            return;
        };
        let Some(session) = machine.session() else {
            return;
        };
        let password = session.probe_key.clone();
        transport.refresh_srflx();
        let (lo, hi) = if self.id < peer {
            (self.id, peer)
        } else {
            (peer, self.id)
        };
        let id = format!("{lo:016x}:{hi:016x}:{generation:016x}");
        let role_name = match role {
            ProbeRole::Initiator => "initiator",
            ProbeRole::Responder => "responder",
        };
        tracing::debug!(
            "node {peer:X}: starting {role_name} probe generation {generation} id {id} with {} peers",
            peer_candidates.len()
        );
        let mut pairs = build_pairs(&transport, &peer_candidates);
        pairs.truncate(64);
        let registration = transport.register_probe(id, password).await;
        let registration = Arc::new(Mutex::new(registration));
        self.probes.insert((peer, generation), registration.clone());
        let (pair_tx, pair_rx) = mpsc::channel(16);
        self.probe_pairs.insert((peer, generation), pair_tx);
        let window = self.config.probe_window;
        let interval = self.config.probe_interval;
        let tx = self.path_tx.clone();
        let task = match role {
            ProbeRole::Initiator => {
                let registration = registration.clone();
                tokio::spawn(async move {
                    let mut registration = registration.lock().await;
                    match registration.probe(pairs, pair_rx, window, interval).await {
                        Ok(successes) => {
                            let _ = tx
                                .send(PathEvent::ProbeDone {
                                    peer,
                                    generation,
                                    successes,
                                })
                                .await;
                        }
                        Err(err) => {
                            let _ = tx
                                .send(PathEvent::ProbeFailed {
                                    peer,
                                    generation,
                                    reason: format!("{err:#}"),
                                })
                                .await;
                        }
                    }
                })
            }
            ProbeRole::Responder => {
                let registration = registration.clone();
                tokio::spawn(async move {
                    let registration = registration.lock().await;
                    if let Err(err) = registration.open(pairs, pair_rx, window, interval).await {
                        let _ = tx
                            .send(PathEvent::ProbeFailed {
                                peer,
                                generation,
                                reason: format!("{err:#}"),
                            })
                            .await;
                    }
                })
            }
        };
        self.probe_tasks.insert((peer, generation), task);
    }

    async fn stop_probe(&mut self, peer: NodeId, generation: u64) {
        if let Some(task) = self.probe_tasks.remove(&(peer, generation)) {
            task.abort();
        }
        self.probe_pairs.remove(&(peer, generation));
        if let Some(registration) = self.probes.remove(&(peer, generation)) {
            let registration = registration.lock().await;
            registration.close().await;
        }
    }

    async fn open_route(
        &self,
        peer: NodeId,
        local: String,
        remote: String,
    ) -> Result<Arc<RouteHandle>, String> {
        let Some(transport) = self.transports.get(&peer).cloned() else {
            return Err("transport is not ready".to_owned());
        };
        let local = crate::transport::RemoteCandidate::from_sdp(&local)
            .map_err(|err| format!("invalid local candidate: {err:#}"))?;
        let remote = crate::transport::RemoteCandidate::from_sdp(&remote)
            .map_err(|err| format!("invalid remote candidate: {err:#}"))?;
        let local_id = transport
            .candidate_id(local.address)
            .ok_or_else(|| "local candidate is not ours".to_owned())?;
        transport
            .open_route(local_id, remote.address)
            .await
            .map(Arc::new)
            .map_err(|err| format!("{err:#}"))
    }

    async fn attach(
        &mut self,
        peer: NodeId,
        route: Arc<RouteHandle>,
    ) -> Result<crate::fullmesh::path::Traffic, String> {
        let Some(transport) = self.transports.get(&peer).cloned() else {
            return Err("transport is not ready".to_owned());
        };
        let Some(session) = self.peers.get(&peer).and_then(PeerMachine::session) else {
            return Err("session disappeared".to_owned());
        };
        let (sender, receiver, traffic) =
            session.attachment(self.id, peer, route, self.encrypt_local);
        let pmtu = self.pmtu && transport.pmtu_supported();
        let mut dm = self.dm.lock().await;
        dm.connected(peer, sender, receiver, pmtu)
            .await
            .map_err(|err| format!("{err:#}"))?;
        Ok(traffic)
    }

    async fn cleanup_peer(&mut self, peer: NodeId) {
        {
            let mut dm = self.dm.lock().await;
            if let Err(err) = dm.disconnected(peer).await {
                warn!("failed to detach peer {peer:X}: {err:?}");
            }
        }
        let keys = self
            .probes
            .keys()
            .filter(|(node, _)| *node == peer)
            .copied()
            .collect::<Vec<_>>();
        for key in keys {
            self.stop_probe(key.0, key.1).await;
        }
        for (key, task) in self.probe_tasks.iter() {
            if key.0 == peer {
                task.abort();
            }
        }
        self.probe_tasks.retain(|(node, _), _| *node != peer);
        self.probes.retain(|(node, _), _| *node != peer);
        self.probe_pairs.retain(|(node, _), _| *node != peer);
        if let Some(task) = self.candidate_tasks.remove(&peer) {
            task.abort();
        }
        self.candidate_rx.remove(&peer);
        self.transports.remove(&peer);
    }

    async fn status(&self) -> Result<FullMeshStatus> {
        let now = Instant::now();
        let mut interfaces = HashMap::new();
        let mut mtus = HashMap::new();
        {
            let dm = self.dm.lock().await;
            for node in self.peers.keys() {
                interfaces.insert(*node, dm.interface(*node));
                mtus.insert(*node, dm.mtu_view(*node));
            }
        }
        let mut peers = Vec::with_capacity(self.peers.len());
        let mut pending = Vec::new();
        for (node, machine) in &self.peers {
            let status = machine.status(now, interfaces.get(node).cloned().flatten());
            let mtu = mtus.get(node).copied().flatten();
            if let Some((retry_in_ms, backoff_ms)) = status.backoff {
                pending.push(PendingPeer {
                    node: *node,
                    retry_in_ms,
                    backoff_ms,
                });
            }
            peers.push(PeerInfo {
                node: status.node,
                interface: status.interface,
                state: status.state,
                initiator: status.initiator,
                peer_session: status.peer_session,
                conn_gen: status.conn_gen,
                once_connected: status.once_connected,
                selected_candidate: status.selected_candidate,
                path_mtu: mtu.and_then(|mtu| mtu.path_mtu).map(u32::from),
                mpls_mtu: mtu.and_then(|mtu| mtu.mpls_mtu).map(u32::from),
                mtu_state: mtu.map_or_else(|| "off".to_owned(), |mtu| mtu.state.to_owned()),
                sent: status.sent,
                received: status.received,
                last_recv_ms: status.last_recv_ms,
                last_rekey_ms: status.last_rekey_ms,
                key_index: status.key_index,
            });
        }
        peers.sort_by_key(|peer| peer.node);
        pending.sort_by_key(|pending| pending.node);
        Ok(FullMeshStatus {
            session: self.session,
            peers,
            pending,
        })
    }
}

impl FullMeshHandle {
    pub(crate) async fn get_peers(&self) -> Result<FullMeshStatus> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Command::GetPeers(tx))
            .await
            .map_err(|_| anyhow!("full mesh actor is gone"))?;
        rx.await.map_err(|_| anyhow!("full mesh actor is gone"))?
    }

    pub(crate) async fn get_local_ips(&self) -> Result<Vec<String>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Command::GetLocalIps(tx))
            .await
            .map_err(|_| anyhow!("full mesh actor is gone"))?;
        rx.await.map_err(|_| anyhow!("full mesh actor is gone"))?
    }
}

fn build_pairs(transport: &Transport, peer_candidates: &[String]) -> Vec<ProbePair> {
    let remotes = peer_candidates
        .iter()
        .filter_map(|sdp| {
            crate::transport::RemoteCandidate::from_sdp(sdp)
                .ok()
                .map(|remote| (sdp.clone(), remote))
        })
        .collect::<Vec<_>>();
    let mut pairs = Vec::new();
    for local in transport.candidates() {
        for (remote_sdp, remote) in &remotes {
            if local.address.is_ipv4() != remote.address.is_ipv4()
                || !transport.allows_candidate(remote.address)
            {
                continue;
            }
            pairs.push(ProbePair {
                local: local.to_sdp(),
                remote: remote_sdp.clone(),
                score: local.priority as u64 + remote.priority as u64,
                local_id: local.id,
                remote_addr: remote.address,
                local_mapped: None,
                remote_observed: None,
            });
        }
    }
    pairs
}

fn new_session() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ COUNTER.fetch_add(1, Ordering::Relaxed).rotate_left(32)
}
