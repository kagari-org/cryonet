use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use crate::transport::{ProbePair, RouteHandle};
use anyhow::Result;
use cryonet_uapi::ConnState;

use crate::{
    fullmesh::{
        ControlMessage,
        path::{ProbeRole, Traffic},
        session::{Session, parse_public_key},
    },
    mesh::packet::NodeId,
    utils::{Instant, jitter},
};

const MAX_PEER_CANDIDATES: usize = 256;
const MAX_PENDING_GENERATIONS: usize = 4;

#[derive(Clone, Copy, Debug)]
pub(crate) struct PeerConfig {
    pub(crate) handshake_timeout: Duration,
    pub(crate) probe_window: Duration,
    pub(crate) probe_interval: Duration,
    pub(crate) select_timeout: Duration,
    pub(crate) connection_timeout: Duration,
    pub(crate) connect_interval: Duration,
    pub(crate) rekey_timeout: Duration,
    pub(crate) backoff_min: Duration,
    pub(crate) backoff_max: Duration,
    pub(crate) backoff_jitter: f64,
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(5),
            probe_window: Duration::from_secs(5),
            probe_interval: Duration::from_millis(100),
            select_timeout: Duration::from_secs(10),
            connection_timeout: Duration::from_secs(30),
            connect_interval: Duration::from_secs(10),
            rekey_timeout: Duration::from_secs(30),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(600),
            backoff_jitter: 0.2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackoffReason {
    Handshake,
    Probe,
    Attach,
    Liveness,
    PeerRequest,
    Control,
}

#[derive(Debug, Clone)]
pub(crate) struct SelectedPath {
    pub(crate) local: String,
    pub(crate) remote: String,
    pub(crate) local_select: String,
    pub(crate) remote_data: String,
}
fn selected_path(pair: &ProbePair) -> SelectedPath {
    let local_select = pair
        .local_mapped
        .clone()
        .unwrap_or_else(|| pair.local.clone());
    let remote_data = pair
        .remote_observed
        .map(observed_sdp)
        .unwrap_or_else(|| pair.remote.clone());
    SelectedPath {
        local: pair.local.clone(),
        remote: pair.remote.clone(),
        local_select,
        remote_data,
    }
}

fn observed_sdp(address: std::net::SocketAddr) -> String {
    format!("0 1 udp 1 {} {} typ host", address.ip(), address.port())
}

pub(crate) enum PeerState {
    Idle,
    Dialing {
        deadline: Instant,
    },
    Probing {
        phase: ProbePhase,
        deadline: Instant,
    },
    Connected {
        route: Arc<RouteHandle>,
        traffic: Traffic,
        attached: bool,
        selected: SelectedPath,
        last_rx: Instant,
        last_rekey: Instant,
        rekey_pending: bool,
    },
    Backoff {
        attempt: u32,
        until: Instant,
        delay: Duration,
        reason: BackoffReason,
    },
    Closed,
}

pub(crate) enum ProbePhase {
    Collecting,
    AwaitAccept {
        successes: Vec<ProbePair>,
        index: usize,
        selected: SelectedPath,
        route: Option<Arc<RouteHandle>>,
        accepted: bool,
    },
    WaitSelect {
        selected: Option<SelectedPath>,
        route: Option<Arc<RouteHandle>>,
    },
}

pub(crate) enum PeerEvent {
    Desired,
    Undesired,
    Dial {
        generation: u64,
    },
    Control {
        msg: ControlMessage,
    },
    ControlFailed {
        generation: u64,
    },
    ProbeDone {
        generation: u64,
        successes: Vec<ProbePair>,
    },
    ProbeFailed {
        generation: u64,
        reason: String,
    },
    RouteOpened {
        generation: u64,
        result: Result<Arc<RouteHandle>, String>,
    },
    Attached {
        generation: u64,
        traffic: Traffic,
    },
    AttachFailed {
        generation: u64,
        reason: String,
    },
    Tick,
}

pub(crate) enum PeerAction {
    RequestDial,
    Send {
        msg: ControlMessage,
    },
    StartProbe {
        generation: u64,
        role: ProbeRole,
        peer_candidates: Vec<String>,
    },
    StopProbe {
        generation: u64,
    },
    AddCandidates {
        generation: u64,
        candidates: Vec<String>,
    },
    OpenRoute {
        generation: u64,
        local: String,
        remote: String,
    },
    Attach {
        generation: u64,
        route: Arc<RouteHandle>,
    },
    Detach,
    CloseRoute {
        route: Arc<RouteHandle>,
    },
    Close,
}

pub(crate) struct PeerStatus {
    pub(crate) node: NodeId,
    pub(crate) interface: Option<String>,
    pub(crate) state: ConnState,
    pub(crate) initiator: bool,
    pub(crate) peer_session: u64,
    pub(crate) conn_gen: u64,
    pub(crate) once_connected: bool,
    pub(crate) selected_candidate: Option<String>,
    pub(crate) sent: u64,
    pub(crate) received: u64,
    pub(crate) last_recv_ms: i64,
    pub(crate) last_rekey_ms: i64,
    pub(crate) key_index: Option<bool>,
    pub(crate) backoff: Option<(i64, u64)>,
}

pub(crate) struct PeerMachine {
    pub(crate) peer: NodeId,
    pub(crate) initiator: bool,
    desired: bool,
    local_session: u64,
    last_gen: u64,
    local_candidates: Vec<String>,
    peer_candidates: Vec<String>,
    pending_candidates: HashMap<u64, Vec<String>>,
    session: Option<Box<Session>>,
    seen_sessions: HashSet<u64>,
    state: PeerState,
    config: PeerConfig,
}

impl PeerMachine {
    pub(crate) fn new(
        peer: NodeId,
        initiator: bool,
        local_session: u64,
        local_candidates: Vec<String>,
        config: PeerConfig,
    ) -> Self {
        Self {
            peer,
            initiator,
            desired: false,
            local_session,
            last_gen: 0,
            local_candidates,
            peer_candidates: Vec::new(),
            pending_candidates: HashMap::new(),
            session: None,
            seen_sessions: HashSet::new(),
            state: PeerState::Idle,
            config,
        }
    }

