//! Mutual challenge-response authentication for WebSocket links.
//!
//! Both peers send a fresh nonce, then prove knowledge of the shared token by
//! MACing a transcript of the protocol version, their role, and both node IDs
//! and nonces. Binding the node IDs keeps a peer from claiming another node's
//! identity; the role byte keeps a proof from being reflected back.

use anyhow::{Context, Result, bail};
use futures::{SinkExt, StreamExt};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use crate::mesh::packet::NodeId;

const AUTH_VERSION: u8 = 1;
const NONCE_LEN: usize = 32;
const TAG_LEN: usize = 32;
const CONTEXT: &[u8] = b"cryonet-auth";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Client,
    Server,
}

impl Role {
    fn byte(self) -> u8 {
        match self {
            Role::Client => 1,
            Role::Server => 2,
        }
    }

    fn peer(self) -> Role {
        match self {
            Role::Client => Role::Server,
            Role::Server => Role::Client,
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Role::Client => "client",
            Role::Server => "server",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Hello {
    version: u8,
    node_id: NodeId,
    nonce: [u8; NONCE_LEN],
    require_auth: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Proof {
    tag: [u8; TAG_LEN],
}

struct Transcript<'a> {
    client_id: NodeId,
    client_nonce: &'a [u8; NONCE_LEN],
    server_id: NodeId,
    server_nonce: &'a [u8; NONCE_LEN],
}

fn mac(token: &str, role: Role, transcript: &Transcript<'_>) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(CONTEXT);
    mac.update(&[AUTH_VERSION, role.byte()]);
    mac.update(&transcript.client_id.to_be_bytes());
    mac.update(transcript.client_nonce);
    mac.update(&transcript.server_id.to_be_bytes());
    mac.update(transcript.server_nonce);
    mac
}

fn tag(token: &str, role: Role, transcript: &Transcript<'_>) -> [u8; TAG_LEN] {
    let tag = mac(token, role, transcript).finalize().into_bytes();
    let mut bytes = [0; TAG_LEN];
    bytes.copy_from_slice(&tag);
    bytes
}

fn verify_tag(
    token: &str,
    role: Role,
    transcript: &Transcript<'_>,
    tag: &[u8],
) -> Result<(), hmac::digest::MacError> {
    mac(token, role, transcript).verify_slice(tag)
}

async fn send<T, M>(ws: &mut WebSocketStream<T>, message: &M) -> Result<()>
where
    T: AsyncRead + AsyncWrite + Unpin,
    M: Serialize,
{
    ws.send(Message::Binary(serde_json::to_vec(message)?.into()))
        .await?;
    Ok(())
}

async fn recv<T, M>(ws: &mut WebSocketStream<T>, peer: &str) -> Result<M>
where
    T: AsyncRead + AsyncWrite + Unpin,
    M: for<'de> Deserialize<'de>,
{
    match ws.next().await {
        Some(Ok(Message::Binary(bytes))) => serde_json::from_slice(&bytes)
            .with_context(|| format!("malformed authentication message from {peer}")),
        Some(Ok(Message::Close(_))) | None => {
            bail!("{peer} closed the connection during authentication")
        }
        Some(Ok(_)) => bail!("{peer} sent an unexpected message during authentication"),
        Some(Err(err)) => Err(err.into()),
    }
}

pub(crate) async fn authenticate<T>(
    ws: &mut WebSocketStream<T>,
    id: NodeId,
    role: Role,
    token: Option<&str>,
    peer: &str,
) -> Result<NodeId>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let nonce: [u8; NONCE_LEN] = rand::random();
    send(
        ws,
        &Hello {
            version: AUTH_VERSION,
            node_id: id,
            nonce,
            require_auth: token.is_some(),
        },
    )
    .await?;
    let hello: Hello = recv(ws, peer).await?;
    if hello.version != AUTH_VERSION {
        bail!(
            "{peer} speaks authentication protocol version {}, expected {AUTH_VERSION}",
            hello.version
        );
    }
    match (token, hello.require_auth) {
        (Some(_), false) => bail!(
            "{peer} does not authenticate itself, but an authentication token is configured locally"
        ),
        (None, true) => bail!("{peer} requires authentication, but no token is configured locally"),
        _ => {}
    }
    let Some(token) = token else {
        return Ok(hello.node_id);
    };

    let transcript = match role {
        Role::Client => Transcript {
            client_id: id,
            client_nonce: &nonce,
            server_id: hello.node_id,
            server_nonce: &hello.nonce,
        },
        Role::Server => Transcript {
            client_id: hello.node_id,
            client_nonce: &hello.nonce,
            server_id: id,
            server_nonce: &nonce,
        },
    };
    send(
        ws,
        &Proof {
            tag: tag(token, role, &transcript),
        },
    )
    .await?;
    let proof: Proof = recv(ws, peer).await?;
    verify_tag(token, role.peer(), &transcript, &proof.tag).map_err(|_| {
        anyhow::anyhow!(
            "{peer} failed to prove knowledge of the authentication token as {}",
            role.peer().describe()
        )
    })?;
    Ok(hello.node_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "correct horse battery staple";

    fn transcript<'a>(
        client_nonce: &'a [u8; NONCE_LEN],
        server_nonce: &'a [u8; NONCE_LEN],
    ) -> Transcript<'a> {
        Transcript {
            client_id: 0x11,
            client_nonce,
            server_id: 0x22,
            server_nonce,
        }
    }

    #[test]
    fn tags_are_deterministic_and_role_separated() {
        let client_nonce = [1; NONCE_LEN];
        let server_nonce = [2; NONCE_LEN];
        let transcript = transcript(&client_nonce, &server_nonce);
        assert_eq!(
            tag(TOKEN, Role::Client, &transcript),
            tag(TOKEN, Role::Client, &transcript)
        );
        assert_ne!(
            tag(TOKEN, Role::Client, &transcript),
            tag(TOKEN, Role::Server, &transcript)
        );
    }

    #[test]
    fn tags_bind_every_transcript_field() {
        let client_nonce = [1; NONCE_LEN];
        let server_nonce = [2; NONCE_LEN];
        let base = tag(
            TOKEN,
            Role::Client,
            &transcript(&client_nonce, &server_nonce),
        );

        let other_client_nonce = [3; NONCE_LEN];
        assert_ne!(
            base,
            tag(
                TOKEN,
                Role::Client,
                &transcript(&other_client_nonce, &server_nonce)
            )
        );
        let other_server_nonce = [4; NONCE_LEN];
        assert_ne!(
            base,
            tag(
                TOKEN,
                Role::Client,
                &transcript(&client_nonce, &other_server_nonce)
            )
        );

        let mut other_id = transcript(&client_nonce, &server_nonce);
        other_id.client_id = 0x33;
        assert_ne!(base, tag(TOKEN, Role::Client, &other_id));
        other_id.client_id = 0x11;
        other_id.server_id = 0x44;
        assert_ne!(base, tag(TOKEN, Role::Client, &other_id));

        assert_ne!(
            base,
            tag(
                "another token",
                Role::Client,
                &transcript(&client_nonce, &server_nonce)
            )
        );
    }

    #[test]
    fn verification_accepts_only_the_matching_proof() {
        let client_nonce = [1; NONCE_LEN];
        let server_nonce = [2; NONCE_LEN];
        let transcript = transcript(&client_nonce, &server_nonce);
        let proof = tag(TOKEN, Role::Server, &transcript);

        assert!(verify_tag(TOKEN, Role::Server, &transcript, &proof).is_ok());
        assert!(verify_tag("wrong token", Role::Server, &transcript, &proof).is_err());
        assert!(verify_tag(TOKEN, Role::Client, &transcript, &proof).is_err());
        assert!(verify_tag(TOKEN, Role::Server, &transcript, &proof[..31]).is_err());
    }

    async fn handshake(
        client_token: Option<&str>,
        server_token: Option<&str>,
    ) -> (Result<NodeId>, Result<NodeId>) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client, server) = tokio::join!(
            tokio_tungstenite::client_async("ws://test/", client_io),
            tokio_tungstenite::accept_async(server_io),
        );
        let mut client = client.unwrap().0;
        let mut server = server.unwrap();
        tokio::join!(
            authenticate(&mut client, 0x11, Role::Client, client_token, "server"),
            authenticate(&mut server, 0x22, Role::Server, server_token, "client"),
        )
    }

    #[tokio::test]
    async fn mutually_authenticates_and_exchanges_node_ids() {
        let (client, server) = handshake(Some(TOKEN), Some(TOKEN)).await;
        assert_eq!(client.unwrap(), 0x22);
        assert_eq!(server.unwrap(), 0x11);
    }

    #[tokio::test]
    async fn unauthenticated_peers_still_exchange_node_ids() {
        let (client, server) = handshake(None, None).await;
        assert_eq!(client.unwrap(), 0x22);
        assert_eq!(server.unwrap(), 0x11);
    }

    #[tokio::test]
    async fn mismatched_tokens_are_rejected_by_both_sides() {
        let (client, server) = handshake(Some(TOKEN), Some("wrong token")).await;
        assert!(client.is_err());
        assert!(server.is_err());
    }

    #[tokio::test]
    async fn authentication_mismatch_is_rejected_by_both_sides() {
        let (client, server) = handshake(Some(TOKEN), None).await;
        assert!(client.is_err());
        assert!(server.is_err());
    }
}
