use super::*;
use crate::{KittenState, router};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    net::TcpListener,
};

const KITTEN: &str = "7ia79uwdfc4j";
const REGISTRATION: &str = "5c7bbfe8-a6b1-4f48-aeb8-72d25dcc2399";
const COLLECTION: &str = "/api/sandboxes";

struct Api {
    root: String,
    http: Client,
    signing: SigningKey,
    state: Arc<KittenState>,
    id: Uuid,
    path: String,
}

impl Api {
    async fn start(runtime: Arc<dyn Runtime>) -> Self {
        let signing = SigningKey::from_bytes(&[7; 32]);
        let state = Arc::new(KittenState::with_runtime(node(), runtime));
        state.registration.get_or_init(|| {
            serde_json::from_value(json!({
                "kitten_id": KITTEN, "name": "local", "scope": "personal",
                "registration_id": REGISTRATION,
                "management_public_key": STANDARD.encode(signing.verifying_key().to_bytes())
            }))
            .unwrap()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let app = router(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let id = Uuid::new_v4();
        Self {
            root,
            state,
            signing,
            id,
            path: format!("{COLLECTION}/{id}"),
            http: Client::builder().no_proxy().build().unwrap(),
        }
    }

    fn signed(&self, method: Method, path: &str, body: Option<Value>) -> RequestBuilder {
        let body = body.map(|v| v.to_string()).unwrap_or_default();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let nonce = Uuid::new_v4();
        let digest = STANDARD.encode(Sha256::digest(&body));
        let message = format!(
            "kittengrid-management-v1\nkitten\n{KITTEN}\n{REGISTRATION}\n{method}\n{path}\n{digest}\n{ts}\n{nonce}"
        );
        let signature = self.signing.sign(message.as_bytes());
        self.http
            .request(method, format!("{}{path}", self.root))
            .header("Content-Type", "application/json")
            .header("X-Kittengrid-Timestamp", ts)
            .header("X-Kittengrid-Nonce", nonce.to_string())
            .header(
                "X-Kittengrid-Signature",
                STANDARD.encode(signature.to_bytes()),
            )
            .body(body)
    }

    async fn create(&self) {
        let body = json!({"sandbox_id":self.id, "cpu":1, "memory":1024});
        let response = self
            .signed(Method::POST, COLLECTION, Some(body))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"sandbox_id":self.id,"status":"provisioning"})
        );
    }

    async fn show(&self) -> Value {
        let response = self
            .signed(Method::GET, &self.path, None)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        response.json().await.unwrap()
    }

    fn ssh(&self, key: &str) -> RequestBuilder {
        self.ssh_body(json!({"public_key":key}))
    }

    fn ssh_body(&self, body: Value) -> RequestBuilder {
        self.signed(Method::POST, &format!("{}/ssh", self.path), Some(body))
            .header("Connection", "Upgrade")
            .header("Upgrade", "kittengrid-ssh")
    }

    async fn destroy(&self) {
        let response = self
            .signed(Method::DELETE, &self.path, None)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }
}