    pub(crate) fn set_desired(&mut self, desired: bool) {
        self.desired = desired;
    }

    pub(crate) fn set_local_candidates(&mut self, candidates: Vec<String>) {
        self.local_candidates = candidates;
    }

    fn extend_peer_candidates(&mut self, candidates: &[String]) -> Vec<String> {
        let mut new = Vec::new();
        for candidate in candidates {
            if self.peer_candidates.len() >= MAX_PEER_CANDIDATES {
                break;
            }
            if !self.peer_candidates.contains(candidate) {
                self.peer_candidates.push(candidate.clone());
                new.push(candidate.clone());
            }
        }
        new
    }

    pub(crate) fn is_desired(&self) -> bool {
        self.desired
    }

    pub(crate) fn is_active(&self) -> bool {
        matches!(
            self.state,
            PeerState::Dialing { .. } | PeerState::Probing { .. } | PeerState::Connected { .. }
        )
    }

    pub(crate) fn session(&self) -> Option<&Session> {
        self.session.as_deref()
    }

    pub(crate) fn generation(&self) -> Option<u64> {
        self.current_gen()
    }

    fn current_gen(&self) -> Option<u64> {
        self.session.as_ref().map(|session| session.generation)
    }

    pub(crate) fn status(&self, now: Instant, interface: Option<String>) -> PeerStatus {
        let (state, selected, traffic, attached, last_rx, last_rekey, backoff) = match &self.state {
            PeerState::Connected {
                selected,
                traffic,
                attached,
                last_rx,
                last_rekey,
                ..
            } => {
                let snapshot = traffic.snapshot();
                let received_at = snapshot.last_rx.unwrap_or(*last_rx);
                (
                    if *attached {
                        ConnState::Connected
                    } else {
                        ConnState::Connecting
                    },
                    Some(selected.remote.clone()),
                    Some(snapshot),
                    *attached,
                    now.duration_since(received_at).as_millis() as i64,
                    now.duration_since(*last_rekey).as_millis() as i64,
                    None,
                )
            }
            PeerState::Backoff { until, delay, .. } => (
                ConnState::Connecting,
                None,
                None,
                false,
                0,
                0,
                Some(((*until - now).as_millis() as i64, delay.as_millis() as u64)),
            ),
            PeerState::Closed => (ConnState::Closed, None, None, false, 0, 0, None),
            _ => (ConnState::Connecting, None, None, false, 0, 0, None),
        };
        let snapshot = traffic.unwrap_or_default();
        PeerStatus {
            node: self.peer,
            interface,
            state,
            initiator: self.initiator,
            peer_session: self.session.as_ref().map_or(0, |s| s.peer_session),
            conn_gen: self
                .session
                .as_ref()
                .map_or(self.last_gen, |session| session.generation),
            once_connected: attached,
            selected_candidate: selected,
            sent: snapshot.sent,
            received: snapshot.received,
            last_recv_ms: if attached { last_rx } else { 0 },
            last_rekey_ms: last_rekey,
            key_index: self.session.as_ref().map(|session| session.key_index),
            backoff,
        }
    }

