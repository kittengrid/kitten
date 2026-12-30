use crate::identity::Identity;
use anyhow::{Context, Result, bail, ensure};
use kittengrid_core::{
    AuthConfig,
    management::{InvalidRegistration, Recipient, Verifier},
};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::{net::Ipv4Addr, time::Duration};
use uuid::Uuid;

// Neither the verification key nor registration UUID belongs in the identity file or /sys/node.
#[derive(Deserialize)]
#[serde(try_from = "RegistrationResponse")]
pub struct Registration {
    pub identity: Identity,
    pub management: Verifier,
}

#[derive(Deserialize)]
struct RegistrationResponse {
    #[serde(flatten)]
    identity: Identity,
    registration_id: Uuid,
    management_public_key: String,
}

impl TryFrom<RegistrationResponse> for Registration {
    type Error = InvalidRegistration;

    fn try_from(response: RegistrationResponse) -> Result<Self, Self::Error> {
        let management = Verifier::new(
            Recipient::Kitten,
            &response.identity.kitten_id,
            response.registration_id,
            &response.management_public_key,
        )?;
        Ok(Self {
            identity: response.identity,
            management,
        })
    }
}

#[derive(Serialize)]
struct RegisterRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    kitten_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
}

pub fn client() -> Result<Client> {
    Ok(Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()?)
}

pub async fn register(
    backend: &Url,
    bearer: &str,
    saved: Option<&Identity>,
    name: Option<&str>,
) -> Result<Registration> {
    let request = RegisterRequest {
        kitten_id: saved.map(|id| id.kitten_id.as_str()),
        name,
    };
    // An initial unnamed POST is not idempotent. Do not retry or follow redirects.
    let response = client()?
        .post(backend.join("api/v1/kittens/register")?)
        .bearer_auth(bearer)
        .json(&request)
        .send()
        .await
        .context("Kitten registration request failed")?;

    let status = response.status();
    if status != StatusCode::CREATED {
        let reason = match status {
            StatusCode::BAD_REQUEST => "invalid registration parameters",
            StatusCode::UNAUTHORIZED => "check the API key or run `kitten login`",
            StatusCode::FORBIDDEN => "access denied or account suspended",
            StatusCode::NOT_FOUND if saved.is_some() => {
                "saved kitten not found or inaccessible; check ownership and backend"
            }
            StatusCode::NOT_FOUND => "registration endpoint not found",
            StatusCode::CONFLICT if saved.is_some() => "name does not match the saved kitten",
            StatusCode::CONFLICT => {
                "name already taken; use the original identity file or another name"
            }
            StatusCode::UNPROCESSABLE_ENTITY => "invalid kitten name",
            _ if status.is_server_error() => "backend unavailable",
            _ => "unexpected response",
        };
        bail!("Registration failed (HTTP {status}): {reason}");
    }

    let registration: Registration = response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Invalid registration response"))?;
    registration.identity.validate()?;
    if let Some(saved) = saved {
        ensure!(
            saved.kitten_id == registration.identity.kitten_id
                && saved.scope == registration.identity.scope,
            "Registration does not match saved kitten identity"
        );
    }
    Ok(registration)
}

#[derive(Serialize)]
struct HeartbeatRequest<'a> {
    kitten_id: &'a str,
    registration_id: Uuid,
}

#[derive(Deserialize)]
struct Conflict {
    code: String,
}

#[derive(Debug, thiserror::Error)]
#[error("Kitten replaced by a newer registration")]
pub struct Replaced;

pub(crate) async fn replaced(response: reqwest::Response) -> bool {
    response
        .json::<Conflict>()
        .await
        .is_ok_and(|error| error.code == "kitten_replaced")
}

pub enum Heartbeat {
    Accepted,
    Replaced,
}

