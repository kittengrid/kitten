use crate::kittengrid_api::{self, Assignment, Registration};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use kittengrid_core::AuthConfig;
use kittenguard::{Forward, KittenGuard, Peer, SourcePolicy};
use reqwest::Url;
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::time::{self, Instant};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

struct Tunnel {
    config: Assignment,
    handle: KittenGuard,
}

impl Tunnel {
    fn matches(&self, other: &Assignment) -> bool {
        let current = &self.config;
        current.public_key == other.public_key
            && current.id == other.id
            && current.address == other.address
            && current.network == other.network
            && current.endpoint.address == other.endpoint.address
            && current.endpoint.public_key == other.endpoint.public_key
            && current.endpoint.public_url == other.endpoint.public_url
    }
}

pub struct Network {
    secrets: [StaticSecret; 2],
    public_keys: [String; 2],
    port: u16,
    forward: Forward,
    tunnels: Vec<Tunnel>,
}

impl Network {
    pub fn new(listener: SocketAddr) -> Result<Self> {
        let secrets = [StaticSecret::random(), StaticSecret::random()];
        let public_keys = secrets
            .each_ref()
            .map(|secret| STANDARD.encode(PublicKey::from(secret).as_bytes()));
        Ok(Self {
            secrets,
            public_keys,
            port: listener.port(),
            forward: Forward::new(listener.port(), &listener.ip().to_string())?,
            tunnels: Vec::new(),
        })
    }