    pub(crate) fn handle(&mut self, event: PeerEvent, now: Instant) -> Vec<PeerAction> {
        let mut actions = Vec::new();
        match event {
            PeerEvent::Desired => {
                self.desired = true;
                if matches!(self.state, PeerState::Idle | PeerState::Closed) {
                    self.state = PeerState::Idle;
                    if self.initiator {
                        actions.push(PeerAction::RequestDial);
                    } else {
                        let delay = self.interval(self.config.connect_interval);
                        self.state = PeerState::Backoff {
                            attempt: 0,
                            until: now + delay,
                            delay,
                            reason: BackoffReason::PeerRequest,
                        };
                    }
                }
            }
            PeerEvent::Undesired => {
                self.desired = false;
                self.close(&mut actions);
            }
            PeerEvent::Dial { generation } => {
                if !matches!(
                    self.state,
                    PeerState::Idle | PeerState::Backoff { .. } | PeerState::Closed
                ) {
                    return actions;
                }
                self.peer_candidates.clear();
                self.pending_candidates.clear();
                let session = Session::new(generation);
                let Ok(public_key) = session.public_key_json() else {
                    self.fail(BackoffReason::Handshake, now, &mut actions);
                    return actions;
                };
                self.session = Some(Box::new(session));
                self.last_gen = generation;
                self.state = PeerState::Dialing {
                    deadline: now + self.config.handshake_timeout,
                };
                tracing::debug!(
                    "node {:X}: dial generation {generation} (initiator={})",
                    self.peer,
                    self.initiator
                );
                actions.push(PeerAction::Send {
                    msg: ControlMessage::Shake {
                        candidates: self.local_candidates.clone(),
                        public_key,
                        session: self.local_session,
                        conn_gen: generation,
                    },
                });
            }
            PeerEvent::Control { msg } => self.handle_control(msg, now, &mut actions),
            PeerEvent::ControlFailed { generation } => {
                if self.current_gen() == Some(generation) {
                    self.fail(BackoffReason::Control, now, &mut actions);
                }
            }
            PeerEvent::ProbeDone {
                generation,
                successes,
            } => {
                if self.current_gen() != Some(generation) {
                    tracing::debug!(
                        "node {:X}: ignoring stale ProbeDone for generation {generation}",
                        self.peer
                    );
                    return actions;
                }
                let PeerState::Probing { phase, .. } = &self.state else {
                    return actions;
                };
                if !matches!(phase, ProbePhase::Collecting) {
                    return actions;
                }
                let mut successes = successes;
                successes.sort_by_key(|pair| std::cmp::Reverse(pair.score));
                let Some(first) = successes.first().cloned() else {
                    actions.push(PeerAction::StopProbe { generation });
                    self.fail(BackoffReason::Probe, now, &mut actions);
                    return actions;
                };
                let selected = selected_path(&first);
                self.state = PeerState::Probing {
                    phase: ProbePhase::AwaitAccept {
                        successes,
                        index: 0,
                        selected: selected.clone(),
                        route: None,
                        accepted: false,
                    },
                    deadline: now + self.config.select_timeout,
                };
                actions.push(PeerAction::OpenRoute {
                    generation,
                    local: selected.local.clone(),
                    remote: selected.remote_data.clone(),
                });
                actions.push(PeerAction::Send {
                    msg: ControlMessage::PathSelect {
                        conn_gen: generation,
                        local: selected.local_select,
                        remote: selected.remote,
                    },
                });
            }
            PeerEvent::ProbeFailed { generation, reason } => {
                if self.current_gen() == Some(generation) {
                    tracing::debug!("node {:X}: probe failed: {reason}", self.peer);
                    self.fail(BackoffReason::Probe, now, &mut actions);
                }
            }
            PeerEvent::RouteOpened { generation, result } => {
                self.handle_route_opened(generation, result, now, &mut actions);
            }
            PeerEvent::Attached {
                generation,
                traffic,
            } => {
                let matches = self.current_gen() == Some(generation);
                if let PeerState::Connected {
                    traffic: current,
                    attached,
                    last_rx,
                    last_rekey,
                    ..
                } = &mut self.state
                    && matches
                {
                    *current = traffic;
                    *attached = true;
                    *last_rx = now;
                    *last_rekey = now;
                }
            }
            PeerEvent::AttachFailed { generation, reason } => {
                if self.current_gen() == Some(generation) {
                    tracing::debug!("node {:X}: attach failed: {reason}", self.peer);
                    self.fail(BackoffReason::Attach, now, &mut actions);
                }
            }
            PeerEvent::Tick => self.tick(now, &mut actions),
        }
        actions
    }

