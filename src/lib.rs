pub mod config;
mod endpoints;
mod identity;
mod kitten;
mod kittengrid_api;
mod network;
pub mod node;
#[cfg(test)]
mod system_tests;

use axum::{Router, routing::get};
use endpoints::sys;
pub use kitten::{KittenState, run};
use std::sync::Arc;
use tower_http::trace::TraceLayer;

pub fn router(state: Arc<KittenState>) -> Router {
    Router::new()
        .route("/sys/hello", get(sys::hello))
        .route("/sys/readyz", get(sys::readyz))
        .route("/sys/node", get(sys::node))
        .with_state(state)
        .layer(TraceLayer::new_for_http())
}
