pub mod config;
mod endpoints;
mod identity;
mod kitten;
mod kittengrid_api;
mod network;
pub mod node;
pub mod runtime;
mod sandboxes;
#[cfg(test)]
mod system_tests;

use axum::{
    Router,
    http::StatusCode,
    middleware,
    routing::{get, post},
};
use endpoints::{sandboxes as api, sys};
pub use kitten::{KittenState, run};
use kittengrid_core::management::authenticate;
use std::sync::Arc;
use tower_http::trace::TraceLayer;

pub fn router(state: Arc<KittenState>) -> Router {
    // Mount privileged operations on this router, never on the probe routes.
    let management = Router::new()
        .route("/sys/verify", post(|| async { StatusCode::NO_CONTENT }))
        .route("/api/sandboxes", post(api::create))
        .route("/api/sandboxes/{id}", get(api::show).delete(api::destroy))
        .route("/api/sandboxes/{id}/ssh", post(api::ssh))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            authenticate::<KittenState>,
        ));
    Router::new()
        .merge(management)
        .route("/sys/hello", get(sys::hello))
        .route("/sys/readyz", get(sys::readyz))
        .route("/sys/node", get(sys::node))
        .with_state(state)
        .layer(TraceLayer::new_for_http())
}