    fn handle_control(&mut self, msg: ControlMessage, now: Instant, actions: &mut Vec<PeerAction>) {
        match msg {
            ControlMessage::Shake {
                candidates,
                public_key,
                session,
                conn_gen,
            } => {
                if self.initiator {
                    if !matches!(self.state, PeerState::Dialing { .. })
                        || self.current_gen() != Some(conn_gen)
                    {
                        tracing::debug!(
                            "node {:X}: ignoring Shake generation {conn_gen} while dialing={} current_gen={:?}",
                            self.peer,
                            matches!(self.state, PeerState::Dialing { .. }),
                            self.current_gen()
                        );
                        return;
                    }
                    let Some(local) = self.session.as_mut() else {
                        return;
                    };
                    let Ok(public) = parse_public_key(&public_key) else {
                        self.fail(BackoffReason::Handshake, now, actions);
                        return;
                    };
                    local.peer_session = session;
                    if let Err(err) = local.derive(public) {
                        tracing::warn!("node {:X}: failed to derive keys: {err}", self.peer);
                        self.fail(BackoffReason::Handshake, now, actions);
                        return;
                    }
                    self.state = PeerState::Probing {
                        phase: ProbePhase::Collecting,
                        deadline: now + self.config.probe_window + self.config.select_timeout,
                    };
                    tracing::debug!(
                        "node {:X}: accepted Shake response generation {conn_gen}, starting initiator probe",
                        self.peer
                    );
                    if let Some(pending) = self.pending_candidates.remove(&conn_gen) {
                        self.extend_peer_candidates(&pending);
                    }
                    self.extend_peer_candidates(&candidates);
                    actions.push(PeerAction::StartProbe {
                        generation: conn_gen,
                        role: ProbeRole::Initiator,
                        peer_candidates: self.peer_candidates.clone(),
                    });
                } else {
                    let current_session = self.session.as_ref().map(|session| session.peer_session);
                    if let Some(current) = current_session {
                        if session != current && self.seen_sessions.contains(&session) {
                            tracing::debug!(
                                "node {:X}: ignoring replayed Shake session {session}",
                                self.peer
                            );
                            return;
                        }
                        if session == current && conn_gen <= self.last_gen {
                            tracing::debug!(
                                "node {:X}: ignoring stale Shake generation {conn_gen} (last {})",
                                self.peer,
                                self.last_gen
                            );
                            return;
                        }
                    } else if self.seen_sessions.contains(&session) && conn_gen <= self.last_gen {
                        tracing::debug!(
                            "node {:X}: ignoring stale Shake session {session} generation {conn_gen}",
                            self.peer
                        );
                        return;
                    }
                    if self.session.is_some() && conn_gen < self.last_gen {
                        tracing::debug!(
                            "node {:X}: accepting new Shake session {session} with lower generation {conn_gen} (last {})",
                            self.peer,
                            self.last_gen
                        );
                    }
                    self.leave_active(actions);
                    let Ok(public) = parse_public_key(&public_key) else {
                        return;
                    };
                    let mut next = Session::new(conn_gen);
                    next.peer_session = session;
                    if let Err(err) = next.derive(public) {
                        tracing::warn!("node {:X}: failed to derive keys: {err}", self.peer);
                        return;
                    }
                    let Ok(own_public) = next.public_key_json() else {
                        return;
                    };
                    self.last_gen = conn_gen;
                    self.seen_sessions.insert(session);
                    if self.seen_sessions.len() > 16 {
                        self.seen_sessions.clear();
                        self.seen_sessions.insert(session);
                    }
                    self.session = Some(Box::new(next));
                    self.peer_candidates.clear();
                    if let Some(pending) = self.pending_candidates.remove(&conn_gen) {
                        self.extend_peer_candidates(&pending);
                    }
                    self.extend_peer_candidates(&candidates);
                    self.state = PeerState::Probing {
                        phase: ProbePhase::WaitSelect {
                            selected: None,
                            route: None,
                        },
                        deadline: now + self.config.probe_window + self.config.select_timeout,
                    };
                    tracing::debug!(
                        "node {:X}: accepted Shake generation {conn_gen}, starting responder probe",
                        self.peer
                    );
                    actions.push(PeerAction::Send {
                        msg: ControlMessage::Shake {
                            candidates: self.local_candidates.clone(),
                            public_key: own_public,
                            session: self.local_session,
                            conn_gen,
                        },
                    });
                    actions.push(PeerAction::StartProbe {
                        generation: conn_gen,
                        role: ProbeRole::Responder,
                        peer_candidates: self.peer_candidates.clone(),
                    });
                }
            }
            ControlMessage::Candidates {
                conn_gen,
                candidates,
            } => {
                if self.current_gen() != Some(conn_gen) {
                    if conn_gen > self.last_gen {
                        if !self.pending_candidates.contains_key(&conn_gen)
                            && self.pending_candidates.len() >= MAX_PENDING_GENERATIONS
                        {
                            return;
                        }
                        let pending = self.pending_candidates.entry(conn_gen).or_default();
                        if pending.len() < MAX_PEER_CANDIDATES {
                            pending.extend(candidates);
                        }
                    }
                    return;
                }
                let new = self.extend_peer_candidates(&candidates);
                if !new.is_empty() && matches!(self.state, PeerState::Probing { .. }) {
                    actions.push(PeerAction::AddCandidates {
                        generation: conn_gen,
                        candidates: new,
                    });
                }
            }
            ControlMessage::ConnectRequest {
                responder_session,
                seen_gen,
            } => {
                if !self.initiator {
                    return;
                }
                let stale = match self.current_gen() {
                    Some(generation) => {
                        !(generation > seen_gen.unwrap_or(0)
                            || self
                                .session
                                .as_ref()
                                .is_some_and(|s| s.peer_session == responder_session))
                    }
                    None => true,
                };
                if !stale {
                    return;
                }
                self.leave_active(actions);
                self.session = None;
                self.state = PeerState::Backoff {
                    attempt: 0,
                    until: now,
                    delay: Duration::ZERO,
                    reason: BackoffReason::PeerRequest,
                };
                actions.push(PeerAction::RequestDial);
            }
            ControlMessage::PathSelect {
                conn_gen,
                local,
                remote,
            } => {
                if self.initiator || self.current_gen() != Some(conn_gen) {
                    return;
                }
                let PeerState::Probing { phase, .. } = &mut self.state else {
                    return;
                };
                let ProbePhase::WaitSelect { selected, .. } = phase else {
                    return;
                };
                *selected = Some(SelectedPath {
                    local: remote.clone(),
                    remote: local.clone(),
                    local_select: remote.clone(),
                    remote_data: local.clone(),
                });
                actions.push(PeerAction::OpenRoute {
                    generation: conn_gen,
                    local: remote,
                    remote: local,
                });
            }
            ControlMessage::PathAccept { conn_gen } => {
                if !self.initiator || self.current_gen() != Some(conn_gen) {
                    return;
                }
                let PeerState::Probing { phase, .. } = &mut self.state else {
                    return;
                };
                let ProbePhase::AwaitAccept {
                    selected,
                    route,
                    accepted,
                    ..
                } = phase
                else {
                    return;
                };
                *accepted = true;
                if let Some(route) = route.clone() {
                    let selected = selected.clone();
                    self.enter_connected(route, selected, now, actions);
                }
            }
            ControlMessage::PathReject { conn_gen, reason } => {
                if !self.initiator || !self.try_next_success(conn_gen, now, actions) {
                    tracing::debug!("node {:X}: path rejected: {reason}", self.peer);
                    if self.current_gen() == Some(conn_gen) {
                        self.fail(BackoffReason::Probe, now, actions);
                    }
                }
            }
            ControlMessage::Rekey {
                conn_gen,
                index,
                public_key,
            } => {
                let Some(generation) = self.current_gen() else {
                    return;
                };
                if conn_gen != generation {
                    return;
                }
                let PeerState::Connected { .. } = &self.state else {
                    return;
                };
                let Some(session) = self.session.as_mut() else {
                    return;
                };
                let Ok(public) = parse_public_key(&public_key) else {
                    return;
                };
                if self.initiator {
                    if let Err(err) = session.confirm_rekey(public, index) {
                        tracing::warn!("node {:X}: rekey failed: {err}", self.peer);
                        return;
                    }
                    let public_key = session.public_key_json().unwrap_or_default();
                    self.set_rekeyed(
                        now,
                        false,
                        actions,
                        Some(ControlMessage::RekeyConfirm {
                            conn_gen: generation,
                            index,
                            public_key,
                        }),
                    );
                } else {
                    match session.accept_rekey(public, index) {
                        Ok(public_key) => {
                            self.set_rekeyed(
                                now,
                                false,
                                actions,
                                Some(ControlMessage::Rekey {
                                    conn_gen: generation,
                                    index,
                                    public_key,
                                }),
                            );
                        }
                        Err(err) => tracing::warn!("node {:X}: rekey failed: {err}", self.peer),
                    }
                }
            }
            ControlMessage::RekeyConfirm {
                conn_gen,
                index,
                public_key,
            } => {
                if self.initiator {
                    return;
                }
                let Some(generation) = self.current_gen() else {
                    return;
                };
                if conn_gen != generation {
                    return;
                }
                let PeerState::Connected { .. } = &self.state else {
                    return;
                };
                let Some(session) = self.session.as_mut() else {
                    return;
                };
                let Ok(public) = parse_public_key(&public_key) else {
                    return;
                };
                if let Err(err) = session.confirm_send(public, index) {
                    tracing::warn!("node {:X}: rekey confirm failed: {err}", self.peer);
                    return;
                }
                self.set_rekeyed(now, false, actions, None);
            }
        }
    }

