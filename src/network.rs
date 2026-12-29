use crate::kittengrid_api::{self, Assignment, Registration};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use kittenguard::{Forward, KittenGuard, Peer, SourcePolicy};
use reqwest::Url;
use std::{net::SocketAddr, time::Duration};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

pub async fn start(
    backend: &Url,
    bearer: &str,
    registration: &Registration,
    listener: SocketAddr,
) -> Result<Vec<KittenGuard>> {
    let secrets = [StaticSecret::random(), StaticSecret::random()];
    let public_keys = secrets
        .each_ref()
        .map(|secret| STANDARD.encode(PublicKey::from(secret).as_bytes()));
    let assignments =
        kittengrid_api::peers(backend, bearer, registration, listener.port(), &public_keys).await?;
    validate(&assignments, &public_keys)?;

    // Only the address actually bound by this process is a forward target.
    // Rails may return just one network, or reorder the two assignments.
    let forward = Forward::new(listener.port(), &listener.ip().to_string())?;
    let mut tunnels = Vec::new();
    for assignment in assignments {
        let index = public_keys
            .iter()
            .position(|key| *key == assignment.public_key)
            .context("Peer does not match a local WireGuard key")?;
        let mut peer = Peer {
            address: assignment.address,
            network: assignment.network,
            public_key: assignment.public_key,
            private_key: STANDARD.encode(secrets[index].as_bytes()),
        };
        let result = KittenGuard::with_policy(
            &peer,
            &assignment.endpoint,
            vec![forward.clone()],
            SourcePolicy::GatewayOnly,
        )
        .await;
        peer.private_key.zeroize();
        tunnels.push(result.context("Cannot start userspace WireGuard tunnel")?);
        log::info!("Initialized WireGuard tunnel at {}", peer.address);
    }
    Ok(tunnels)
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

// A live task is not evidence of a successful handshake. Rails independently
// probes /sys/hello over each tunnel and chooses a healthy path.
pub async fn monitor(mut tunnels: Vec<KittenGuard>) -> Result<()> {
    loop {
        let previous = tunnels.len();
        tunnels.retain(|tunnel| !tunnel.is_finished());
        ensure!(!tunnels.is_empty(), "All WireGuard tunnels stopped");
        if tunnels.len() < previous {
            log::warn!("A WireGuard tunnel stopped; continuing with the remaining tunnel");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