pub async fn heartbeat(
    client: &Client,
    backend: &Url,
    credentials: &AuthConfig<'_>,
    registration: &Registration,
) -> Result<Heartbeat> {
    // Resolve each time: the shared provider refreshes expiring OAuth tokens
    // and saves the rotated session before returning the new access token.
    let bearer = credentials.bearer().await?;
    ensure!(
        !bearer.is_empty(),
        "Missing credentials; run `kitten login` or supply an API key"
    );
    let response = client
        .post(backend.join("api/v1/kittens/heartbeat")?)
        .timeout(Duration::from_secs(10))
        .bearer_auth(bearer)
        .json(&HeartbeatRequest {
            kitten_id: &registration.identity.kitten_id,
            registration_id: registration.management.registration_id(),
        })
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Cannot reach the heartbeat endpoint"))?;

    let status = response.status();
    match status {
        StatusCode::NO_CONTENT => Ok(Heartbeat::Accepted),
        StatusCode::CONFLICT if replaced(response).await => Ok(Heartbeat::Replaced),
        StatusCode::UNAUTHORIZED => bail!("HTTP {status}; check the API key or run `kitten login`"),
        _ => bail!("Unexpected heartbeat response (HTTP {status})"),
    }
}

#[derive(Serialize)]
struct PeerRequest<'a> {
    kitten_id: &'a str,
    registration_id: Uuid,
    bind_port: u16,
    public_keys: &'a [String],
}

// The backend supplies routing information only. Never deserialize a local
// WireGuard private key from the registration response.
#[derive(Clone, Deserialize)]
pub struct Assignment {
    // Older backends omit the catalog incarnation. A new node can reuse an IP.
    pub id: Option<String>,
    pub address: Ipv4Addr,
    pub network: String,
    pub public_key: String,
    pub endpoint: kittenguard::Endpoint,
}

#[derive(Deserialize)]
struct PeerResponse {
    peers: Vec<Assignment>,
}

pub async fn peers(
    backend: &Url,
    credentials: &AuthConfig<'_>,
    registration: &Registration,
    bind_port: u16,
    public_keys: &[String],
) -> Result<Vec<Assignment>> {
    let client = client()?;
    let url = backend.join("api/v1/kittens/peers")?;
    let request = PeerRequest {
        kitten_id: &registration.identity.kitten_id,
        registration_id: registration.management.registration_id(),
        bind_port,
        public_keys,
    };
    // Unlike initial registration, replaying this exact payload is idempotent.
    // Keep retries bounded and never register again on a stale runtime ID.
    let mut backoff = [1, 2].into_iter();
    let (status, body) = loop {
        let bearer = credentials.bearer().await?;
        ensure!(
            !bearer.is_empty(),
            "Missing credentials; run `kitten login` or supply an API key"
        );
        let result = async {
            let response = client
                .post(url.clone())
                .bearer_auth(bearer)
                .json(&request)
                .send()
                .await?;
            let status = response.status();
            let body = match status {
                StatusCode::CREATED => response.bytes().await?,
                StatusCode::CONFLICT if replaced(response).await => return Ok(None),
                _ => Default::default(),
            };
            Ok::<_, reqwest::Error>(Some((status, body)))
        }
        .await;
        let transient = match &result {
            Ok(response) => response
                .as_ref()
                .is_some_and(|(status, _)| status.is_server_error()),
            Err(error) => error.is_timeout() || error.is_request() || error.is_body(),
        };
        if transient && let Some(delay) = backoff.next() {
            log::warn!("Peer registration unavailable; retrying with the same keys");
            tokio::time::sleep(Duration::from_secs(delay)).await;
            continue;
        }
        break result
            .context("Kitten peer registration request failed")?
            .context(Replaced)?;
    };
    if status != StatusCode::CREATED {
        let reason = match status {
            StatusCode::BAD_REQUEST => "invalid peer registration parameters",
            StatusCode::UNAUTHORIZED => "check the API key or run `kitten login`",
            StatusCode::FORBIDDEN => "access denied or account suspended",
            StatusCode::NOT_FOUND => "kitten or peer registration endpoint not found",
            StatusCode::CONFLICT => "registration replaced or peer configuration conflict",
            _ if status.is_server_error() => "backend or WireGuard gateways unavailable",
            _ => "unexpected response",
        };
        bail!("Peer registration failed (HTTP {status}): {reason}");
    }
    let response: PeerResponse = serde_json::from_slice(&body)
        .map_err(|_| anyhow::anyhow!("Invalid peer registration response"))?;
    Ok(response.peers)
}