    fn set_rekeyed(
        &mut self,
        now: Instant,
        pending: bool,
        actions: &mut Vec<PeerAction>,
        reply: Option<ControlMessage>,
    ) {
        if let PeerState::Connected {
            last_rekey,
            rekey_pending,
            ..
        } = &mut self.state
        {
            *last_rekey = now;
            *rekey_pending = pending;
        }
        if let Some(msg) = reply {
            actions.push(PeerAction::Send { msg });
        }
    }

    fn handle_route_opened(
        &mut self,
        generation: u64,
        result: Result<Arc<RouteHandle>, String>,
        now: Instant,
        actions: &mut Vec<PeerAction>,
    ) {
        if self.current_gen() != Some(generation) {
            tracing::debug!(
                "node {:X}: ignoring stale RouteOpened for generation {generation}",
                self.peer
            );
            if let Ok(route) = &result {
                actions.push(PeerAction::CloseRoute {
                    route: route.clone(),
                });
            }
            return;
        }
        let PeerState::Probing { phase, .. } = &mut self.state else {
            if let Ok(route) = &result {
                actions.push(PeerAction::CloseRoute {
                    route: route.clone(),
                });
            }
            return;
        };
        match phase {
            ProbePhase::WaitSelect { selected, route } => {
                let Some(selected) = selected.clone() else {
                    if let Ok(route) = &result {
                        actions.push(PeerAction::CloseRoute {
                            route: route.clone(),
                        });
                    }
                    return;
                };
                match result {
                    Ok(opened) => {
                        *route = Some(opened.clone());
                        let selected = selected.clone();
                        self.enter_connected(opened, selected, now, actions);
                        actions.push(PeerAction::StopProbe { generation });
                        actions.push(PeerAction::Send {
                            msg: ControlMessage::PathAccept {
                                conn_gen: generation,
                            },
                        });
                    }
                    Err(reason) => {
                        tracing::debug!("node {:X}: open route failed: {reason}", self.peer);
                        actions.push(PeerAction::Send {
                            msg: ControlMessage::PathReject {
                                conn_gen: generation,
                                reason,
                            },
                        });
                    }
                }
            }
            ProbePhase::AwaitAccept {
                route,
                accepted,
                selected,
                ..
            } => match result {
                Ok(opened) => {
                    *route = Some(opened.clone());
                    if *accepted {
                        let selected = selected.clone();
                        self.enter_connected(opened, selected, now, actions);
                        actions.push(PeerAction::StopProbe { generation });
                    }
                }
                Err(reason) => {
                    tracing::debug!("node {:X}: open route failed: {reason}", self.peer);
                    if !self.try_next_success(generation, now, actions) {
                        self.fail(BackoffReason::Probe, now, actions);
                    }
                }
            },
            ProbePhase::Collecting => {}
        }
    }

