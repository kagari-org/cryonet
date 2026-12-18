use std::{
    any::Any,
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant as StdInstant},
};

use crate::{
    connection::ConnManagerHandle,
    fullmesh::FullMeshHandle,
    mesh::{
        MeshHandle,
        igp::IgpHandle,
        packet::{Packet, Payload},
    },
};
use anyhow::{Error, Result, anyhow};
use cryonet_uapi::{ConnState, CryonetUapi, DaemonInfo, FullMeshStats, Stats};
use sactor::sactor;
use serde::{Deserialize, Serialize};
use tokio::{
    fs::{create_dir_all, remove_file},
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    time::{Instant, Interval, interval},
};
use tracing::{debug, error};
use uuid::Uuid;

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

struct Request {
    command: CryonetUapi,
    reply: oneshot::Sender<CryonetUapi>,
}

async fn read_frame(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MESSAGE_BYTES {
        return Err(anyhow!("uapi message too large: {len} bytes"));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn write_frame(stream: &mut UnixStream, response: &CryonetUapi) -> Result<()> {
    let payload = serde_json::to_vec(response)?;
    if payload.len() > MAX_MESSAGE_BYTES {
        return Err(anyhow!("uapi response too large: {} bytes", payload.len()));
    }
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(&payload).await?;
    Ok(())
}

async fn serve_connection(mut stream: UnixStream, request_tx: mpsc::Sender<Request>) -> Result<()> {
    let bytes = read_frame(&mut stream).await?;
    let command: CryonetUapi = match serde_json::from_slice(&bytes) {
        Ok(command) => command,
        Err(err) => {
            let response = CryonetUapi::Error(format!("invalid request: {err}"));
            return write_frame(&mut stream, &response).await;
        }
    };
    let (reply, response) = oneshot::channel();
    request_tx
        .send(Request { command, reply })
        .await
        .map_err(|_| anyhow!("uapi actor is gone"))?;
    let response = response
        .await
        .map_err(|_| anyhow!("uapi actor dropped the request"))?;
    write_frame(&mut stream, &response).await
}

async fn accept_loop(listener: UnixListener, request_tx: mpsc::Sender<Request>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let request_tx = request_tx.clone();
                tokio::task::spawn_local(async move {
                    if let Err(err) = serve_connection(stream, request_tx).await {
                        debug!("uapi connection failed: {err:#}");
                    }
                });
            }
            Err(err) => {
                error!("Failed to accept uapi connection: {err:?}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

pub(crate) async fn collect_stats(
    mesh: &MeshHandle,
    igp: &IgpHandle,
    fm: &FullMeshHandle,
    uptime_ms: u64,
) -> Result<Stats> {
    let status = fm.get_peers().await?;
    let fullmesh = FullMeshStats {
        peers: status.peers.len() as u64,
        connected: status
            .peers
            .iter()
            .filter(|peer| peer.state == ConnState::Connected)
            .count() as u64,
        connecting: status
            .peers
            .iter()
            .filter(|peer| peer.state == ConnState::Connecting)
            .count() as u64,
        pending: status.pending.len() as u64,
        sent: status.peers.iter().map(|peer| peer.sent).sum(),
        received: status.peers.iter().map(|peer| peer.received).sum(),
    };
    Ok(Stats {
        uptime_ms,
        mesh: mesh.get_stats().await?,
        igp: igp.get_stats().await?,
        fullmesh,
    })
}

pub(crate) struct Uapi {
    handle: UapiHandle,

    mesh: MeshHandle,
    igp: IgpHandle,
    fm: FullMeshHandle,
    mgr: ConnManagerHandle,
    info: DaemonInfo,
    started_at: StdInstant,

    request_rx: mpsc::Receiver<Request>,
    packet_rx: mpsc::Receiver<Packet>,
    gc_ticker: Interval,
    ping_timeout: Duration,

    ping: HashMap<Uuid, (oneshot::Sender<CryonetUapi>, Instant)>,
}

#[typetag::serde]
impl Payload for UapiPayload {}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum UapiPayload {
    Ping(Uuid),
    Pong(Uuid),
}

#[sactor(pub(crate))]
impl Uapi {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new(
        mesh: MeshHandle,
        igp: IgpHandle,
        fm: FullMeshHandle,
        mgr: ConnManagerHandle,
        info: DaemonInfo,
        started_at: StdInstant,
        path: PathBuf,
    ) -> Result<UapiHandle> {
        Self::new_with_parameters(
            mesh,
            igp,
            fm,
            mgr,
            info,
            started_at,
            path,
            Duration::from_secs(30),
            Duration::from_secs(60),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new_with_parameters(
        mesh: MeshHandle,
        igp: IgpHandle,
        fm: FullMeshHandle,
        mgr: ConnManagerHandle,
        info: DaemonInfo,
        started_at: StdInstant,
        path: PathBuf,
        gc_interval: Duration,
        ping_timeout: Duration,
    ) -> Result<UapiHandle> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            create_dir_all(parent).await?;
        }
        let _ = remove_file(&path).await;
        let listener = UnixListener::bind(&path)?;
        let (request_tx, request_rx) = mpsc::channel(64);
        let packet_rx = mesh
            .add_dispatchee(Box::new(|packet| {
                packet
                    .payload
                    .as_payload()
                    .is_some_and(|payload| (payload as &dyn Any).is::<UapiPayload>())
            }))
            .await?;
        let (future, uapi) = Uapi::run(move |handle| Uapi {
            handle,
            mesh,
            igp,
            fm,
            mgr,
            info,
            started_at,
            request_rx,
            packet_rx,
            gc_ticker: interval(gc_interval),
            ping_timeout,
            ping: HashMap::new(),
        });
        tokio::task::spawn_local(future);
        tokio::task::spawn_local(accept_loop(listener, request_tx));
        Ok(uapi)
    }

    #[select]
    fn select(&mut self) -> Vec<Selection<'_>> {
        vec![
            selection!(self.packet_rx.recv().await, handle_packet, it => it),
            selection!(self.request_rx.recv().await, handle_request, it => it),
            selection!(self.gc_ticker.tick().await, gc),
        ]
    }

    #[no_reply]
    async fn handle_packet(&mut self, packet: Option<Packet>) -> Result<()> {
        let Some(packet) = packet else {
            self.handle.stop();
            return Ok(());
        };
        let src = packet.src;
        let uapi_payload = packet
            .payload
            .as_payload()
            .and_then(|payload| (payload as &dyn Any).downcast_ref::<UapiPayload>())
            .unwrap();
        use UapiPayload::*;
        match uapi_payload {
            Ping(uuid) => {
                self.mesh.send_packet(src, Box::new(Pong(*uuid))).await?;
            }
            Pong(uuid) => {
                if let Some((reply, _)) = self.ping.remove(uuid) {
                    let _ = reply.send(CryonetUapi::Pong);
                } else {
                    debug!("Received unexpected pong with uuid {uuid}, dropping");
                }
            }
        }
        Ok(())
    }

    #[no_reply]
    async fn handle_request(&mut self, request: Option<Request>) -> Result<()> {
        let Some(Request { command, reply }) = request else {
            return Ok(());
        };
        match command {
            CryonetUapi::Ping(dst) => {
                let uuid = Uuid::new_v4();
                if let Err(err) = self
                    .mesh
                    .send_packet(dst, Box::new(UapiPayload::Ping(uuid)))
                    .await
                {
                    let _ = reply.send(CryonetUapi::Error(format!("{err:#}")));
                    return Ok(());
                }
                self.ping.insert(uuid, (reply, Instant::now()));
            }
            command => match self.dispatch_message(command).await {
                Ok(response) => {
                    let _ = reply.send(response);
                }
                Err(err) => {
                    let _ = reply.send(CryonetUapi::Error(format!("{err:#}")));
                }
            },
        }
        Ok(())
    }

    #[skip]
    async fn dispatch_message(&mut self, cmd: CryonetUapi) -> Result<CryonetUapi> {
        use CryonetUapi::*;
        let response = match cmd {
            GetLinks => GetLinksResponse(self.mesh.get_links().await?),
            GetRoutes => GetRoutesResponse(self.mesh.get_routes().await?),
            GetIgpRoutes => GetIgpRoutesResponse(self.igp.get_routes().await?),
            GetIgpStatus => GetIgpStatusResponse(self.igp.get_status().await?),
            GetFullMeshPeers => GetFullMeshPeersResponse(self.fm.get_peers().await?),
            GetNodes => GetNodesResponse(self.mesh.get_nodes().await?),
            GetServers => GetServersResponse(self.mgr.get_servers().await?),
            GetInfo => {
                let mut info = self.info.clone();
                info.uptime_ms = self.started_at.elapsed().as_millis() as u64;
                info.local_ips = self.fm.get_local_ips().await?;
                GetInfoResponse(info)
            }
            GetStats => GetStatsResponse(
                collect_stats(
                    &self.mesh,
                    &self.igp,
                    &self.fm,
                    self.started_at.elapsed().as_millis() as u64,
                )
                .await?,
            ),
            other => Error(format!("unexpected request: {other:?}")),
        };
        Ok(response)
    }

    #[no_reply]
    async fn gc(&mut self) -> Result<()> {
        let now = Instant::now();
        let expired = self
            .ping
            .iter()
            .filter_map(|(uuid, (_, instant))| {
                (now.duration_since(*instant) > self.ping_timeout).then_some(*uuid)
            })
            .collect::<Vec<_>>();
        for uuid in expired {
            if let Some((reply, _)) = self.ping.remove(&uuid) {
                debug!("Removing expired ping with uuid {uuid}");
                let _ = reply.send(CryonetUapi::Error("ping timed out".to_owned()));
            }
        }
        Ok(())
    }

    #[handle_error]
    fn handle_error(&mut self, err: &Error) {
        error!("Error: {err:?}");
    }
}
