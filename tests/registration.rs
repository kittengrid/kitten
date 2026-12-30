use axum::{
    Form, Json, Router,
    extract::Path,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, UdpSocket},
    process::{Child, Command},
    sync::{mpsc, oneshot},
    time::timeout,
};
use x25519_dalek::{PublicKey, StaticSecret};

const WAIT: Duration = Duration::from_secs(8);
const ID: &str = "7ia79uwdfc4j";
const KEY: &str = "test-private-api-key";
const SESSION: &str = "5c7bbfe8-a6b1-4f48-aeb8-72d25dcc2399";

struct Request {
    operation: String,
    bearer: String,
    body: Value,
    reply: oneshot::Sender<(StatusCode, Json<Value>)>,
}

impl Request {
    fn accept(self, scope: &str, registration_id: &str) {
        self.reply.send((StatusCode::CREATED, Json(json!({
            "kitten_id": ID, "name": "builder-1", "scope": scope, "registration_id":registration_id,
            "management_public_key":STANDARD.encode(SigningKey::from_bytes(&[7;32]).verifying_key().to_bytes())
        })))).unwrap();
    }
}

fn assignment(key: &Value, segment: u8, gateway: &UdpSocket) -> Value {
    let network = format!("10.{segment}.0.0/16");
    let public = PublicKey::from(&StaticSecret::from([segment; 32]));
    json!({
        "public_key": key, "network": network, "address": format!("10.{segment}.0.2"),
        "endpoint": {
            "network": network, "address": format!("10.{segment}.0.1"),
            "public_url": gateway.local_addr().unwrap().to_string(),
            "public_key": STANDARD.encode(public.as_bytes()),
        }
    })
}

struct Backend {
    url: String,
    gateway: UdpSocket,
    dir: tempfile::TempDir,
    requests: mpsc::UnboundedReceiver<Request>,
}

