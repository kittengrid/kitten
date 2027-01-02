//! One owner task per sandbox. HTTP requests never own the VM: losing the
//! management connection must not leak a reservation or interrupt teardown.
mod docker;
mod reports;
pub(crate) use reports::Reporter;
#[cfg(test)]
mod tests;

use crate::{
    node::{Node, ReserveError, Resources},
    runtime::{Runtime, Sandbox, Spec},
};
use russh::keys::{Algorithm, PrivateKey, PublicKey, key::safe_rng};
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{self, AsyncRead, AsyncWrite},
    sync::{Notify, broadcast},
    time::{sleep, timeout},
};
use tokio_util::{
    sync::CancellationToken,
    task::{TaskTracker, task_tracker::TaskTrackerToken},
};
use uuid::Uuid;

// Official docker:28.5.2-dind with Compose v2 and BuildKit. Requests cannot
// select arbitrary images, local filesystem paths, mounts or host settings.
const IMAGE: &str = "docker.io/library/docker@sha256:2a232a42256f70d78e3cc5d2b5d6b3276710a0de0596c145f627ecfae90282ac";
const DISK_MIB: u32 = 10 * 1024;
const MAX_CONNECTIONS: usize = 16;
const FAILED_RETENTION: Duration = Duration::from_secs(300);

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Duplicate,
    Insufficient,
    NotFound,
    NotReady,
    ConnectionLimit,
    ShuttingDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Provisioning,
    Ready,
    Stopping,
    Failed,
    CleanupFailed,
    // Emitted only after the entry is removed; never exposed by GET.
    Destroyed,
}

#[derive(Serialize)]
pub struct Snapshot {
    pub sandbox_id: Uuid,
    pub status: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_host_key: Option<String>,
}

/// Tracks one slot from admission through upgrade and the entire SSH session.
pub struct Connection {
    access: Arc<Access>,
    clients: Vec<PublicKey>,
    closed: CancellationToken,
    _slot: TaskTrackerToken,
}

impl Connection {
    pub async fn serve(self, mut stream: impl AsyncRead + AsyncWrite + Unpin) {
        // The SDK can move its stream into a background task. Retain the other
        // end so teardown always cuts it off, even during the SSH handshake.
        let (mut bridge, server) = io::duplex(64 * 1024);
        let relay = io::copy_bidirectional(&mut stream, &mut bridge);
        tokio::pin!(relay);
        tokio::select! {
            biased;
            _ = self.closed.cancelled() => {},
            _ = &mut relay => {},
            _ = self.access.guest.serve_ssh(&self.access.host, self.clients, server) => {
                // Flush the final SSH exit/close packets, but never let a peer
                // that ignores EOF keep a slot indefinitely.
                let _ = timeout(Duration::from_secs(2), relay).await;
            }
        }
    }
}

struct Access {
    guest: Arc<dyn Sandbox>,
    host: PrivateKey,
    public: String,
}

struct Control {
    stop: CancellationToken,
    disconnect: CancellationToken,
    retry: Notify,
    sessions: TaskTracker,
}

struct Entry {
    phase: Phase,
    control: Arc<Control>,
    access: Option<Arc<Access>>,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Change {
    sandbox_id: Uuid,
    status: Phase,
}

pub struct Sandboxes {
    changes: broadcast::Sender<Change>,
    runtime: Arc<dyn Runtime>,
    node: Arc<Node>,
    entries: Mutex<HashMap<Uuid, Entry>>,
    closing: CancellationToken,
    workers: TaskTracker,
}

impl Sandboxes {
    pub fn new(node: Arc<Node>, runtime: Arc<dyn Runtime>) -> Arc<Self> {
        Arc::new(Self {
            node,
            runtime,
            changes: broadcast::channel(256).0,
            entries: Mutex::default(),
            closing: CancellationToken::new(),
            workers: TaskTracker::new(),
        })
    }

    // All transitions and notifications are ordered under the entries lock.
    // A slow or offline backend can never block admission or teardown.
    fn changed(&self, sandbox_id: Uuid, status: Phase) {
        let _ = self.changes.send(Change { sandbox_id, status });
    }

    fn transition(&self, id: Uuid, entry: &mut Entry, phase: Phase) {
        if entry.phase != phase {
            entry.phase = phase;
            self.changed(id, phase);
        }
    }

    pub fn create(self: &Arc<Self>, id: Uuid, cpu: u8, memory_mib: u32) -> Result<(), Error> {
        if id.is_nil() || cpu == 0 || memory_mib < 512 {
            return Err(Error::Invalid);
        }
        let mut entries = self.entries.lock().unwrap();
        if self.closing.is_cancelled() {
            return Err(Error::ShuttingDown);
        }
        if entries.contains_key(&id) {
            return Err(Error::Duplicate);
        }
        self.node
            .reserve(
                id,
                Resources {
                    cpu: cpu.into(),
                    memory: memory_mib.into(),
                },
            )
            .map_err(|error| match error {
                ReserveError::Empty => Error::Invalid,
                ReserveError::Insufficient => Error::Insufficient,
                ReserveError::Duplicate => Error::Duplicate,
            })?;
        let stop = self.closing.child_token();
        let control = Arc::new(Control {
            disconnect: stop.child_token(),
            stop,
            retry: Notify::new(),
            sessions: TaskTracker::new(),
        });
        entries.insert(
            id,
            Entry {
                phase: Phase::Provisioning,
                control: control.clone(),
                access: None,
            },
        );
        self.changed(id, Phase::Provisioning);
        let spec = Spec {
            image: IMAGE,
            cpu,
            memory_mib,
            disk_mib: DISK_MIB,
        };
        self.workers.spawn(self.clone().own(id, spec, control));
        Ok(())
    }