    pub async fn refresh(
        &mut self,
        backend: &Url,
        credentials: &AuthConfig<'_>,
        registration: &Registration,
        available: &AtomicBool,
    ) -> Result<()> {
        let assignments = {
            let fetch = kittengrid_api::peers(
                backend,
                credentials,
                registration,
                self.port,
                &self.public_keys,
            );
            tokio::pin!(fetch);
            // HTTP retries can outlast a tunnel. Keep readiness accurate while
            // the request is in flight without starting overlapping refreshes.
            loop {
                tokio::select! {
                    result = &mut fetch => break result?,
                    _ = time::sleep(Duration::from_secs(1)), if !self.tunnels.is_empty() => {
                        prune(&mut self.tunnels, available);
                    }
                }
            }
        };
        self.apply(assignments).await?;
        available.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn apply(&mut self, assignments: Vec<Assignment>) -> Result<()> {
        validate(&assignments, &self.public_keys)?;
        // Stage every change before retiring old handles. A failed response or
        // device setup must not tear down the other working path.
        let mut additions = Vec::new();
        let mut keep = Vec::new();
        for config in assignments {
            if self
                .tunnels
                .iter()
                .any(|t| t.matches(&config) && !t.handle.is_finished())
            {
                keep.push(config.public_key);
                continue;
            }
            let index = self
                .public_keys
                .iter()
                .position(|key| key == &config.public_key)
                .context("Peer does not match a local WireGuard key")?;
            let mut peer = Peer {
                address: config.address,
                network: config.network.clone(),
                public_key: config.public_key.clone(),
                private_key: STANDARD.encode(self.secrets[index].as_bytes()),
            };
            let result = KittenGuard::with_policy(
                &peer,
                &config.endpoint,
                vec![self.forward.clone()],
                SourcePolicy::GatewayOnly,
            )
            .await;
            peer.private_key.zeroize();
            let handle = result.context("Cannot start userspace WireGuard tunnel")?;
            log::info!("Initialized WireGuard tunnel at {}", peer.address);
            additions.push(Tunnel { config, handle });
        }
        self.tunnels.retain(|t| keep.contains(&t.config.public_key));
        self.tunnels.extend(additions);
        Ok(())
    }

    // A live task is not evidence that the peer still exists in Consul. Check
    // periodically even when all local tasks are running. Never replay a backlog.
    pub async fn monitor(
        mut self,
        backend: &Url,
        credentials: &AuthConfig<'_>,
        registration: &Registration,
        available: &AtomicBool,
    ) {
        loop {
            let deadline = Instant::now() + REFRESH_INTERVAL;
            while Instant::now() < deadline {
                time::sleep(Duration::from_secs(1)).await;
                if prune(&mut self.tunnels, available) {
                    break;
                }
            }
            if let Err(error) = self
                .refresh(backend, credentials, registration, available)
                .await
            {
                if error.is::<kittengrid_api::Replaced>() {
                    return;
                }
                log::warn!("Cannot refresh WireGuard peers: {error}");
            }
        }
    }
}

fn prune(tunnels: &mut Vec<Tunnel>, available: &AtomicBool) -> bool {
    let previous = tunnels.len();
    tunnels.retain(|t| !t.handle.is_finished());
    if previous == tunnels.len() {
        return false;
    }
    available.store(!tunnels.is_empty(), Ordering::Relaxed);
    log::warn!("WireGuard tunnel stopped; refreshing peers");
    true
}

fn validate(assignments: &[Assignment], public_keys: &[String]) -> Result<()> {
    ensure!(
        (1..=public_keys.len()).contains(&assignments.len()),
        "Expected one or two WireGuard peers"
    );
    for (i, peer) in assignments.iter().enumerate() {
        ensure!(
            public_keys.contains(&peer.public_key),
            "Peer does not match a local WireGuard key"
        );
        ensure!(
            !assignments[..i]
                .iter()
                .any(|other| other.network == peer.network || other.public_key == peer.public_key),
            "Duplicate WireGuard network or peer key"
        );
        let gateway = &peer.endpoint;
        ensure!(
            peer.network == gateway.network,
            "WireGuard gateway network mismatch"
        );
        let endpoint: SocketAddr = gateway
            .public_url
            .parse()
            .context("Invalid WireGuard gateway endpoint")?;
        ensure!(
            endpoint.port() != 0
                && !endpoint.ip().is_unspecified()
                && !endpoint.ip().is_multicast(),
            "Invalid WireGuard gateway endpoint"
        );
        ensure!(
            STANDARD
                .decode(&gateway.public_key)
                .is_ok_and(|bytes| bytes.len() == 32 && bytes != [0; 32])
                && !public_keys.contains(&gateway.public_key),
            "Invalid WireGuard gateway key"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assignment(network: &Network, index: usize, gateway: &tokio::net::UdpSocket) -> Assignment {
        let subnet = format!("10.{}.0", 121 + index);
        let cidr = format!("{subnet}.0/16");
        Assignment {
            id: Some(format!("allocation-{index}")),
            address: format!("{subnet}.2").parse().unwrap(),
            network: cidr.clone(),
            public_key: network.public_keys[index].clone(),
            endpoint: kittenguard::Endpoint {
                address: format!("{subnet}.1").parse().unwrap(),
                network: cidr,
                public_url: gateway.local_addr().unwrap().to_string(),
                public_key: STANDARD.encode(PublicKey::from(&StaticSecret::random()).as_bytes()),
            },
        }
    }

    #[tokio::test]
    async fn reconciles_by_key_and_rebuilds_only_changed_allocations() {
        let mut network = Network::new("127.0.0.1:8080".parse().unwrap()).unwrap();
        let a = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut first = assignment(&network, 0, &a);
        let mut second = assignment(&network, 1, &b);
        network
            .apply(vec![first.clone(), second.clone()])
            .await
            .unwrap();
        // Unchanged handles stay in their original slots even on reordered replies.
        network
            .apply(vec![second.clone(), first.clone()])
            .await
            .unwrap();
        assert!(network.tunnels[0].matches(&first));
        first.id = Some("new-allocation-same-ip".into());
        network
            .apply(vec![first.clone(), second.clone()])
            .await
            .unwrap();
        assert!(network.tunnels[0].matches(&second));
        assert!(network.tunnels[1].matches(&first));
        second.endpoint.public_url = a.local_addr().unwrap().to_string();
        network
            .apply(vec![second.clone(), first.clone()])
            .await
            .unwrap();
        assert!(network.tunnels[0].matches(&first));
        assert!(network.tunnels[1].matches(&second));

        let mut invalid = first.clone();
        invalid.endpoint.address = first.address;
        assert!(network.apply(vec![invalid]).await.is_err());
        assert!(network.tunnels[0].matches(&first));
        assert!(network.tunnels[1].matches(&second));
        network.apply(vec![second.clone()]).await.unwrap();
        assert_eq!(network.tunnels.len(), 1);
        assert!(network.tunnels[0].matches(&second));
    }
}
