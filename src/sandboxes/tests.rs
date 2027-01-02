mod api;
mod reports;

use super::*;
use crate::runtime::{Command, Event, Execution, Signal};
use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{AsyncWriteExt, DuplexStream, copy, split};

// Keep the runtime and Docker gates independent so tests can stop a machine
// before it boots, during bootstrap, or while it is serving SSH.
#[derive(Default)]
struct Fake {
    boot: CancellationToken,
    fail_boot: AtomicBool,
    guest: Arc<Guest>,
}

#[derive(Default)]
struct Guest {
    daemon_exit: CancellationToken,
    ready: CancellationToken,
    destroy_fails: AtomicBool,
    destroys: AtomicUsize,
    starts: AtomicUsize,
}

#[async_trait]
impl Runtime for Fake {
    async fn provision(&self, spec: Spec<'_>) -> Result<Arc<dyn Sandbox>> {
        assert_eq!((spec.cpu, spec.memory_mib), (1, 1024));
        self.boot.cancelled().await;
        ensure!(!self.fail_boot.load(Ordering::SeqCst), "boot failed");
        Ok(self.guest.clone())
    }
}

struct Process(CancellationToken);

#[async_trait]
impl Execution for Process {
    async fn next(&mut self) -> Result<Event> {
        self.0.cancelled().await;
        Ok(Event::Exited(0))
    }

    async fn signal(&mut self, signal: Signal) -> Result<()> {
        assert!(matches!(signal, Signal::Terminate));
        self.0.cancel();
        Ok(())
    }
}

#[async_trait]
impl Sandbox for Guest {
    async fn exec(&self, cmd: Command<'_>) -> Result<Box<dyn Execution>> {
        match (cmd.program, cmd.args) {
            ("/usr/local/bin/dockerd", _) => {
                self.starts.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(Process(self.daemon_exit.clone())))
            }
            ("/usr/local/bin/docker", ["info"] | ["compose", "version"]) => {
                Ok(Box::new(Process(self.ready.clone())))
            }
            _ => bail!("unexpected command"),
        }
    }

    async fn read_file(&self, _: &str) -> Result<Bytes> {
        unreachable!()
    }
    async fn write_file(&self, _: &str, _: &[u8]) -> Result<()> {
        unreachable!()
    }

    async fn serve_ssh(
        &self,
        host: &PrivateKey,
        clients: Vec<PublicKey>,
        mut io: DuplexStream,
    ) -> Result<()> {
        // Echo the keys and bytes, not an actual SSH handshake. The opt-in
        // OpenSSH test runs the same HTTP exchange against a real VM.
        for key in std::iter::once(host.public_key()).chain(&clients) {
            io.write_all(key.to_openssh()?.as_bytes()).await?;
            io.write_all(b"\n").await?;
        }
        let (mut read, mut write) = split(io);
        copy(&mut read, &mut write).await?;
        Ok(())
    }

    async fn destroy(&self) -> Result<()> {
        self.destroys.fetch_add(1, Ordering::SeqCst);
        ensure!(!self.destroy_fails.load(Ordering::SeqCst), "destroy failed");
        Ok(())
    }
}

fn node() -> Node {
    Node::new(
        Resources {
            cpu: 1,
            memory: 1024,
        },
        None,
        None,
    )
    .unwrap()
}

fn start() -> (Arc<Sandboxes>, Arc<Fake>, Uuid) {
    let fake = Arc::new(Fake::default());
    let machines = Sandboxes::new(Arc::new(node()), fake.clone());
    let id = Uuid::new_v4();
    machines.create(id, 1, 1024).unwrap();
    (machines, fake, id)
}