#[tokio::test]
async fn sandbox_routes_are_signed_and_separate_from_node_operations() {
    let api = Api::start(Arc::new(Fake::default())).await;
    for (method, path) in [
        (Method::POST, COLLECTION.to_owned()),
        (Method::GET, api.path.clone()),
        (Method::DELETE, api.path.clone()),
        (Method::POST, format!("{}/ssh", api.path)),
    ] {
        let request = |path: &str| {
            api.http
                .request(method.clone(), format!("{}{path}", api.root))
        };
        assert_eq!(
            request(&path).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let old = path.replacen("/api/", "/sys/", 1);
        assert_eq!(
            request(&old).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    for body in [
        json!({"sandbox_id":Uuid::nil(),"cpu":1,"memory":1024}),
        json!({"sandbox_id":api.id,"cpu":0,"memory":1024}),
        json!({"sandbox_id":api.id,"cpu":1,"memory":1}),
        json!({"sandbox_id":api.id,"cpu":1,"memory":1024,"image":"arbitrary"}),
    ] {
        let response = api
            .signed(Method::POST, COLLECTION, Some(body))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(api.state.node.available(), api.state.node.allocatable());
}

#[tokio::test]
async fn signed_upgrade_binds_both_keys_and_delete_disconnects_the_stream() {
    let fake = Arc::new(Fake::default());
    let api = Api::start(fake.clone()).await;
    let key = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();
    api.create().await;
    assert_eq!(
        api.show().await,
        json!({"sandbox_id":api.id,"status":"provisioning"})
    );
    assert_eq!(
        api.ssh(&key).send().await.unwrap().status(),
        StatusCode::CONFLICT
    );
    fake.boot.cancel();
    fake.guest.ready.cancel();
    wait_for(&api.state.sandboxes, api.id, Some(Phase::Ready)).await;
    let ready = api.show().await;
    assert_eq!(ready["status"], "ready");
    for invalid in ["not a key", &format!("{key}\n{key}")] {
        assert_eq!(
            api.ssh(invalid).send().await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let other = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();
    for invalid in [
        json!({"public_keys":[]}),
        json!({"public_keys":[key, "invalid"]}),
        json!({"public_keys":vec![&key; 51]}),
        json!({"public_keys":[key], "public_key":other}),
        json!({"public_keys":[key], "extra":true}),
    ] {
        assert_eq!(
            api.ssh_body(invalid).send().await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let linked = api.ssh_body(json!({"public_keys":[key, other]}));
    let modified = linked
        .try_clone()
        .unwrap()
        .body(json!({"public_keys":[other]}).to_string());
    assert_eq!(
        modified.send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let response = linked.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    let mut linked_stream = BufReader::new(response.upgrade().await.unwrap());
    for expected in [ready["ssh_host_key"].as_str().unwrap(), &key, &other] {
        let mut line = String::new();
        timeout(Duration::from_secs(3), linked_stream.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.trim(), expected);
    }
    drop(linked_stream);
    let request = api.ssh(&key);
    let replay = request.try_clone().unwrap();
    let modified = request.try_clone().unwrap().body("{}");
    assert_eq!(
        modified.send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(response.headers()["upgrade"], "kittengrid-ssh");
    let mut stream = BufReader::new(response.upgrade().await.unwrap());
    assert_eq!(
        replay.send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    timeout(Duration::from_secs(3), async {
        for expected in [ready["ssh_host_key"].as_str().unwrap(), &key] {
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim(), expected);
        }
        stream.write_all(b"\0\xff").await.unwrap();
        assert_eq!(stream.read_u16().await.unwrap(), 255);
        api.destroy().await;
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
    wait_for(&api.state.sandboxes, api.id, None).await;
    assert_eq!(
        api.ssh(&key).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(api.state.node.available(), api.state.node.allocatable());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires hardware virtualization, Docker Hub, ssh and ssh-keygen"]
async fn microvm_openssh() {
    use crate::runtime::MicroVm;
    use std::{fs, process::Stdio};
    use tokio::{io::copy_bidirectional, process::Command};

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let api = Api::start(Arc::new(MicroVm::new(dir.join("msb")))).await;
    for (file, algorithm) in [("user", "ed25519"), ("second", "rsa"), ("wrong", "ed25519")] {
        assert!(
            Command::new("ssh-keygen")
                .current_dir(dir)
                .args(["-q", "-t", algorithm, "-N", "", "-f", file])
                .status()
                .await
                .unwrap()
                .success()
        );
    }
    let key = fs::read_to_string(dir.join("user.pub")).unwrap();
    let second = fs::read_to_string(dir.join("second.pub")).unwrap();
    api.create().await;
    let ready = timeout(Duration::from_secs(180), async {
        loop {
            let info = api.show().await;
            if info["status"] != "provisioning" {
                break info;
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(ready["status"], "ready");
    fs::write(
        dir.join("hosts"),
        format!("guest {}\n", ready["ssh_host_key"].as_str().unwrap()),
    )
    .unwrap();

    // Stand in for a trusted relay. Only the test opens a one-shot loopback
    // socket for OpenSSH; Kitten has no SSH listener or published VM ports.
    let ssh = async |identity: &str, tty: bool, command: &str| {
        let response = api
            .ssh_body(json!({"public_keys":[key.trim(), second.trim()]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut tunnel = response.upgrade().await.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let ssh = Command::new("ssh")
            .current_dir(dir)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .args([
                "-F",
                "/dev/null",
                "-o",
                "UserKnownHostsFile=hosts",
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
                "HostKeyAlias=guest",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "BatchMode=yes",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "IdentityAgent=none",
                "-i",
                identity,
                if tty { "-tt" } else { "-T" },
                "-p",
                &port,
                "root@127.0.0.1",
                command,
            ])
            .output();
        let relay = async {
            let (mut client, _) = listener.accept().await.unwrap();
            let _ = copy_bidirectional(&mut client, &mut tunnel).await;
        };
        let (output, _) = timeout(Duration::from_secs(30), async { tokio::join!(ssh, relay) })
            .await
            .unwrap();
        output.unwrap()
    };
    let wrong = ssh("wrong", false, "id").await;
    assert!(
        String::from_utf8_lossy(&wrong.stderr).contains("Permission denied"),
        "{wrong:?}"
    );
    let result = ssh("user", false, "printf ok; printf err >&2; exit 23").await;
    assert_eq!(result.status.code(), Some(23), "{result:?}");
    assert_eq!(result.stdout, b"ok");
    assert_eq!(result.stderr, b"err");
    let result = ssh(
        "second",
        true,
        "tty && docker info >/dev/null && docker compose version",
    )
    .await;
    assert!(result.status.success(), "{result:?}");
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(
        output.contains("/dev/pts/") && output.contains("Docker Compose"),
        "{output}"
    );
    api.destroy().await;
    api.state.sandboxes.shutdown().await;
    assert_eq!(api.state.node.available(), api.state.node.allocatable());
    assert_eq!(fs::read_dir(dir.join("msb/sandboxes")).unwrap().count(), 0);
}
