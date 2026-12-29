use axum::{Form, Json, Router, routing::post};
use reqwest::Url;
use serde_json::{Value, json};
use std::{collections::HashMap, fs, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};

#[tokio::test]
async fn manual_login_saves_an_independent_kitten_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route("/oauth/token", post(|Form(fields): Form<HashMap<String,String>>| async move {
        assert_eq!(fields["client_id"], "kittengrid-kitten");
        assert_eq!(fields["code"], "one-time-code");
        Json(json!({"token_type":"Bearer", "access_token":"access-secret", "refresh_token":"refresh-secret", "expires_in":3600}))
    }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kitten"))
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["login", "--manual", "--api-url", &backend])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(8), async {
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let prompt = lines.next_line().await.unwrap().unwrap();
        assert!(prompt.contains("Kittengrid Kitten"));
        let url = Url::parse(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let params: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(params["client_id"], "kittengrid-kitten");
        assert_eq!(params["redirect_uri"], format!("{backend}/oauth/manual"));
        let handoff = json!({"state": params["state"], "code":"one-time-code"});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{handoff}\n").as_bytes())
            .await
            .unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        while let Some(line) = lines.next_line().await.unwrap() {
            assert!(!line.contains("secret"));
        }
    })
    .await
    .unwrap();
    let base = if cfg!(target_os = "macos") {
        dir.path().join("Library/Application Support")
    } else {
        dir.path().to_owned()
    };
    let file = fs::read(base.join("kittengrid-kitten/authn.json")).unwrap();
    let saved: Value = serde_json::from_slice(&file).unwrap();
    assert_eq!(saved["oauth"]["client_id"], "kittengrid-kitten");
    assert_eq!(saved["oauth"]["access_token"], "access-secret");
    assert!(!base.join("kittengrid-agent").exists());
}
