mod batch;
mod candidate;
mod config;
mod iface;
mod mux;
mod stun;

pub use candidate::RemoteCandidate;
pub use config::{StunServer, TransportConfig};
pub use mux::{ProbePair, ProbeRegistration, RouteHandle, Transport};

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;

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
        let mut a_probe = a
            .register_probe("probe".to_owned(), "secret".to_owned())
            .await;
        let b_probe = b
            .register_probe("probe".to_owned(), "secret".to_owned())
            .await;
        let opener = tokio::spawn(async move {
            b_probe
                .open(
                    &pairs_b,
                    Duration::from_millis(500),
                    Duration::from_millis(100),
                )
                .await
                .unwrap();
        });
        let successes = a_probe
            .probe(
                &pairs_a,
                Duration::from_millis(500),
                Duration::from_millis(100),
            )
            .await
            .unwrap();
        opener.await.unwrap();
        assert!(!successes.is_empty());
    }
}