    pub fn get(&self, id: Uuid) -> Result<Snapshot, Error> {
        let entries = self.entries.lock().unwrap();
        let entry = entries.get(&id).ok_or(Error::NotFound)?;
        Ok(Snapshot {
            sandbox_id: id,
            status: entry.phase,
            ssh_host_key: entry.access.as_ref().map(|a| a.public.clone()),
        })
    }

    pub fn destroy(&self, id: Uuid) -> Result<(), Error> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.get_mut(&id).ok_or(Error::NotFound)?;
        if entry.phase == Phase::CleanupFailed {
            entry.control.retry.notify_one();
        }
        self.transition(id, entry, Phase::Stopping);
        entry.access = None;
        entry.control.stop.cancel();
        Ok(())
    }

    pub fn connect(&self, id: Uuid, clients: Vec<PublicKey>) -> Result<Connection, Error> {
        let entries = self.entries.lock().unwrap();
        let entry = entries.get(&id).ok_or(Error::NotFound)?;
        let access = entry.access.clone().ok_or(Error::NotReady)?;
        if entry.control.stop.is_cancelled() {
            return Err(Error::NotReady);
        }
        if entry.control.sessions.len() >= MAX_CONNECTIONS {
            return Err(Error::ConnectionLimit);
        }
        // Admission and teardown serialize under the same lock. No network
        // I/O runs under it, and failed upgrades drop their slot automatically.
        Ok(Connection {
            access,
            clients,
            closed: entry.control.disconnect.clone(),
            _slot: entry.control.sessions.token(),
        })
    }

    pub async fn shutdown(&self) {
        {
            // Fence admission before waiting for the last owner to exit.
            let _entries = self.entries.lock().unwrap();
            self.closing.cancel();
            self.workers.close();
        }
        self.workers.wait().await;
    }

    async fn own(self: Arc<Self>, id: Uuid, spec: Spec<'static>, control: Arc<Control>) {
        // Never drop a half-completed create on DELETE. If it completes after
        // cancellation it goes directly to destruction, without publishing access.
        let result = match self.runtime.provision(spec).await {
            Err(error) => Err(error),
            Ok(guest) => {
                let result = self.run(id, &control, guest.clone()).await;
                {
                    let mut entries = self.entries.lock().unwrap();
                    let entry = entries.get_mut(&id).unwrap();
                    entry.access = None;
                    self.transition(id, entry, Phase::Stopping);
                }
                control.sessions.close();
                control.disconnect.cancel();
                control.sessions.wait().await;
                // A failed destroy is not free capacity. Keep the handle and
                // reservation for an explicit retry, even after a guest failure.
                while let Err(error) = guest.destroy().await {
                    log::error!("Cannot destroy sandbox {id}: {error}");
                    self.transition(
                        id,
                        self.entries.lock().unwrap().get_mut(&id).unwrap(),
                        Phase::CleanupFailed,
                    );
                    tokio::select! {
                        _ = self.closing.cancelled() => return,
                        _ = control.retry.notified() => {},
                    }
                }
                result
            }
        };
        self.node.release(id);
        if let Err(error) = result
            && !control.stop.is_cancelled()
        {
            log::warn!("Sandbox {id} failed: {error}");
            self.transition(
                id,
                self.entries.lock().unwrap().get_mut(&id).unwrap(),
                Phase::Failed,
            );
            tokio::select! {
                _ = control.stop.cancelled() => {},
                _ = sleep(FAILED_RETENTION) => {},
            }
        }
        let mut entries = self.entries.lock().unwrap();
        entries.remove(&id);
        self.changed(id, Phase::Destroyed);
    }

    async fn run(
        &self,
        id: Uuid,
        control: &Control,
        guest: Arc<dyn Sandbox>,
    ) -> anyhow::Result<()> {
        if control.stop.is_cancelled() {
            return Ok(());
        }
        let host = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519)?;
        let public = host.public_key().to_openssh()?;
        let access = Arc::new(Access {
            guest: guest.clone(),
            host,
            public,
        });
        docker::supervise(&*guest, &control.stop, || {
            let mut entries = self.entries.lock().unwrap();
            if !control.stop.is_cancelled() {
                let entry = entries.get_mut(&id).unwrap();
                entry.access = Some(access);
                self.transition(id, entry, Phase::Ready);
                log::info!("Sandbox {id} ready");
            }
        })
        .await
    }
}
