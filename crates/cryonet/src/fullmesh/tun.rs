use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use bytes::Bytes;
use tokio::{
    select,
    sync::{mpsc, watch},
};
use tracing::{debug, error, warn};
use tun_rs::{AsyncDevice, DeviceBuilder};
#[cfg(target_os = "linux")]
use tun_rs::{GROTable, IDEAL_BATCH_SIZE, VIRTIO_NET_HDR_LEN};

use crate::{
    errors::CryonetError,
    fullmesh::{
        control::{self, ControlFrame, MtuProber, MtuSnapshot, MtuView},
        icmp,
        path::{PathReceiver, PathSender},
    },
    mesh::packet::NodeId,
    utils::{delayed_interval, enable_mpls_input, jitter},
};

// IFNAMSIZ (16) minus the terminating NUL.
const MAX_INTERFACE_NAME_LEN: usize = 15;
const TUN_PI_LEN: u16 = 4;
// 64 bits of node ID take at most 13 base32 digits.
const ENCODED_NODE_ID_LEN: usize = 13;
// Crockford's base32 alphabet, lowercase: no i, l, o or u to avoid ambiguity.
const NODE_ID_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

pub(crate) struct TunManager {
    interface_prefix: String,
    enable_packet_information: bool,
    enable_mpls: bool,
    mpls_headroom: u16,
    pmtu_floor: u16,
    ipv6: Option<Ipv6Addr>,
    ipv6_subnet: u8,
    keepalive_interval: Duration,
    batch: bool,
    mtu: Option<u16>,

    devices: HashMap<NodeId, Weak<AsyncDevice>>,
    tasks: HashMap<NodeId, watch::Sender<bool>>,
    mtus: HashMap<NodeId, Arc<MtuSnapshot>>,
}

/// Encodes a node ID as Crockford base32, most significant digit first and
/// without padding, so that it is stable and injective over the whole u64.
fn encode_node_id(mut node_id: NodeId) -> String {
    let mut buf = [0u8; ENCODED_NODE_ID_LEN];
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = NODE_ID_ALPHABET[(node_id & 0x1f) as usize];
        node_id >>= 5;
        if node_id == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[pos..])
        .expect("the base32 alphabet is ASCII")
        .to_owned()
}

fn interface_name(prefix: &str, node_id: NodeId) -> String {
    format!("{prefix}{}", encode_node_id(node_id))
}

fn validate_interface_prefix(prefix: &str) -> Result<()> {
    if prefix.is_empty() {
        bail!("interface prefix must not be empty");
    }
    if !prefix
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        bail!(
            "interface prefix {prefix:?} contains characters that are not allowed in interface names"
        );
    }
    if prefix.starts_with('-') {
        bail!("interface prefix must not start with '-'");
    }
    let max_prefix_len = MAX_INTERFACE_NAME_LEN - ENCODED_NODE_ID_LEN;
    if prefix.len() > max_prefix_len {
        bail!(
            "interface prefix {prefix:?} is too long: at most {max_prefix_len} bytes fit together with a {ENCODED_NODE_ID_LEN}-digit node ID in the {MAX_INTERFACE_NAME_LEN}-byte interface name limit"
        );
    }
    Ok(())
}

