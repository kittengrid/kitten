use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use serde_json::{Value, json};
use std::{fs, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    process::{Child, Command},
    sync::{mpsc, oneshot},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(8);
const ID: &str = "7ia79uwdfc4j";
const KEY: &str = "test-private-api-key";
const SESSION: &str = "5c7bbfe8-a6b1-4f48-aeb8-72d25dcc2399";

struct Request {
    bearer: String,
    body: Value,
    reply: oneshot::Sender<(StatusCode, Json<Value>)>,
}

impl Request {
    fn accept(self, scope: &str, registration_id: &str) {
        self.reply.send((StatusCode::CREATED, Json(json!({
            "kitten_id": ID, "name": "builder-1", "scope": scope, "registration_id":registration_id
        })))).unwrap();
    }
}

struct Backend {
    url: String,
    dir: tempfile::TempDir,
    requests: mpsc::UnboundedReceiver<Request>,
}

impl Backend {
    async fn start() -> Self {
        let (sender, requests) = mpsc::unbounded_channel();
        let app = Router::new().route(
            "/api/v1/kittens/register",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    let (reply, result) = oneshot::channel();
                    sender
                        .send(Request {
                            bearer: headers["authorization"].to_str().unwrap().into(),
                            body,
                            reply,
                        })
                        .unwrap();
                    result.await.unwrap()
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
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
        timeout(WAIT, self.requests.recv()).await.unwrap().unwrap()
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
    wait_ready(&url).await;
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
        assert!(!value.to_string().contains(KEY));
    }
    let duplicate = timeout(WAIT, backend.command().output())
        .await
        .unwrap()
        .unwrap();
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("using this identity"));
    #[cfg(unix)]
    {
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
    #[cfg(not(unix))]
    child.kill().await.unwrap();

    let mut restarted = backend.command().spawn().unwrap();
    let url = address(&mut restarted).await;
    let request = backend.request().await;
    assert_eq!(request.body, json!({"kitten_id":ID}));
    request.accept("organization", "8c60b729-ae71-4233-8db3-34b3fbc25725");
    wait_ready(&url).await;
    assert_eq!(saved, backend.saved());
    restarted.kill().await.unwrap();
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
        wait_ready(&url).await;
        assert_eq!(backend.saved()["scope"], "personal");
        child.kill().await.unwrap();
    }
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
