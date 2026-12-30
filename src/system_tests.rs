use crate::{
    KittenState,
    node::{Node, Resources},
    router,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

async fn get(app: &Router, path: &str, status: StatusCode) -> Value {
    let request = Request::get(path).body(Body::empty()).unwrap();
    let result = app.clone().oneshot(request).await.unwrap();
    assert_eq!(result.status(), status);
    serde_json::from_slice(&to_bytes(result.into_body(), 4096).await.unwrap()).unwrap()
}

#[tokio::test]
async fn reservations_change_node_and_readiness_on_the_same_router() {
    let node = Node::new(
        Resources {
            cpu: 8,
            memory: 4096,
        },
        Some(4),
        Some(2048),
    )
    .unwrap();
    let state = Arc::new(KittenState::new(node));
    let app = router(state.clone());
    assert_eq!(
        get(&app, "/sys/readyz", StatusCode::SERVICE_UNAVAILABLE).await,
        false
    );
    state.registration.get_or_init(|| {
        serde_json::from_value(json!({
            "kitten_id":"abcd1234abcd", "name":"local", "scope":"personal",
            "registration_id":"b594f29a-1a44-4bf1-9ac9-f3e0bb534372",
            "management_public_key":"6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw="
        }))
        .unwrap()
    });
    assert_eq!(
        get(&app, "/sys/readyz", StatusCode::SERVICE_UNAVAILABLE).await,
        false
    );
    state
        .tunnels_available
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(get(&app, "/sys/readyz", StatusCode::OK).await, true);

    let id = Uuid::from_u128(5);
    for request in [
        Resources {
            cpu: 4,
            memory: 512,
        },
        Resources {
            cpu: 1,
            memory: 2048,
        },
    ] {
        state.node.reserve(id, request).unwrap();
        let body = get(&app, "/sys/node", StatusCode::OK).await;
        assert_eq!(
            body["cpu"],
            json!({"total":8, "allocatable":4, "available":4-request.cpu})
        );
        assert_eq!(
            body["memory"],
            json!({"total":4096, "allocatable":2048, "available":2048-request.memory})
        );
        assert_eq!(
            get(&app, "/sys/readyz", StatusCode::SERVICE_UNAVAILABLE).await,
            false
        );
        state.node.release(id);
        assert_eq!(get(&app, "/sys/readyz", StatusCode::OK).await, true);
    }
}