async fn wait_for(machines: &Sandboxes, id: Uuid, phase: Option<Phase>) {
    timeout(Duration::from_secs(3), async {
        while machines.get(id).ok().map(|s| s.status) != phase {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn deleting_during_boot_never_publishes_or_releases_early() {
    let (machines, fake, id) = start();
    assert_eq!(machines.create(id, 1, 1024), Err(Error::Duplicate));
    assert_eq!(
        machines.create(Uuid::new_v4(), 1, 1024),
        Err(Error::Insufficient)
    );
    machines.destroy(id).unwrap();
    machines.destroy(id).unwrap();
    assert_eq!(machines.get(id).unwrap().status, Phase::Stopping);
    assert_eq!(machines.node.available().cpu, 0);
    fake.boot.cancel();
    wait_for(&machines, id, None).await;
    assert_eq!(fake.guest.starts.load(Ordering::SeqCst), 0);
    assert_eq!(fake.guest.destroys.load(Ordering::SeqCst), 1);
    assert_eq!(machines.node.available(), machines.node.allocatable());
}

#[tokio::test(start_paused = true)]
async fn boot_error_is_visible_then_expires_without_a_reservation() {
    let (machines, fake, id) = start();
    let mut changes = machines.changes.subscribe();
    fake.fail_boot.store(true, Ordering::SeqCst);
    fake.boot.cancel();
    wait_for(&machines, id, Some(Phase::Failed)).await;
    assert_eq!(machines.node.available(), machines.node.allocatable());
    assert_eq!(changes.try_recv().unwrap().status, Phase::Failed);
    tokio::time::advance(FAILED_RETENTION).await;
    wait_for(&machines, id, None).await;
    assert_eq!(changes.try_recv().unwrap().status, Phase::Destroyed);
}

#[tokio::test(start_paused = true)]
async fn readiness_timeout_destroys_the_guest() {
    let (machines, fake, id) = start();
    fake.boot.cancel();
    tokio::task::yield_now().await;
    assert_eq!(fake.guest.starts.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(61)).await;
    wait_for(&machines, id, Some(Phase::Failed)).await;
    assert_eq!(fake.guest.destroys.load(Ordering::SeqCst), 1);
    assert_eq!(machines.node.available(), machines.node.allocatable());
    machines.destroy(id).unwrap();
    wait_for(&machines, id, None).await;
}

#[tokio::test]
async fn daemon_loss_fences_access_and_failed_cleanup_can_be_retried() {
    let (machines, fake, id) = start();
    let mut changes = machines.changes.subscribe();
    fake.boot.cancel();
    fake.guest.ready.cancel();
    wait_for(&machines, id, Some(Phase::Ready)).await;
    fake.guest.destroy_fails.store(true, Ordering::SeqCst);
    fake.guest.daemon_exit.cancel();
    wait_for(&machines, id, Some(Phase::CleanupFailed)).await;
    assert!(machines.get(id).unwrap().ssh_host_key.is_none());
    assert_eq!(machines.node.available().cpu, 0);
    fake.guest.destroy_fails.store(false, Ordering::SeqCst);
    machines.destroy(id).unwrap();
    wait_for(&machines, id, None).await;
    assert_eq!(fake.guest.destroys.load(Ordering::SeqCst), 2);
    assert_eq!(machines.node.available(), machines.node.allocatable());
    for phase in [
        Phase::Ready,
        Phase::Stopping,
        Phase::CleanupFailed,
        Phase::Stopping,
        Phase::Destroyed,
    ] {
        assert_eq!(changes.try_recv().unwrap().status, phase);
    }
    assert!(changes.is_empty());
}

#[tokio::test]
async fn session_limit_includes_pending_upgrades_and_stop_waits_for_them() {
    let (machines, fake, id) = start();
    fake.boot.cancel();
    fake.guest.ready.cancel();
    wait_for(&machines, id, Some(Phase::Ready)).await;
    let key = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
    let connect = || machines.connect(id, vec![key.public_key().clone()]);
    let mut slots: Vec<_> = (0..MAX_CONNECTIONS).map(|_| connect().unwrap()).collect();
    assert!(matches!(connect(), Err(Error::ConnectionLimit)));
    slots.pop();
    assert!(connect().is_ok());
    machines.destroy(id).unwrap();
    assert!(matches!(connect(), Err(Error::NotReady)));
    tokio::task::yield_now().await;
    assert_eq!(fake.guest.destroys.load(Ordering::SeqCst), 0);
    drop(slots);
    wait_for(&machines, id, None).await;
}

#[tokio::test]
async fn shutdown_drains_guests_and_fences_new_requests() {
    let (machines, fake, id) = start();
    fake.boot.cancel();
    fake.guest.ready.cancel();
    wait_for(&machines, id, Some(Phase::Ready)).await;
    machines.shutdown().await;
    assert_eq!(machines.create(id, 1, 1024), Err(Error::ShuttingDown));
    assert!(fake.guest.daemon_exit.is_cancelled());
    assert_eq!(fake.guest.destroys.load(Ordering::SeqCst), 1);
    assert_eq!(machines.node.available(), machines.node.allocatable());
}