    fn try_next_success(
        &mut self,
        generation: u64,
        now: Instant,
        actions: &mut Vec<PeerAction>,
    ) -> bool {
        if self.current_gen() != Some(generation) {
            return false;
        }
        let PeerState::Probing { phase, .. } = &mut self.state else {
            return false;
        };
        let ProbePhase::AwaitAccept {
            successes,
            index,
            selected,
            route,
            accepted,
        } = phase
        else {
            return false;
        };
        if let Some(route) = route.take() {
            actions.push(PeerAction::CloseRoute { route });
        }
        *accepted = false;
        *index += 1;
        let Some(next) = successes.get(*index).cloned() else {
            return false;
        };
        *selected = selected_path(&next);
        actions.push(PeerAction::OpenRoute {
            generation,
            local: next.local.clone(),
            remote: selected.remote_data.clone(),
        });
        actions.push(PeerAction::Send {
            msg: ControlMessage::PathSelect {
                conn_gen: generation,
                local: selected.local_select.clone(),
                remote: next.remote,
            },
        });
        let _ = now;
        true
    }

    fn enter_connected(
        &mut self,
        route: Arc<RouteHandle>,
        selected: SelectedPath,
        now: Instant,
        actions: &mut Vec<PeerAction>,
    ) {
        let generation = self
            .session
            .as_ref()
            .map_or(0, |session| session.generation);
        self.state = PeerState::Connected {
            route: route.clone(),
            traffic: Traffic::new(),
            attached: false,
            selected,
            last_rx: now,
            last_rekey: now,
            rekey_pending: false,
        };
        actions.push(PeerAction::StopProbe { generation });
        actions.push(PeerAction::Attach { generation, route });
    }

