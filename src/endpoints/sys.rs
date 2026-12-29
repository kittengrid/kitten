use crate::KittenState;
use axum::{Json, extract::State, http::StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;

pub async fn hello() -> &'static str {
    "kitty"
}

pub async fn readyz(State(state): State<Arc<KittenState>>) -> (StatusCode, Json<bool>) {
    let ready = state.ready();
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(ready))
}

pub async fn node(State(state): State<Arc<KittenState>>) -> Json<Value> {
    let total = state.node.total();
    let allocatable = state.node.allocatable();
    let available = state.node.available();
    let identity = state.registration.get().map(|r| &r.identity);
    Json(json!({
        "kitten_id": identity.map(|i| &i.kitten_id),
        "name": identity.map(|i| &i.name),
        "scope": identity.map(|i| i.scope),
        "architecture": std::env::consts::ARCH,
        "version": env!("CARGO_PKG_VERSION"),
        "cpu": {
            "total": total.cpu,
            "allocatable": allocatable.cpu,
            "available": available.cpu,
        },
        "memory": {
            "total": total.memory,
            "allocatable": allocatable.memory,
            "available": available.memory,
        },
    }))
}