impl Backend {
    async fn start() -> Self {
        let (sender, requests) = mpsc::unbounded_channel();
        let app = Router::new().route(
            "/api/v1/kittens/{operation}",
            post(
                move |Path(operation): Path<String>,
                      headers: HeaderMap,
                      Json(body): Json<Value>| async move {
                    let (reply, result) = oneshot::channel();
                    sender
                        .send(Request {
                            operation,
                            bearer: headers["authorization"].to_str().unwrap().into(),
                            body,
                            reply,
                        })
                        .unwrap();
                    result.await.unwrap()
                },
            ),
        );
        let app = app.route("/oauth/token", post(|Form(fields): Form<HashMap<String, String>>| async move {
            assert_eq!(fields["client_id"], "kittengrid-kitten");
            assert_eq!(fields["grant_type"], "refresh_token");
            assert_eq!(fields["refresh_token"], "oauth-refresh");
            Json(json!({"token_type":"Bearer", "access_token":"renewed-access", "refresh_token":"renewed-refresh", "expires_in":3600}))
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            gateway: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            dir: tempfile::tempdir().unwrap(),
            requests,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitten"));
        cmd.env_clear()
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.dir.path())
            .env("KITTENGRID_API_KEY", KEY)
            .env("KITTENGRID_API_URL", &self.url)
            .current_dir(self.dir.path())
            .args(["--bind-port", "0", "--identity-file", "node.json"])
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    async fn request(&mut self) -> Request {
        let request = timeout(WAIT, self.requests.recv()).await.unwrap().unwrap();
        assert_eq!(request.operation, "register");
        request
    }

    async fn peers(&mut self, session: &str, bearer: &str) -> Request {
        let request = timeout(WAIT, self.requests.recv()).await.unwrap().unwrap();
        assert_eq!(request.operation, "peers");
        assert_eq!(request.bearer, format!("Bearer {bearer}"));
        let keys = request.body["public_keys"].as_array().unwrap();
        assert_eq!(keys.len(), 2);
        assert_ne!(keys[0], keys[1]);
        for key in keys {
            assert_eq!(STANDARD.decode(key.as_str().unwrap()).unwrap().len(), 32);
        }
        let port = request.body["bind_port"].as_u64().unwrap();
        assert!((1..=65535).contains(&port));
        assert_eq!(
            request.body,
            json!({"kitten_id":ID, "registration_id":session, "bind_port":port, "public_keys":keys})
        );
        assert_eq!(self.saved()["kitten_id"], ID);
        request
    }

    async fn heartbeat(&mut self, session: &str, bearer: &str) -> Request {
        let request = timeout(WAIT, self.requests.recv()).await.unwrap().unwrap();
        assert_eq!(request.operation, "heartbeat");
        assert_eq!(request.bearer, format!("Bearer {bearer}"));
        assert_eq!(
            request.body,
            json!({"kitten_id":ID, "registration_id":session})
        );
        request
    }

    fn provision(&self, request: Request) {
        let peer = assignment(&request.body["public_keys"][0], 121, &self.gateway);
        request
            .reply
            .send((StatusCode::CREATED, Json(json!({"peers":[peer]}))))
            .unwrap();
    }

    fn saved(&self) -> Value {
        serde_json::from_slice(&fs::read(self.dir.path().join("node.json")).unwrap()).unwrap()
    }
}

async fn address(child: &mut Child) -> String {
    let mut logs = BufReader::new(child.stderr.take().unwrap()).lines();
    timeout(WAIT, async {
        while let Some(line) = logs.next_line().await.unwrap() {
            assert!(!line.contains(KEY));
            if let Some((_, address)) = line.split_once("Listening on ") {
                // Continue draining the log stream until shutdown.
                tokio::spawn(async move { while let Ok(Some(_)) = logs.next_line().await {} });
                return format!("http://{address}");
            }
        }
        panic!("Kitten exited before binding")
    })
    .await
    .unwrap()
}

async fn wait_ready(url: &str) {
    timeout(WAIT, async {
        loop {
            let response = reqwest::get(format!("{url}/sys/readyz")).await.unwrap();
            if response.status() == StatusCode::OK {
                assert!(response.json::<bool>().await.unwrap());
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(unix)]
async fn terminate(child: &mut Child) {
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().unwrap().to_string())
        .status()
        .await
        .unwrap();
    assert!(status.success());
    assert!(
        timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_cancels_pending_peer_registration() {
    let mut backend = Backend::start().await;
    let mut child = backend.command().spawn().unwrap();
    backend.request().await.accept("organization", SESSION);
    let _pending = backend.peers(SESSION, KEY).await;
    terminate(&mut child).await;
    assert_eq!(backend.saved()["kitten_id"], ID);
    assert!(backend.requests.try_recv().is_err());
}

#[tokio::test]
async fn registers_serves_probes_and_reuses_only_the_persistent_id() {
    let mut backend = Backend::start().await;
    let mut child = backend
        .command()
        .args(["--name", "Builder_1"])
        .spawn()
        .unwrap();
    let url = address(&mut child).await;
    let request = backend.request().await;
    assert_eq!(request.body, json!({"name":"Builder_1"}));
    assert_eq!(request.bearer, format!("Bearer {KEY}"));
    let hello = reqwest::get(format!("{url}/sys/hello")).await.unwrap();
    assert_eq!(hello.status(), StatusCode::OK);
    assert_eq!(hello.text().await.unwrap(), "kitty");
    let ready = reqwest::get(format!("{url}/sys/readyz")).await.unwrap();
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!ready.json::<bool>().await.unwrap());
    request.accept("organization", SESSION);
    let peers = backend.peers(SESSION, KEY).await;
    let first_keys = peers.body["public_keys"].clone();
    assert_eq!(
        peers.body["bind_port"],
        reqwest::Url::parse(&url).unwrap().port().unwrap()
    );
    let ready = reqwest::get(format!("{url}/sys/readyz")).await.unwrap();
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
    backend.provision(peers);
    wait_ready(&url).await;
    // A pending heartbeat must not block HTTP probes or signal handling.
    let _pending = backend.heartbeat(SESSION, KEY).await;
    let node = reqwest::get(format!("{url}/sys/node"))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(node["kitten_id"], ID);
    assert_eq!(node["name"], "builder-1");
    assert_eq!(node["scope"], "organization");
    let saved = backend.saved();
    for value in [&saved, &node] {
        assert!(value.get("registration_id").is_none());
        assert!(value.get("management_public_key").is_none());
        assert!(!value.to_string().contains(KEY));
        assert!(!value.to_string().contains(first_keys[0].as_str().unwrap()));
        assert!(!value.to_string().contains("private_key"));
    }
    let duplicate = timeout(WAIT, backend.command().output())
        .await
        .unwrap()
        .unwrap();
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("using this identity"));
    #[cfg(unix)]
    terminate(&mut child).await;
    #[cfg(not(unix))]
    child.kill().await.unwrap();

    let mut restarted = backend.command().spawn().unwrap();
    let url = address(&mut restarted).await;
    let request = backend.request().await;
    assert_eq!(request.body, json!({"kitten_id":ID}));
    let session = "8c60b729-ae71-4233-8db3-34b3fbc25725";
    request.accept("organization", session);
    let peers = backend.peers(session, KEY).await;
    assert_ne!(peers.body["public_keys"], first_keys);
    backend.provision(peers);
    wait_ready(&url).await;
    let heartbeat = backend.heartbeat(session, KEY).await;
    heartbeat
        .reply
        .send((
            StatusCode::CONFLICT,
            Json(json!({"code":"kitten_replaced"})),
        ))
        .unwrap();
    assert!(
        timeout(WAIT, restarted.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(backend.requests.try_recv().is_err());
    assert_eq!(saved, backend.saved());
    assert!(reqwest::get(format!("{url}/sys/hello")).await.is_err());
}

#[tokio::test]
async fn retries_only_the_peer_request_and_keeps_both_tunnels_running() {
    let mut backend = Backend::start().await;
    let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut child = backend.command().spawn().unwrap();
    let url = address(&mut child).await;
    backend.request().await.accept("organization", SESSION);
    let first = backend.peers(SESSION, KEY).await;
    first
        .reply
        .send((StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))))
        .unwrap();
    let retry = backend.peers(SESSION, KEY).await;
    assert_eq!(retry.body, first.body);
    let keys = &retry.body["public_keys"];
    let peers = [
        assignment(&keys[1], 122, &second),
        assignment(&keys[0], 121, &backend.gateway),
    ];
    retry
        .reply
        .send((StatusCode::CREATED, Json(json!({"peers":peers}))))
        .unwrap();
    // These local UDP sinks never respond. Readiness is not a handshake claim.
    wait_ready(&url).await;
    let mut a = [0; 256];
    let mut b = [0; 256];
    let (a_sender, b_sender) = timeout(WAIT, async {
        tokio::try_join!(backend.gateway.recv_from(&mut a), second.recv_from(&mut b))
    })
    .await
    .unwrap()
    .unwrap();
    assert_ne!(a_sender.1, b_sender.1);
    assert!(child.try_wait().unwrap().is_none());
    child.kill().await.unwrap();
}

#[tokio::test]
async fn refresh_replays_the_same_session_independently_of_heartbeats_and_honors_replacement() {
    use clap::Parser;
    use kitten::config::Cli;

    let mut backend = Backend::start().await;
    let path = backend.dir.path().join("node.json");
    let (config, _) = Cli::parse_from([
        "kitten",
        "--api-url",
        &backend.url,
        "--api-key",
        KEY,
        "--identity-file",
        path.to_str().unwrap(),
        "--bind-port",
        "0",
        "--no-global-config",
        "--no-auth-file",
    ])
    .load()
    .unwrap();
    let run = kitten::run(config);
    tokio::pin!(run);
    let scenario = async {
        backend.request().await.accept("organization", SESSION);
        let first = backend.peers(SESSION, KEY).await;
        let original = first.body.clone();
        let url = format!("http://127.0.0.1:{}", original["bind_port"]);
        backend.provision(first);
        let heartbeat = backend.heartbeat(SESSION, KEY).await;
        heartbeat
            .reply
            .send((StatusCode::NO_CONTENT, Json(Value::Null)))
            .unwrap();
        wait_ready(&url).await;

        // Simulate sleep without pausing time for real socket I/O.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(125)).await;
        tokio::time::resume();
        let mut refresh = None;
        for _ in 0..2 {
            let request = timeout(WAIT, backend.requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.bearer, format!("Bearer {KEY}"));
            match request.operation.as_str() {
                "peers" => {
                    assert_eq!(request.body, original);
                    refresh = Some(request);
                }
                "heartbeat" => request
                    .reply
                    .send((StatusCode::NO_CONTENT, Json(Value::Null)))
                    .unwrap(),
                operation => panic!("unexpected request {operation}"),
            }
        }
        refresh
            .unwrap()
            .reply
            .send((StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))))
            .unwrap();
        let retry = backend.peers(SESSION, KEY).await;
        assert_eq!(retry.body, original);
        wait_ready(&url).await;
        retry
            .reply
            .send((
                StatusCode::CONFLICT,
                Json(json!({"code":"kitten_replaced"})),
            ))
            .unwrap();
    };
    tokio::select! {
        result = &mut run => panic!("Kitten exited before replacement: {result:?}"),
        _ = scenario => {},
    }
    timeout(WAIT, run).await.unwrap().unwrap();
    assert!(backend.requests.try_recv().is_err());
    assert_eq!(backend.saved()["kitten_id"], ID);
}

#[tokio::test]
async fn exits_after_three_unavailable_peer_responses() {
    let mut backend = Backend::start().await;
    let child = backend.command().spawn().unwrap();
    backend.request().await.accept("organization", SESSION);
    let mut payload = None;
    for _ in 0..3 {
        let request = backend.peers(SESSION, KEY).await;
        assert_eq!(
            &request.body,
            payload.get_or_insert_with(|| request.body.clone())
        );
        request
            .reply
            .send((StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))))
            .unwrap();
    }
    let output = timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("503"));
    assert!(backend.requests.try_recv().is_err());
}

#[tokio::test]
async fn rejects_stale_or_invalid_peer_assignments_without_losing_the_saved_id() {
    let mut backend = Backend::start().await;
    for case in [
        "replaced",
        "unauthorized",
        "missing",
        "empty",
        "unknown key",
        "duplicate key",
        "duplicate network",
        "wrong network",
        "wrong gateway",
        "bad gateway key",
        "bad endpoint",
        "too many",
    ] {
        let child = backend.command().spawn().unwrap();
        let registration = backend.request().await;
        if case != "replaced" {
            assert_eq!(registration.body, json!({"kitten_id":ID}));
        }
        registration.accept("organization", SESSION);
        let request = backend.peers(SESSION, KEY).await;
        let keys = &request.body["public_keys"];
        let mut peers = vec![
            assignment(&keys[0], 121, &backend.gateway),
            assignment(&keys[1], 122, &backend.gateway),
        ];
        let mut status = StatusCode::CREATED;
        match case {
            "replaced" => status = StatusCode::CONFLICT,
            "unauthorized" => status = StatusCode::UNAUTHORIZED,
            "missing" => status = StatusCode::NOT_FOUND,
            "empty" => peers.clear(),
            "unknown key" => peers[1]["public_key"] = json!(STANDARD.encode([7; 32])),
            "duplicate key" => peers[1]["public_key"] = keys[0].clone(),
            "duplicate network" => peers[1] = assignment(&keys[1], 121, &backend.gateway),
            "wrong network" => peers[0]["endpoint"]["network"] = json!("10.122.0.0/16"),
            "wrong gateway" => peers[0]["endpoint"]["address"] = json!("10.122.0.1"),
            "bad gateway key" => {
                peers[0]["endpoint"]["public_key"] = json!(STANDARD.encode([0; 32]))
            }
            "bad endpoint" => peers[0]["endpoint"]["public_url"] = json!("127.0.0.1:0"),
            "too many" => peers.push(peers[0].clone()),
            _ => unreachable!(),
        }
        request
            .reply
            .send((
                status,
                Json(json!({"peers":peers, "error":"private-response"})),
            ))
            .unwrap();
        let output = timeout(WAIT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success(), "{case}");
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(!log.contains("private-response") && !log.contains(KEY) && !log.contains(SESSION));
        assert!(!log.contains("Local startup complete"), "{case}");
        assert!(backend.requests.try_recv().is_err());
        assert_eq!(backend.saved()["kitten_id"], ID);
    }
}

#[tokio::test]
async fn flags_override_environment_then_local_then_global_yaml() {
    let mut backend = Backend::start().await;
    fs::write(
        backend.dir.path().join("global.yml"),
        "name: global\ncpu: 1\nmemory: 512\n",
    )
    .unwrap();
    fs::write(
        backend.dir.path().join("kitten.yaml"),
        "name: local\nmemory: 128\napi_key: yaml-key\nbind_port: 8080\n",
    )
    .unwrap();
    let mut child = backend
        .command()
        .env("KITTENGRID_MEMORY", "64")
        .args(["--global-config", "global.yml", "--memory", "32"])
        .spawn()
        .unwrap();
    let url = address(&mut child).await;
    let request = backend.request().await;
    assert_eq!(request.body, json!({"name":"local"}));
    assert_eq!(request.bearer, format!("Bearer {KEY}"));
    request.accept("organization", SESSION);
    let peers = backend.peers(SESSION, KEY).await;
    backend.provision(peers);
    wait_ready(&url).await;
    let node = reqwest::get(format!("{url}/sys/node"))
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(node["cpu"]["allocatable"], 1);
    assert_eq!(node["memory"]["available"], 32);
    child.kill().await.unwrap();
}

#[tokio::test]
async fn heartbeat_reloads_file_keys_and_ignores_unrelated_conflicts() {
    let mut backend = Backend::start().await;
    let mut auth = tempfile::NamedTempFile::new_in(backend.dir.path()).unwrap();
    serde_json::to_writer(&mut auth, &json!({"api_key":KEY})).unwrap();
    let mut child = backend
        .command()
        .env_remove("KITTENGRID_API_KEY")
        .arg("--auth-file")
        .arg(auth.path())
        .spawn()
        .unwrap();
    backend.request().await.accept("organization", SESSION);
    let peers = backend.peers(SESSION, KEY).await;
    let url = format!("http://127.0.0.1:{}", peers.body["bind_port"]);
    fs::write(auth.path(), json!({"api_key":"rotated-key"}).to_string()).unwrap();
    backend.provision(peers);
    let heartbeat = backend.heartbeat(SESSION, "rotated-key").await;
    heartbeat
        .reply
        .send((
            StatusCode::CONFLICT,
            Json(json!({"code":"other_conflict", "detail":"private-response"})),
        ))
        .unwrap();

    let mut logs = BufReader::new(child.stderr.take().unwrap()).lines();
    timeout(WAIT, async {
        loop {
            let line = logs.next_line().await.unwrap().expect("Kitten stopped");
            for private in [KEY, "rotated-key", SESSION, "private-response"] {
                assert!(!line.contains(private));
            }
            if line.contains("heartbeat failed") {
                assert!(line.contains("409"));
                break;
            }
        }
    })
    .await
    .unwrap();
    wait_ready(&url).await;
    assert!(backend.requests.try_recv().is_err());
    child.kill().await.unwrap();
}

#[tokio::test]
async fn uses_kitten_oauth_but_refuses_agent_oauth() {
    let mut backend = Backend::start().await;
    let path = backend.dir.path().join("session.json");
    for client_id in ["kittengrid-agent", "kittengrid-kitten"] {
        let contents = json!({"oauth": {"client_id":client_id,"access_token":"oauth-access", "refresh_token":"oauth-refresh", "expires_at":u64::MAX}});
        fs::write(&path, contents.to_string()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut child = backend
            .command()
            .env_remove("KITTENGRID_API_KEY")
            .arg("--auth-file")
            .arg(&path)
            .spawn()
            .unwrap();
        if client_id == "kittengrid-agent" {
            let output = timeout(WAIT, child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("another application"));
            continue;
        }
        let url = address(&mut child).await;
        let request = backend.request().await;
        assert_eq!(request.body, json!({}));
        assert_eq!(request.bearer, "Bearer oauth-access");
        request.accept("personal", SESSION);
        let peers = backend.peers(SESSION, "oauth-access").await;
        // Expire the original token after startup authenticated successfully.
        let mut expired = contents;
        expired["oauth"]["expires_at"] = json!(0);
        fs::write(&path, expired.to_string()).unwrap();
        backend.provision(peers);
        let heartbeat = backend.heartbeat(SESSION, "renewed-access").await;
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["oauth"]["refresh_token"], "renewed-refresh");
        heartbeat
            .reply
            .send((StatusCode::NO_CONTENT, Json(Value::Null)))
            .unwrap();
        wait_ready(&url).await;
        assert_eq!(backend.saved()["scope"], "personal");
        child.kill().await.unwrap();
    }
}

#[tokio::test]
async fn rejects_missing_or_invalid_management_keys_before_persisting_identity() {
    for key in [
        None,
        Some("malformed"),
        Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
    ] {
        let mut backend = Backend::start().await;
        let child = backend.command().spawn().unwrap();
        let mut response = json!({"kitten_id":ID, "name":"builder", "scope":"personal", "registration_id":SESSION});
        if let Some(key) = key {
            response["management_public_key"] = json!(key);
        }
        backend
            .request()
            .await
            .reply
            .send((StatusCode::CREATED, Json(response)))
            .unwrap();
        assert!(
            !timeout(WAIT, child.wait_with_output())
                .await
                .unwrap()
                .unwrap()
                .status
                .success()
        );
        assert!(!backend.dir.path().join("node.json").exists());
        assert!(backend.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn only_current_signed_management_requests_are_accepted_once() {
    let mut backend = Backend::start().await;
    let mut child = backend.command().spawn().unwrap();
    let url = format!("{}/sys/verify", address(&mut child).await);
    let client = reqwest::Client::new();
    let sign = |session: &str| {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let nonce = "550e8400-e29b-41d4-a716-446655440000";
        let digest = STANDARD.encode(Sha256::digest(b"{}"));
        let message = format!(
            "kittengrid-management-v1\nkitten\n{ID}\n{session}\nPOST\n/sys/verify\n{digest}\n{timestamp}\n{nonce}"
        );
        let signature = SigningKey::from_bytes(&[7; 32]).sign(message.as_bytes());
        client
            .post(&url)
            .header("Content-Type", "application/json")
            .header(
                "X-Kittengrid-Signature",
                STANDARD.encode(signature.to_bytes()),
            )
            .header("X-Kittengrid-Timestamp", timestamp)
            .header("X-Kittengrid-Nonce", nonce)
            .body("{}")
    };
    let registration = backend.request().await;
    assert_eq!(
        sign(SESSION).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    registration.accept("organization", SESSION);
    let peers = backend.peers(SESSION, KEY).await;
    backend.provision(peers);
    let heartbeat = backend.heartbeat(SESSION, KEY).await;
    let mut changed = sign(SESSION).build().unwrap();
    changed.url_mut().set_query(Some("extra=1"));
    assert_eq!(
        client.execute(changed).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    for rejected in [
        client.post(&url),
        sign("8c60b729-ae71-4233-8db3-34b3fbc25725"),
        sign(SESSION).body("{ }"),
    ] {
        assert_eq!(
            rejected.send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        sign(SESSION)
            .body(vec![0; 1024 * 1024 + 1])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let valid = sign(SESSION);
    let replay = valid.try_clone().unwrap();
    let (a, b) = tokio::join!(valid.send(), replay.send());
    let mut statuses = [a.unwrap().status(), b.unwrap().status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::NO_CONTENT, StatusCode::UNAUTHORIZED]);
    heartbeat
        .reply
        .send((
            StatusCode::CONFLICT,
            Json(json!({"code":"kitten_replaced"})),
        ))
        .unwrap();
    assert!(
        timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn rejects_backend_errors_without_recreating_or_overwriting_the_node() {
    let mut backend = Backend::start().await;
    let path = backend.dir.path().join("node.json");
    let saved = json!({"api_url":format!("{}/",backend.url), "name":"builder-1", "kitten_id":ID, "scope":"personal"});
    fs::write(&path, saved.to_string()).unwrap();
    for status in [400, 401, 403, 404, 409, 422, 500, 201] {
        let child = backend.command().spawn().unwrap();
        let request = backend.request().await;
        assert_eq!(request.body, json!({"kitten_id":ID}));
        request
            .reply
            .send((
                StatusCode::from_u16(status).unwrap(),
                Json(json!({"error":"private-response"})),
            ))
            .unwrap();
        let output = timeout(WAIT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(!log.contains("private-response") && !log.contains(KEY));
        assert_eq!(backend.saved(), saved);
        assert!(backend.requests.try_recv().is_err());
    }
    for bad in [
        "{broken",
        "{}",
        &saved
            .to_string()
            .replace(&backend.url, "https://other.example"),
    ] {
        fs::write(&path, bad).unwrap();
        let output = timeout(WAIT, backend.command().output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        assert!(backend.requests.try_recv().is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
    }
}