    fn tick(&mut self, now: Instant, actions: &mut Vec<PeerAction>) {
        let config = self.config;
        match &mut self.state {
            PeerState::Dialing { deadline } => {
                if now >= *deadline {
                    self.fail(BackoffReason::Handshake, now, actions);
                }
            }
            PeerState::Probing { deadline, .. } => {
                if now >= *deadline {
                    let generation = self.current_gen().unwrap_or(0);
                    actions.push(PeerAction::StopProbe { generation });
                    self.fail(BackoffReason::Probe, now, actions);
                }
            }
            PeerState::Connected {
                attached,
                last_rx,
                last_rekey,
                rekey_pending,
                traffic,
                ..
            } => {
                let snapshot = traffic.snapshot();
                let received_at = snapshot.last_rx.unwrap_or(*last_rx);
                if *attached && now.duration_since(received_at) >= self.config.connection_timeout {
                    self.fail(BackoffReason::Liveness, now, actions);
                    return;
                }
                if !*attached && now.duration_since(*last_rx) >= self.config.handshake_timeout {
                    self.fail(BackoffReason::Attach, now, actions);
                    return;
                }
                if self.initiator
                    && *attached
                    && !*rekey_pending
                    && now.duration_since(*last_rekey) >= self.config.rekey_timeout
                {
                    let Some(session) = self.session.as_mut() else {
                        return;
                    };
                    match session.start_rekey() {
                        Ok((index, public_key)) => {
                            *last_rekey = now;
                            *rekey_pending = true;
                            actions.push(PeerAction::Send {
                                msg: ControlMessage::Rekey {
                                    conn_gen: session.generation,
                                    index,
                                    public_key,
                                },
                            });
                        }
                        Err(err) => {
                            tracing::warn!("node {:X}: rekey start failed: {err}", self.peer);
                            *last_rekey = now;
                        }
                    }
                }
                if *rekey_pending
                    && now.duration_since(*last_rekey) >= self.config.handshake_timeout
                {
                    *rekey_pending = false;
                }
            }
            PeerState::Backoff {
                until,
                delay,
                attempt,
                reason,
                ..
            } => {
                if now >= *until {
                    tracing::debug!(?reason, "node {:X}: retrying backoff", self.peer);
                    if self.initiator {
                        actions.push(PeerAction::RequestDial);
                    } else {
                        let seen_gen = (self.last_gen > 0).then_some(self.last_gen);
                        let next_attempt = attempt.saturating_add(1);
                        let next_delay = backoff_delay(config, next_attempt);
                        *attempt = next_attempt;
                        *until = now + next_delay;
                        *delay = next_delay;
                        actions.push(PeerAction::Send {
                            msg: ControlMessage::ConnectRequest {
                                responder_session: self.local_session,
                                seen_gen,
                            },
                        });
                    }
                }
            }
            PeerState::Idle => {
                if self.desired {
                    if self.initiator {
                        actions.push(PeerAction::RequestDial);
                    } else {
                        let delay = self.interval(self.config.connect_interval);
                        self.state = PeerState::Backoff {
                            attempt: 0,
                            until: now + delay,
                            delay,
                            reason: BackoffReason::PeerRequest,
                        };
                    }
                }
            }
            PeerState::Closed => {}
        }
    }

    fn leave_active(&mut self, actions: &mut Vec<PeerAction>) {
        match &self.state {
            PeerState::Probing { phase, .. } => {
                let route = match phase {
                    ProbePhase::Collecting => None,
                    ProbePhase::AwaitAccept { route, .. }
                    | ProbePhase::WaitSelect { route, .. } => route.clone(),
                };
                if let Some(route) = route {
                    actions.push(PeerAction::CloseRoute { route });
                }
                if let Some(generation) = self.current_gen() {
                    actions.push(PeerAction::StopProbe { generation });
                }
            }
            PeerState::Connected { route, .. } => {
                actions.push(PeerAction::Detach);
                actions.push(PeerAction::CloseRoute {
                    route: route.clone(),
                });
            }
            _ => {}
        }
    }

    fn close(&mut self, actions: &mut Vec<PeerAction>) {
        self.leave_active(actions);
        self.session = None;
        self.state = PeerState::Closed;
        actions.push(PeerAction::Close);
    }

    fn fail(&mut self, reason: BackoffReason, now: Instant, actions: &mut Vec<PeerAction>) {
        let attempt = match &self.state {
            PeerState::Backoff { attempt, .. } => attempt.saturating_add(1),
            _ => 1,
        };
        self.leave_active(actions);
        self.session = None;
        let delay = self.backoff(attempt);
        self.state = PeerState::Backoff {
            attempt,
            until: now + delay,
            delay,
            reason,
        };
    }

    fn backoff(&self, attempt: u32) -> Duration {
        backoff_delay(self.config, attempt)
    }

