mod batch;
mod candidate;
mod config;
mod iface;
mod mux;
mod stun;

pub(crate) use candidate::Candidate;
pub use candidate::RemoteCandidate;
pub use config::{StunServer, TransportConfig};
pub use mux::{ProbePair, ProbeRegistration, RouteHandle, Transport};

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use bytecodec::EncodeExt;
    use bytes::Bytes;
    use stun_codec::{
        Message, MessageClass, MessageEncoder, TransactionId,
        rfc5389::{Attribute, attributes::XorMappedAddress, methods::BINDING},
    };

    use super::*;

    fn config() -> TransportConfig {
        TransportConfig {
            include_loopback: true,
            ..Default::default()
        }
    }

    fn pair(from: &Transport, to: &Transport) -> ProbePair {
        let local = &from.candidates()[0];
        let remote = &to.candidates()[0];
        ProbePair {
            local: local.to_sdp(),
            remote: remote.to_sdp(),
            score: local.priority as u64 + remote.priority as u64,
            local_id: local.id,
            remote_addr: remote.address,
            local_mapped: None,
            remote_observed: None,
        }
    }

    #[tokio::test]
    async fn routes_deliver_batches() {
        let a = Transport::gather(config()).await.unwrap();
        let b = Transport::gather(config()).await.unwrap();
        let a_local = &a.candidates()[0];
        let b_local = &b.candidates()[0];
        let a_route = a.open_route(a_local.id, b_local.address).await.unwrap();
        let b_route = b.open_route(b_local.id, a_local.address).await.unwrap();
        a_route
            .send_batch(&[Bytes::from_static(b"hello")])
            .await
            .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), b_route.recv_batch())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, vec![Bytes::from_static(b"hello")]);
    }

    #[tokio::test]
    async fn authenticated_probes_round_trip() {
        let a = Transport::gather(config()).await.unwrap();
        let b = Transport::gather(config()).await.unwrap();
        let pairs_a = vec![pair(&a, &b)];
        let pairs_b = vec![pair(&b, &a)];
        let (_updates_tx_a, updates_rx_a) = tokio::sync::mpsc::channel(1);
        let (_updates_tx_b, updates_rx_b) = tokio::sync::mpsc::channel(1);
        let mut a_probe = a
            .register_probe("probe".to_owned(), "secret".to_owned())
            .await;
        let b_probe = b
            .register_probe("probe".to_owned(), "secret".to_owned())
            .await;
        let opener = tokio::spawn(async move {
            b_probe
                .open(
                    pairs_b,
                    updates_rx_b,
                    Duration::from_millis(500),
                    Duration::from_millis(100),
                )
                .await
                .unwrap();
        });
        let successes = a_probe
            .probe(
                pairs_a,
                updates_rx_a,
                Duration::from_millis(500),
                Duration::from_millis(100),
            )
            .await
            .unwrap();
        opener.await.unwrap();
        assert!(!successes.is_empty());
    }

    #[tokio::test]
    async fn stun_candidate_is_streamed_after_gather() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let Ok((len, from)) = server.recv_from(&mut buf).await else {
                    break;
                };
                if len < 20 {
                    continue;
                }
                let mut txid = [0u8; 12];
                txid.copy_from_slice(&buf[8..20]);
                let mapped: SocketAddr = "127.0.0.2:1000".parse().unwrap();
                let mut response = Message::<Attribute>::new(
                    MessageClass::SuccessResponse,
                    BINDING,
                    TransactionId::new(txid),
                );
                response.add_attribute(Attribute::from(XorMappedAddress::new(mapped)));
                let Ok(response) = MessageEncoder::new().encode_into_bytes(response) else {
                    continue;
                };
                let _ = server.send_to(&response, from).await;
            }
        });

        let transport = Transport::gather(TransportConfig {
            include_loopback: true,
            stun_servers: vec![StunServer {
                host: "127.0.0.1".to_owned(),
                port,
            }],
            ..Default::default()
        })
        .await
        .unwrap();
        let mut updates = transport.take_candidate_updates().unwrap();
        let candidate = tokio::time::timeout(Duration::from_secs(2), updates.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(candidate.address, "127.0.0.2:1000".parse().unwrap());
        assert!(
            transport
                .candidates()
                .iter()
                .any(|candidate| candidate.address == "127.0.0.2:1000".parse().unwrap())
        );
        task.abort();
    }

    #[tokio::test]
    async fn candidate_filter_applies_to_remote_addresses() {
        let transport = Transport::gather(TransportConfig {
            include_loopback: true,
            candidate_filter_prefixes: vec!["10.0.0.0/8".parse().unwrap()],
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(!transport.allows_candidate("10.1.2.3:5000".parse().unwrap()));
        assert!(transport.allows_candidate("192.0.2.1:5000".parse().unwrap()));
    }
}
