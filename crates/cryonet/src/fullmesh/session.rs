use std::sync::Arc;

use anyhow::{Result, anyhow};
use p256::{PublicKey, ecdh::EphemeralSecret, elliptic_curve::Generate};
use sha2::Sha256;
use tokio::sync::watch;

use crate::{
    fullmesh::path::{PathKey, PathReceiver, PathSender, Traffic},
    mesh::packet::NodeId,
};

use crate::transport::RouteHandle;

pub(crate) struct Session {
    pub(crate) generation: u64,
    pub(crate) peer_session: u64,
    ecdh: EphemeralSecret,
    send_key: watch::Sender<Option<PathKey>>,
    recv_key: watch::Sender<Option<PathKey>>,
    pub(crate) probe_key: String,
    pub(crate) key_index: bool,
}

impl Session {
    pub(crate) fn new(generation: u64) -> Self {
        let (send_key, _) = watch::channel(None);
        let (recv_key, _) = watch::channel(None);
        Self {
            generation,
            peer_session: 0,
            ecdh: EphemeralSecret::generate(),
            send_key,
            recv_key,
            probe_key: String::new(),
            key_index: false,
        }
    }

    pub(crate) fn public_key(&self) -> PublicKey {
        self.ecdh.public_key()
    }

    pub(crate) fn public_key_json(&self) -> Result<String> {
        Ok(serde_json::to_string(&self.public_key())?)
    }

    pub(crate) fn derive(&mut self, peer: PublicKey) -> Result<()> {
        let data = derive_key(&self.ecdh, &peer, b"cryonet-data")?;
        let probe = derive_key(&self.ecdh, &peer, b"cryonet-probe")?;
        self.probe_key = hex(&probe);
        self.send_key.send_replace(Some(PathKey {
            index: false,
            key: data.into(),
        }));
        self.recv_key.send_replace(Some(PathKey {
            index: false,
            key: data.into(),
        }));
        self.key_index = false;
        Ok(())
    }

    pub(crate) fn start_rekey(&mut self) -> Result<(bool, String)> {
        self.ecdh = EphemeralSecret::generate();
        let index = !self.key_index;
        Ok((index, self.public_key_json()?))
    }

    pub(crate) fn accept_rekey(&mut self, peer: PublicKey, index: bool) -> Result<String> {
        self.ecdh = EphemeralSecret::generate();
        let data = derive_key(&self.ecdh, &peer, b"cryonet-data")?;
        self.recv_key.send_replace(Some(PathKey {
            index,
            key: data.into(),
        }));
        self.public_key_json()
    }

    pub(crate) fn confirm_rekey(&mut self, peer: PublicKey, index: bool) -> Result<()> {
        let data = derive_key(&self.ecdh, &peer, b"cryonet-data")?;
        self.send_key.send_replace(Some(PathKey {
            index,
            key: data.into(),
        }));
        self.recv_key.send_replace(Some(PathKey {
            index,
            key: data.into(),
        }));
        self.key_index = index;
        Ok(())
    }

    pub(crate) fn confirm_send(&mut self, peer: PublicKey, index: bool) -> Result<()> {
        let data = derive_key(&self.ecdh, &peer, b"cryonet-data")?;
        self.send_key.send_replace(Some(PathKey {
            index,
            key: data.into(),
        }));
        self.key_index = index;
        Ok(())
    }

    pub(crate) fn attachment(
        &self,
        id: NodeId,
        peer_id: NodeId,
        route: Arc<RouteHandle>,
        encrypt_local: bool,
    ) -> (PathSender, PathReceiver, Traffic) {
        let traffic = Traffic::new();
        let sender = PathSender::new(
            id,
            peer_id,
            route.clone(),
            self.send_key.subscribe(),
            traffic.clone(),
            encrypt_local,
        );
        let receiver = PathReceiver::new(
            route,
            self.recv_key.subscribe(),
            traffic.clone(),
            encrypt_local,
        );
        (sender, receiver, traffic)
    }
}

fn derive_key(secret: &EphemeralSecret, peer: &PublicKey, label: &[u8]) -> Result<[u8; 16]> {
    let mut key = [0u8; 16];
    let shared = secret.diffie_hellman(peer);
    let hkdf = shared.extract::<Sha256>(None);
    hkdf.expand(label, &mut key)?;
    Ok(key)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn parse_public_key(value: &str) -> Result<PublicKey> {
    serde_json::from_str(value).map_err(|err| anyhow!("invalid peer public key: {err}"))
}
