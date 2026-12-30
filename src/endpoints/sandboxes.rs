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
#[serde(deny_unknown_fields)]
struct OpenSsh {
    public_key: String,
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
    // The key must be inside the signed body, never in an unsigned header.
    let Json(params) = Json::<OpenSsh>::from_request(request, &())
        .await
        .map_err(|_| Error::Invalid)?;
    if params.public_key.len() > 1024 || params.public_key.contains(['\n', '\r', '\0']) {
        return Err(Error::Invalid);
    }
    let mut client = PublicKey::from_openssh(&params.public_key).map_err(|_| Error::Invalid)?;
    if client.algorithm() != Algorithm::Ed25519 {
        return Err(Error::Invalid);
    }
    client.set_comment("");
    let connection = state.sandboxes.connect(id, client)?;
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