    fn interval(&self, base: Duration) -> Duration {
        jitter(base, self.config.backoff_jitter)
    }
}

fn backoff_delay(config: PeerConfig, attempt: u32) -> Duration {
    let shift = attempt.min(16);
    let base = config.backoff_min.saturating_mul(1u32 << shift);
    jitter(base.min(config.backoff_max), config.backoff_jitter)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::transport::{ProbePair, Transport, TransportConfig};

    use super::*;
    use crate::fullmesh::ControlMessage;

    fn config() -> TransportConfig {
        TransportConfig {
            include_loopback: true,
            ..Default::default()
        }
    }

    #[test]
    fn backoff_reaches_ten_minute_cap() {
        let delay = backoff_delay(PeerConfig::default(), 16);
        assert!(delay >= Duration::from_secs(8 * 60));
        assert!(delay <= Duration::from_secs(12 * 60));
    }

    fn send_shake(actions: &[PeerAction]) -> ControlMessage {
        actions
            .iter()
            .find_map(|action| match action {
                PeerAction::Send { msg } => Some(msg.clone()),
                _ => None,
            })
            .expect("shake action")
    }

    #[tokio::test]
    async fn handshake_reaches_connected_on_both_sides() {
        let transport_a = Transport::gather(config()).await.unwrap();
        let transport_b = Transport::gather(config()).await.unwrap();
        let candidate_a = transport_a.candidates()[0].clone();
        let candidate_b = transport_b.candidates()[0].clone();
        let mut a = PeerMachine::new(
            1,
            true,
            11,
            transport_a.candidates_sdp(),
            PeerConfig::default(),
        );
        let mut b = PeerMachine::new(
            2,
            false,
            22,
            transport_b.candidates_sdp(),
            PeerConfig::default(),
        );
        let now = Instant::now();

        let actions = a.handle(PeerEvent::Desired, now);
        assert!(matches!(actions.as_slice(), [PeerAction::RequestDial]));
        let actions = a.handle(PeerEvent::Dial { generation: 1 }, now);
        let shake = send_shake(&actions);

        let actions = b.handle(PeerEvent::Control { msg: shake }, now);
        let reply = send_shake(&actions);
        let actions = a.handle(PeerEvent::Control { msg: reply }, now);
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, PeerAction::StartProbe { .. }))
        );

        let pair = ProbePair {
            local: candidate_a.to_sdp(),
            remote: candidate_b.to_sdp(),
            score: 1,
            local_id: candidate_a.id,
            remote_addr: candidate_b.address,
            local_mapped: None,
            remote_observed: None,
        };
        let actions = a.handle(
            PeerEvent::ProbeDone {
                generation: 1,
                successes: vec![pair],
            },
            now,
        );
        let select = actions
            .iter()
            .find_map(|action| match action {
                PeerAction::Send { msg } => match msg {
                    ControlMessage::PathSelect { .. } => Some(msg.clone()),
                    _ => None,
                },
                _ => None,
            })
            .expect("path select");

        let actions = b.handle(PeerEvent::Control { msg: select }, now);
        let open = actions
            .iter()
            .find_map(|action| match action {
                PeerAction::OpenRoute { local, remote, .. } => {
                    Some((local.clone(), remote.clone()))
                }
                _ => None,
            })
            .expect("responder opens route");
        let b_route = transport_b
            .open_route(candidate_b.id, candidate_a.address)
            .await
            .unwrap();
        assert_eq!(open, (candidate_b.to_sdp(), candidate_a.to_sdp()));
        let actions = b.handle(
            PeerEvent::RouteOpened {
                generation: 1,
                result: Ok(Arc::new(b_route)),
            },
            now,
        );
        assert!(actions.iter().any(|action| matches!(
            action,
            PeerAction::Send {
                msg: ControlMessage::PathAccept { .. }
            }
        )));
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, PeerAction::Attach { .. }))
        );
        let accept = actions
            .iter()
            .find_map(|action| match action {
                PeerAction::Send { msg } => match msg {
                    ControlMessage::PathAccept { .. } => Some(msg.clone()),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        let actions = b.handle(
            PeerEvent::Attached {
                generation: 1,
                traffic: Traffic::new(),
            },
            now,
        );
        assert!(actions.is_empty());
        assert_eq!(b.status(now, None).state, ConnState::Connected);

        let a_route = transport_a
            .open_route(candidate_a.id, candidate_b.address)
            .await
            .unwrap();
        let _ = a.handle(
            PeerEvent::RouteOpened {
                generation: 1,
                result: Ok(Arc::new(a_route)),
            },
            now,
        );
        let actions = a.handle(PeerEvent::Control { msg: accept }, now);
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, PeerAction::Attach { .. }))
        );
        a.handle(
            PeerEvent::Attached {
                generation: 1,
                traffic: Traffic::new(),
            },
            now,
        );
        assert_eq!(a.status(now, None).state, ConnState::Connected);
    }
}
