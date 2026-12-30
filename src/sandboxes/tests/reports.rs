use super::*;
use crate::kittengrid_api::{self, Registration};
use axum::{
    Json, Router,
    http::{HeaderMap, Method, StatusCode, Uri},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::SigningKey;
use kittengrid_core::AuthConfig;
use serde_json::{Value, json};
use std::path::Path;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
};

const KITTEN: &str = "7ia79uwdfc4j";
const SESSION: &str = "5c7bbfe8-a6b1-4f48-aeb8-72d25dcc2399";
const COLLECTION: &str = "/api/v1/kittens/sandboxes";

struct Report {
    method: Method,
    uri: Uri,
    body: Value,
    reply: oneshot::Sender<(StatusCode, Json<Value>)>,
}

impl Report {
    fn acknowledge(self) {
        self.reply
            .send((StatusCode::NO_CONTENT, Json(Value::Null)))
            .unwrap();
    }
}

#[tokio::test]
async fn reports_transitions_recovers_from_a_lost_event_and_stops_only_on_replacement() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let app = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer test-key");
            assert_eq!(body["kitten_id"], KITTEN);
            assert_eq!(body["registration_id"], SESSION);
            let (reply, response) = oneshot::channel();
            tx.send(Report {
                method,
                uri,
                body,
                reply,
            })
            .unwrap();
            response.await.unwrap()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let credentials = AuthConfig {
        api_url: &origin,
        api_key: "test-key",
        auth_file: Path::new(""),
        client_id: "kittengrid-kitten",
        display_name: "Kitten",
    };
    let registration: Registration = serde_json::from_value(json!({
        "kitten_id": KITTEN, "name": "builder", "scope": "organization", "registration_id": SESSION,
        "management_public_key":STANDARD.encode(SigningKey::from_bytes(&[7;32]).verifying_key().to_bytes())
    })).unwrap();
    let fake = Arc::new(Fake::default());
    let machines = Sandboxes::new(Arc::new(node()), fake.clone());
    let client = kittengrid_api::client().unwrap();
    let backend = credentials.backend().unwrap();
    let mut reporter = Reporter::new(&machines, &client, &backend, &credentials, &registration);
    let id = Uuid::new_v4();
    let scenario = async {
        let mut next = async |seq: u64| {
            let report = rx.recv().await.unwrap();
            assert_eq!(report.body["sequence"], seq);
            report
        };
        let first = next(1).await;
        assert_eq!(first.method, Method::PUT);
        assert_eq!(first.uri.path(), COLLECTION);
        assert_eq!(first.body["sandboxes"], json!([]));
        assert!(first.body["captured_at"].as_u64().unwrap() > 0);
        // A transition while an inventory is in flight must not be lost.
        machines.create(id, 1, 1024).unwrap();
        first.acknowledge();
        let boot = next(2).await;
        assert_eq!(boot.method, Method::PATCH);
        assert_eq!(boot.uri.path(), format!("{COLLECTION}/{id}"));
        assert_eq!(boot.body["status"], "provisioning");
        boot.acknowledge();
        fake.boot.cancel();
        fake.guest.ready.cancel();
        let ready = next(3).await;
        assert_eq!(
            ready.body,
            json!({"kitten_id":KITTEN,"registration_id":SESSION,"sequence":3,"status":"ready"})
        );
        ready
            .reply
            .send((StatusCode::SERVICE_UNAVAILABLE, Json(Value::Null)))
            .unwrap();
        let recovered = next(4).await;
        assert_eq!(recovered.method, Method::PUT);
        assert_eq!(
            recovered.body["sandboxes"],
            json!([{"sandbox_id":id,"status":"ready"}])
        );
        recovered.acknowledge();
        machines.destroy(id).unwrap();
        let stop = next(5).await;
        assert_eq!(stop.body["status"], "stopping");
        // A stalled backend never retains capacity after successful teardown.
        wait_for(&machines, id, None).await;
        assert_eq!(machines.node.available(), machines.node.allocatable());
        stop.acknowledge();
        let destroyed = next(6).await;
        assert_eq!(destroyed.body["status"], "destroyed");
        destroyed
            .reply
            .send((
                StatusCode::CONFLICT,
                Json(json!({"code":"inventory_required"})),
            ))
            .unwrap();
        let last = next(7).await;
        assert_eq!(last.body["sandboxes"], json!([]));
        last.reply
            .send((
                StatusCode::CONFLICT,
                Json(json!({"code":"kitten_replaced"})),
            ))
            .unwrap();
    };
    timeout(Duration::from_secs(8), async {
        tokio::join!(reporter.run(), scenario)
    })
    .await
    .unwrap();
}
