use crate::identity::Identity;
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

// Never serialize the registration UUID into local identity or /sys/node.
#[derive(Deserialize)]
pub struct Registration {
    #[serde(flatten)]
    pub identity: Identity,
    pub registration_id: Uuid,
}

#[derive(Serialize)]
struct RegisterRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    kitten_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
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
    let response = Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()?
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
    ensure!(
        !registration.registration_id.is_nil(),
        "Empty registration UUID"
    );
    if let Some(saved) = saved {
        ensure!(
            saved.kitten_id == registration.identity.kitten_id
                && saved.scope == registration.identity.scope,
            "Registration does not match saved kitten identity"
        );
    }
    Ok(registration)
}
