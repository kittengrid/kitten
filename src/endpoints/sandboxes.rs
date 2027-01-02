//! Private, registration-signed operations only. The caller never gets a port,
//! WireGuard peer or an arbitrary TCP destination.
use crate::{
    KittenState,
    sandboxes::{Error, Phase},
};
use axum::{
    Json,
    extract::{FromRequest, Path, Request, State},
    http::{
        StatusCode, Version,
        header::{CACHE_CONTROL, CONNECTION, UPGRADE},
    },
    response::{IntoResponse, Response},
};
use hyper_util::rt::TokioIo;
use russh::keys::{Algorithm, PublicKey};
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;
use uuid::Uuid;

const SSH_PROTOCOL: &str = "kittengrid-ssh";

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Error::Invalid => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_sandbox_request"),
            Error::Duplicate => (StatusCode::CONFLICT, "sandbox_exists"),
            Error::Insufficient => (StatusCode::CONFLICT, "insufficient_capacity"),
            Error::NotFound => (StatusCode::NOT_FOUND, "sandbox_not_found"),
            Error::NotReady => (StatusCode::CONFLICT, "sandbox_not_ready"),
            Error::ConnectionLimit => (StatusCode::TOO_MANY_REQUESTS, "sandbox_connection_limit"),
            Error::ShuttingDown => (StatusCode::SERVICE_UNAVAILABLE, "kitten_stopping"),
        };
        (status, Json(json!({"code":code}))).into_response()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    sandbox_id: Uuid,
    cpu: u8,
    memory: u32,
}

pub async fn create(
    State(state): State<Arc<KittenState>>,
    Json(params): Json<Create>,
) -> Result<Response, Error> {
    state
        .sandboxes
        .create(params.sandbox_id, params.cpu, params.memory)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"sandbox_id":params.sandbox_id, "status":Phase::Provisioning})),
    )
        .into_response())
}

pub async fn show(
    State(state): State<Arc<KittenState>>,
    Path(id): Path<Uuid>,
) -> Result<Response, Error> {
    Ok((
        [(CACHE_CONTROL, "no-store")],
        Json(state.sandboxes.get(id)?),
    )
        .into_response())
}

pub async fn destroy(
    State(state): State<Arc<KittenState>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    state.sandboxes.destroy(id)?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum OpenSsh {
    Single { public_key: String },
    Linked { public_keys: Vec<String> },
}

impl OpenSsh {
    fn clients(self) -> Result<Vec<PublicKey>, Error> {
        let (keys, linked) = match self {
            Self::Single { public_key } => (vec![public_key], false),
            Self::Linked { public_keys } => (public_keys, true),
        };
        if !(1..=50).contains(&keys.len()) {
            return Err(Error::Invalid);
        }
        let max_bytes = if linked { 4096 } else { 1024 };
        keys.into_iter()
            .map(|key| {
                if key.len() > max_bytes || key.contains(['\n', '\r', '\0']) {
                    return Err(Error::Invalid);
                }
                let mut client = PublicKey::from_openssh(&key).map_err(|_| Error::Invalid)?;
                let allowed = match client.algorithm() {
                    Algorithm::Ed25519 => true,
                    Algorithm::Ecdsa { .. }
                    | Algorithm::Rsa { .. }
                    | Algorithm::SkEd25519
                    | Algorithm::SkEcdsaSha2NistP256 => linked,
                    _ => false,
                };
                if !allowed {
                    return Err(Error::Invalid);
                }
                client.set_comment("");
                Ok(client)
            })
            .collect()
    }
}

pub async fn ssh(
    State(state): State<Arc<KittenState>>,
    Path(id): Path<Uuid>,
    mut request: Request,
) -> Result<Response, Error> {
    let headers = request.headers();
    let upgrade = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case("upgrade"));
    if request.version() != Version::HTTP_11
        || !upgrade
        || !headers
            .get(UPGRADE)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(SSH_PROTOCOL.as_bytes()))
    {
        return Err(Error::Invalid);
    }
    let upgraded = request
        .extensions_mut()
        .remove::<hyper::upgrade::OnUpgrade>()
        .ok_or(Error::Invalid)?;
    // The entire allowlist must be inside the signed body, never an unsigned header.
    let Json(params) = Json::<OpenSsh>::from_request(request, &())
        .await
        .map_err(|_| Error::Invalid)?;
    let connection = state.sandboxes.connect(id, params.clients()?)?;
    tokio::spawn(async move {
        if let Ok(Ok(stream)) = timeout(Duration::from_secs(10), upgraded).await {
            connection.serve(TokioIo::new(stream)).await;
        }
    });
    Ok((
        StatusCode::SWITCHING_PROTOCOLS,
        [(CONNECTION, "upgrade"), (UPGRADE, SSH_PROTOCOL)],
    )
        .into_response())
}