impl TunManager {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        interface_prefix: String,
        enable_packet_information: bool,
        enable_mpls: bool,
        mpls_headroom: u16,
        pmtu_floor: u16,
        ipv6: Option<Ipv6Addr>,
        ipv6_subnet: u8,
        mtu: Option<u16>,
    ) -> Result<TunManager> {
        Self::new_with_parameters(
            interface_prefix,
            enable_packet_information,
            enable_mpls,
            mpls_headroom,
            pmtu_floor,
            ipv6,
            ipv6_subnet,
            Duration::from_secs(3),
            mtu,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_parameters(
        interface_prefix: String,
        enable_packet_information: bool,
        enable_mpls: bool,
        mpls_headroom: u16,
        pmtu_floor: u16,
        ipv6: Option<Ipv6Addr>,
        ipv6_subnet: u8,
        keepalive_interval: Duration,
        mtu: Option<u16>,
    ) -> Result<TunManager> {
        validate_interface_prefix(&interface_prefix)?;
        Ok(TunManager {
            interface_prefix,
            enable_packet_information,
            enable_mpls,
            mpls_headroom,
            pmtu_floor,
            ipv6,
            ipv6_subnet,
            keepalive_interval,
            mtu,
            batch: cfg!(target_os = "linux") && !enable_packet_information,
            devices: HashMap::new(),
            tasks: HashMap::new(),
            mtus: HashMap::new(),
        })
    }

    fn create_device(&mut self, node_id: NodeId, mtu: u16) -> Result<Arc<AsyncDevice>> {
        self.devices.retain(|_, device| device.strong_count() > 0);
        if let Some(device) = self.devices.get(&node_id).and_then(Weak::upgrade) {
            if device.mtu()? != mtu {
                device.set_mtu(mtu)?;
            }
            return Ok(device);
        }
        let name = interface_name(&self.interface_prefix, node_id);
        let mut batch = self.batch;
        let device = loop {
            let mut builder = DeviceBuilder::new()
                .mtu(mtu)
                .name(name.clone())
                .enable(true);
            #[cfg(target_os = "linux")]
            if batch {
                builder = builder.offload(true);
            }
            if self.enable_packet_information {
                builder = builder.packet_information(true);
            }
            if let Some(ipv6) = self.ipv6 {
                builder = builder.ipv6(ipv6, self.ipv6_subnet);
            }
            match builder.build_async() {
                Ok(device) => {
                    self.batch = batch;
                    break Arc::new(device);
                }
                Err(err) if batch => {
                    #[cfg(target_os = "linux")]
                    {
                        warn!("TUN offload is unavailable, falling back to single packets: {err}");
                        self.batch = false;
                        batch = false;
                        continue;
                    }
                    #[cfg(not(target_os = "linux"))]
                    return Err(err.into());
                }
                Err(err) => return Err(err.into()),
            }
        };
        if self.enable_mpls {
            enable_mpls_input(&device.name()?)?;
        }
        self.devices.insert(node_id, Arc::downgrade(&device));
        Ok(device)
    }
}

impl TunManager {
    pub(crate) async fn connected(
        &mut self,
        node_id: NodeId,
        sender: PathSender,
        receiver: PathReceiver,
        pmtu: bool,
    ) -> Result<()> {
        if let Some(stop) = self.tasks.remove(&node_id) {
            let _ = stop.send(true);
        }
        let mut mtu = self.mtu.unwrap_or_else(|| sender.tun_mtu());
        if self.mtu.is_none() && self.enable_packet_information {
            mtu = mtu.saturating_sub(TUN_PI_LEN);
        }
        let dev_send = self.create_device(node_id, mtu)?;
        let dev_recv = dev_send.clone();
        let device_mtu = dev_send.mtu()?;
        let pi = if self.enable_packet_information {
            TUN_PI_LEN
        } else {
            0
        };

        self.mtus.remove(&node_id);
        let snapshot = if pmtu {
            let snapshot = Arc::new(MtuSnapshot::new(pi, self.mpls_headroom, self.enable_mpls));
            self.mtus.insert(node_id, snapshot.clone());
            Some(snapshot)
        } else {
            None
        };
        let (control_tx, control_rx) = if pmtu {
            let (tx, rx) = mpsc::channel(16);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let prober = snapshot.as_ref().map(|snapshot| {
            let ceiling = device_mtu.saturating_add(pi);
            let headroom = if self.enable_mpls {
                self.mpls_headroom
            } else {
                0
            };
            let floor = self.pmtu_floor.saturating_add(pi).saturating_add(headroom);
            MtuProber::new(floor, ceiling, snapshot.clone(), Instant::now())
        });

        let stop_tx = watch::channel(false).0;
        if self.batch {
            #[cfg(target_os = "linux")]
            {
                tokio::spawn(send_loop_batch(
                    node_id,
                    self.keepalive_interval,
                    sender,
                    dev_send,
                    snapshot.clone(),
                    control_rx,
                    prober,
                    stop_tx.subscribe(),
                ));
                tokio::spawn(recv_loop_batch(
                    node_id,
                    receiver,
                    dev_recv,
                    control_tx,
                    stop_tx.subscribe(),
                ));
            }
        } else {
            tokio::spawn(send_loop(
                node_id,
                self.keepalive_interval,
                sender,
                dev_send,
                self.enable_packet_information,
                snapshot,
                control_rx,
                prober,
                stop_tx.subscribe(),
            ));
            tokio::spawn(recv_loop(
                node_id,
                receiver,
                dev_recv,
                self.enable_packet_information,
                control_tx,
                stop_tx.subscribe(),
            ));
        }
        self.tasks.insert(node_id, stop_tx);
        Ok(())
    }

    pub(crate) async fn disconnected(&mut self, node_id: NodeId) -> Result<()> {
        if let Some(stop_tx) = self.tasks.remove(&node_id) {
            let _ = stop_tx.send(true);
        }
        self.mtus.remove(&node_id);
        Ok(())
    }

    pub(crate) async fn ips(&self) -> Result<Vec<IpAddr>> {
        let mut result = Vec::new();
        for device in self.devices.values() {
            let Some(device) = device.upgrade() else {
                continue;
            };
            let addresses = device.addresses()?;
            result.extend(addresses);
        }
        Ok(result)
    }

    pub(crate) fn interface(&self, node_id: NodeId) -> Option<String> {
        self.devices
            .get(&node_id)
            .and_then(|device| device.upgrade())
            .and_then(|device| device.name().ok())
    }

    pub(crate) fn mtu_view(&self, node_id: NodeId) -> Option<MtuView> {
        self.mtus.get(&node_id).map(|snapshot| snapshot.view())
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_loop(
    node_id: NodeId,
    keepalive_interval: Duration,
    mut sender: PathSender,
    device: Arc<AsyncDevice>,
    packet_information: bool,
    snapshot: Option<Arc<MtuSnapshot>>,
    mut control_rx: Option<mpsc::Receiver<ControlFrame>>,
    mut prober: Option<MtuProber>,
    mut stop: watch::Receiver<bool>,
) {
    let mtu = device.mtu().unwrap_or(1500) as usize;
    let pi = if packet_information {
        TUN_PI_LEN as usize
    } else {
        0
    };
    let mut buf = vec![0u8; mtu + pi];
    let mut keepalive_ticker = delayed_interval(jitter(keepalive_interval, 0.1));
    let keepalive = control::keepalive();
    let has_control = control_rx.is_some();
    let has_prober = prober.is_some();
    let mtu_deadline = prober.as_ref().map_or_else(
        || tokio::time::Instant::now() + Duration::from_secs(3600),
        |prober| tokio::time::Instant::from_std(prober.next_wakeup()),
    );
    let mtu_sleep = tokio::time::sleep_until(mtu_deadline);
    tokio::pin!(mtu_sleep);
    let mut last_icmp = None;
    let mut last_send_error = None;
    loop {
        select! {
            _ = stop.changed() => break,
            _ = keepalive_ticker.tick() => {
                if let Err(err) = sender.send(keepalive.clone()).await {
                    error!("Failed to send keepalive to node {node_id:X}: {err}");
                }
            }
            _ = &mut mtu_sleep, if has_prober => {
                if let Some(prober) = prober.as_mut() {
                    drive_prober(node_id, &mut sender, prober).await;
                    mtu_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::from_std(prober.next_wakeup()));
                }
            }
            frame = next_control(&mut control_rx), if has_control => {
                match frame {
                    Some(ControlFrame::Probe { token, size }) => {
                        if let Err(err) = sender.send(control::encode_ack(token, size)).await {
                            debug!("Failed to send MTU ack to node {node_id:X}: {err}");
                        }
                    }
                    Some(ControlFrame::Ack { token, size }) => {
                        if let Some(prober) = prober.as_mut() {
                            prober.on_ack(token, size, Instant::now());
                            drive_prober(node_id, &mut sender, prober).await;
                            mtu_sleep
                                .as_mut()
                                .reset(tokio::time::Instant::from_std(prober.next_wakeup()));
                        }
                    }
                    Some(ControlFrame::Keepalive) | Some(ControlFrame::Unknown) => {}
                    None => break,
                }
            }
            res = device.recv(&mut buf) => {
                let size = match res {
                    Ok(s) => s,
                    Err(err) => {
                        error!("Failed to read from TUN device for node {node_id:X}: {err}");
                        continue;
                    }
                };
                let bytes = Bytes::copy_from_slice(&buf[..size]);
                if let Some(snapshot) = &snapshot
                    && let Some((cap_data, cap_l3, is_mpls)) = snapshot.cap_for(&bytes)
                    && bytes.len() > cap_data
                {
                    if is_mpls {
                        debug!("Dropping oversized MPLS packet for node {node_id:X}");
                    } else {
                        maybe_icmp(
                            &device,
                            &bytes,
                            cap_l3,
                            packet_information,
                            false,
                            &mut last_icmp,
                        )
                        .await;
                    }
                    continue;
                }
                if let Some(prober) = prober.as_mut()
                    && prober.on_data(Instant::now())
                {
                    mtu_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::from_std(prober.next_wakeup()));
                }
                let len = bytes.len() as u16;
                if let Err(err) = sender.send(bytes).await {
                    report_send_error(&mut last_send_error, node_id, false, &err);
                    if is_message_too_long(&err)
                        && let Some(prober) = prober.as_mut()
                    {
                        prober.on_send_error(Instant::now(), len);
                        mtu_sleep
                            .as_mut()
                            .reset(tokio::time::Instant::from_std(prober.next_wakeup()));
                    }
                }
            }
        }
    }
}

async fn recv_loop(
    node_id: NodeId,
    mut receiver: PathReceiver,
    device: Arc<AsyncDevice>,
    packet_information: bool,
    control_tx: Option<mpsc::Sender<ControlFrame>>,
    mut stop: watch::Receiver<bool>,
) {
    let mtu = device.mtu().unwrap_or(1500) as usize;
    let pi = if packet_information {
        TUN_PI_LEN as usize
    } else {
        0
    };
    loop {
        select! {
            _ = stop.changed() => break,
            res = receiver.recv() => {
                let (packet, _) = match res {
                    Ok(p) => p,
                    Err(err) => match err.downcast_ref::<CryonetError>() {
                        Some(CryonetError::ChannelClosed) => break,
                        _ => {
                            error!("Failed to receive from node {node_id:X}: {err}");
                            continue;
                        }
                    }
                };
                if packet.is_empty() {
                    warn!("Received empty packet from node {node_id:X}");
                    continue;
                }
                if let Some(frame) = control::parse(&packet) {
                    match frame {
                        ControlFrame::Keepalive | ControlFrame::Unknown => {}
                        ControlFrame::Probe { .. } | ControlFrame::Ack { .. } => {
                            if let Some(tx) = &control_tx {
                                let _ = tx.try_send(frame);
                            }
                        }
                    }
                    continue;
                }
                if packet.len() > mtu + pi {
                    warn!("Dropping oversized packet from node {node_id:X}: {} bytes", packet.len());
                    continue;
                }
                if let Err(err) = device.send(&packet).await {
                    error!("Failed to write to TUN device for node {node_id:X}: {err}");
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(target_os = "linux")]
async fn send_loop_batch(
    node_id: NodeId,
    keepalive_interval: Duration,
    mut sender: PathSender,
    device: Arc<AsyncDevice>,
    snapshot: Option<Arc<MtuSnapshot>>,
    mut control_rx: Option<mpsc::Receiver<ControlFrame>>,
    mut prober: Option<MtuProber>,
    mut stop: watch::Receiver<bool>,
) {
    let mut original = vec![0u8; VIRTIO_NET_HDR_LEN + 65535];
    let mtu = device.mtu().unwrap_or(1500) as usize;
    let mut bufs = vec![vec![0u8; mtu.max(2048)]; IDEAL_BATCH_SIZE];
    let mut sizes = vec![0usize; IDEAL_BATCH_SIZE];
    let mut keepalive_ticker = delayed_interval(jitter(keepalive_interval, 0.1));
    let keepalive = control::keepalive();
    let has_control = control_rx.is_some();
    let has_prober = prober.is_some();
    let mtu_deadline = prober.as_ref().map_or_else(
        || tokio::time::Instant::now() + Duration::from_secs(3600),
        |prober| tokio::time::Instant::from_std(prober.next_wakeup()),
    );
    let mtu_sleep = tokio::time::sleep_until(mtu_deadline);
    tokio::pin!(mtu_sleep);
    let mut last_icmp = None;
    let mut last_send_error = None;
    loop {
        select! {
            _ = stop.changed() => break,
            _ = keepalive_ticker.tick() => {
                if let Err(err) = sender.send(keepalive.clone()).await {
                    error!("Failed to send keepalive to node {node_id:X}: {err}");
                }
            }
            _ = &mut mtu_sleep, if has_prober => {
                if let Some(prober) = prober.as_mut() {
                    drive_prober(node_id, &mut sender, prober).await;
                    mtu_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::from_std(prober.next_wakeup()));
                }
            }
            frame = next_control(&mut control_rx), if has_control => {
                match frame {
                    Some(ControlFrame::Probe { token, size }) => {
                        if let Err(err) = sender.send(control::encode_ack(token, size)).await {
                            debug!("Failed to send MTU ack to node {node_id:X}: {err}");
                        }
                    }
                    Some(ControlFrame::Ack { token, size }) => {
                        if let Some(prober) = prober.as_mut() {
                            prober.on_ack(token, size, Instant::now());
                            drive_prober(node_id, &mut sender, prober).await;
                            mtu_sleep
                                .as_mut()
                                .reset(tokio::time::Instant::from_std(prober.next_wakeup()));
                        }
                    }
                    Some(ControlFrame::Keepalive) | Some(ControlFrame::Unknown) => {}
                    None => break,
                }
            }
            res = device.recv_multiple(&mut original, &mut bufs, &mut sizes, 0) => {
                let n = match res {
                    Ok(n) => n,
                    Err(err) => {
                        error!("Failed to read batch from TUN for node {node_id:X}: {err}");
                        continue;
                    }
                };
                if n == 0 {
                    continue;
                }
                let mut packets = Vec::with_capacity(n);
                for (index, size) in sizes.iter().take(n).enumerate() {
                    if *size == 0 {
                        continue;
                    }
                    let packet = Bytes::copy_from_slice(&bufs[index][..*size]);
                    if let Some(snapshot) = &snapshot
                        && let Some((cap_data, cap_l3, is_mpls)) = snapshot.cap_for(&packet)
                        && packet.len() > cap_data
                    {
                        if is_mpls {
                            debug!("Dropping oversized MPLS packet for node {node_id:X}");
                        } else {
                            maybe_icmp(&device, &packet, cap_l3, false, true, &mut last_icmp).await;
                        }
                        continue;
                    }
                    packets.push(packet);
                }
                if packets.is_empty() {
                    continue;
                }
                if let Some(prober) = prober.as_mut()
                    && prober.on_data(Instant::now())
                {
                    mtu_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::from_std(prober.next_wakeup()));
                }
                let len = packets.iter().map(Bytes::len).max().unwrap_or(0) as u16;
                if let Err(err) = sender.send_batch(&packets).await {
                    report_send_error(&mut last_send_error, node_id, true, &err);
                    if is_message_too_long(&err)
                        && let Some(prober) = prober.as_mut()
                    {
                        prober.on_send_error(Instant::now(), len);
                        mtu_sleep
                            .as_mut()
                            .reset(tokio::time::Instant::from_std(prober.next_wakeup()));
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
async fn recv_loop_batch(
    node_id: NodeId,
    mut receiver: PathReceiver,
    device: Arc<AsyncDevice>,
    control_tx: Option<mpsc::Sender<ControlFrame>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut gro = GROTable::default();
    let mtu = device.mtu().unwrap_or(1500) as usize;
    loop {
        select! {
            _ = stop.changed() => break,
            res = receiver.recv_batch() => {
                let packets = match res {
                    Ok(packets) => packets,
                    Err(err) => {
                        if matches!(err.downcast_ref::<CryonetError>(), Some(CryonetError::ChannelClosed)) {
                            break;
                        }
                        error!("Failed to receive batch from node {node_id:X}: {err}");
                        continue;
                    }
                };
                let mut bufs = Vec::with_capacity(packets.len());
                for packet in packets {
                    if let Some(frame) = control::parse(&packet) {
                        match frame {
                            ControlFrame::Keepalive | ControlFrame::Unknown => {}
                            ControlFrame::Probe { .. } | ControlFrame::Ack { .. } => {
                                if let Some(tx) = &control_tx {
                                    let _ = tx.try_send(frame);
                                }
                            }
                        }
                        continue;
                    }
                    if packet.is_empty() || packet.len() > mtu {
                        continue;
                    }
                    let mut buf = vec![0u8; VIRTIO_NET_HDR_LEN + packet.len()];
                    buf[VIRTIO_NET_HDR_LEN..].copy_from_slice(&packet);
                    bufs.push(buf);
                }
                if bufs.is_empty() {
                    continue;
                }
                if let Err(err) = device
                    .send_multiple(&mut gro, &mut bufs, VIRTIO_NET_HDR_LEN)
                    .await
                {
                    error!("Failed to write batch to TUN for node {node_id:X}: {err}");
                }
            }
        }
    }
}

async fn drive_prober(node_id: NodeId, sender: &mut PathSender, prober: &mut MtuProber) {
    let now = Instant::now();
    if let Some(frame) = prober.poll(now) {
        let len = frame.len() as u16;
        if let Err(err) = sender.send(frame).await {
            debug!("Failed to send MTU probe to node {node_id:X}: {err}");
            if is_message_too_long(&err) {
                prober.on_send_error(Instant::now(), len);
            }
        }
    }
}

async fn next_control(rx: &mut Option<mpsc::Receiver<ControlFrame>>) -> Option<ControlFrame> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn is_message_too_long(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|error| error.raw_os_error() == Some(libc::EMSGSIZE))
}

fn report_send_error(
    last: &mut Option<Instant>,
    node_id: NodeId,
    batch: bool,
    err: &anyhow::Error,
) {
    let now = Instant::now();
    if last.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1)) {
        if batch {
            error!("Failed to send batch to node {node_id:X}: {err}");
        } else {
            error!("Failed to send to node {node_id:X}: {err}");
        }
        *last = Some(now);
    } else {
        debug!("Suppressed send error to node {node_id:X}: {err}");
    }
}

async fn maybe_icmp(
    device: &AsyncDevice,
    packet: &[u8],
    mtu: u16,
    pi: bool,
    batch: bool,
    last_icmp: &mut Option<Instant>,
) {
    let now = Instant::now();
    if (*last_icmp).is_some_and(|last| now.duration_since(last) < Duration::from_secs(1)) {
        return;
    }
    *last_icmp = Some(now);
    let Some(packet) = icmp::build_too_big(packet, mtu, pi) else {
        return;
    };
    if let Err(err) = write_tun(device, &packet, batch).await {
        error!("Failed to send ICMP packet-too-big: {err}");
    }
}

async fn write_tun(device: &AsyncDevice, packet: &[u8], batch: bool) -> Result<()> {
    if batch {
        #[cfg(target_os = "linux")]
        {
            let mut gro = GROTable::default();
            let mut buf = vec![0u8; VIRTIO_NET_HDR_LEN + packet.len()];
            buf[VIRTIO_NET_HDR_LEN..].copy_from_slice(packet);
            let mut bufs = vec![buf];
            device
                .send_multiple(&mut gro, &mut bufs, VIRTIO_NET_HDR_LEN)
                .await?;
            return Ok(());
        }
    }
    device.send(packet).await?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_ids_encode_to_stable_names() {
        assert_eq!(encode_node_id(0), "0");
        assert_eq!(encode_node_id(1), "1");
        assert_eq!(encode_node_id(9), "9");
        assert_eq!(encode_node_id(10), "a");
        assert_eq!(encode_node_id(31), "z");
        assert_eq!(encode_node_id(32), "10");
        assert_eq!(encode_node_id(1 << 60), "1000000000000");
        assert_eq!(encode_node_id(u64::MAX), "fzzzzzzzzzzzz");
    }

    #[test]
    fn the_longest_node_id_still_fits_the_interface_name_limit() {
        let name = interface_name("cn", u64::MAX);
        assert_eq!(name, "cnfzzzzzzzzzzzz");
        assert_eq!(name.len(), MAX_INTERFACE_NAME_LEN);
        assert_eq!(interface_name("cn", 1), "cn1");
    }

    #[test]
    fn interface_prefixes_are_validated() {
        assert!(validate_interface_prefix("cn").is_ok());
        assert!(validate_interface_prefix("c_").is_ok());
        assert!(validate_interface_prefix("").is_err());
        assert!(validate_interface_prefix("cnx").is_err());
        assert!(validate_interface_prefix("c/n").is_err());
        assert!(validate_interface_prefix("-c").is_err());
    }
}
