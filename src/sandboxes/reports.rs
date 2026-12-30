use super::{Change, Sandboxes};
use crate::kittengrid_api::{Registration, Replaced, replaced};
use anyhow::{Result, bail, ensure};
use kittengrid_core::AuthConfig;
use reqwest::{Client, StatusCode, Url};
use serde::Serialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{
    sync::broadcast,
    time::{self, Instant},
};

const INVENTORY_INTERVAL: Duration = Duration::from_secs(60);

pub(crate) struct Reporter<'a> {
    machines: &'a Sandboxes,
    client: &'a Client,
    backend: &'a Url,
    credentials: &'a AuthConfig<'a>,
    registration: &'a Registration,
    sequence: u64,
}

#[derive(Serialize)]
struct Inventory {
    captured_at: u64,
    shutdown: bool,
    sandboxes: Vec<Change>,
}

impl<'a> Reporter<'a> {
    pub(crate) fn new(
        machines: &'a Sandboxes,
        client: &'a Client,
        backend: &'a Url,
        credentials: &'a AuthConfig<'a>,
        registration: &'a Registration,
    ) -> Self {
        Self {
            machines,
            client,
            backend,
            credentials,
            registration,
            sequence: 0,
        }
    }

    // Subscribe under the same lock used to publish transitions. Every change
    // is either represented by the snapshot or queued after it, never lost in between.
    fn inventory(&self) -> (Inventory, broadcast::Receiver<Change>) {
        let entries = self.machines.entries.lock().unwrap();
        let captured_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let sandboxes = entries
            .iter()
            .map(|(&sandbox_id, entry)| Change {
                sandbox_id,
                status: entry.phase,
            })
            .collect();
        (
            Inventory {
                captured_at,
                shutdown: self.machines.closing.is_cancelled(),
                sandboxes,
            },
            self.machines.changes.subscribe(),
        )
    }

    // A single publisher orders events and snapshots. On overflow or any
    // uncertain delivery, supersede the entire backlog with current state.
    pub(crate) async fn run(&mut self) {
        let mut backoff = 1;
        loop {
            let (inventory, mut changes) = self.inventory();
            let mut result = self.send(None, inventory).await;
            let deadline = Instant::now() + INVENTORY_INTERVAL;
            while result.is_ok() {
                backoff = 1;
                let Ok(Ok(change)) = time::timeout_at(deadline, changes.recv()).await else {
                    break;
                };
                result = self
                    .send(
                        Some(change.sandbox_id),
                        serde_json::json!({"status": change.status}),
                    )
                    .await;
                if Instant::now() >= deadline {
                    break;
                }
            }
            if let Err(error) = result {
                if error.is::<Replaced>() {
                    return;
                }
                log::warn!("Sandbox reporting failed: {error}; resyncing in {backoff}s");
                time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(30);
            }
        }
    }

    pub(crate) async fn finish(&mut self) {
        // Never delay local cleanup for Rails. Flush a final snapshot only on
        // normal shutdown, with a short deadline even during credential refresh.
        let (inventory, _) = self.inventory();
        let _ = time::timeout(Duration::from_secs(2), self.send(None, inventory)).await;
    }

    async fn send(&mut self, id: Option<uuid::Uuid>, payload: impl Serialize) -> Result<()> {
        #[derive(Serialize)]
        struct Report<'a, T> {
            kitten_id: &'a str,
            registration_id: uuid::Uuid,
            sequence: u64,
            #[serde(flatten)]
            payload: T,
        }
        let bearer = self.credentials.bearer().await?;
        ensure!(!bearer.is_empty(), "Missing reporting credentials");
        let url = self.backend.join("api/v1/kittens/sandboxes")?;
        let request = match id {
            Some(id) => self.client.patch(format!("{url}/{id}")),
            None => self.client.put(url),
        };
        self.sequence += 1;
        let response = request
            .timeout(Duration::from_secs(10))
            .bearer_auth(bearer)
            .json(&Report {
                kitten_id: &self.registration.identity.kitten_id,
                registration_id: self.registration.management.registration_id(),
                sequence: self.sequence,
                payload,
            })
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Cannot reach sandbox reporting endpoint"))?;
        match response.status() {
            StatusCode::NO_CONTENT => Ok(()),
            StatusCode::CONFLICT if replaced(response).await => Err(Replaced.into()),
            status => bail!("Unexpected sandbox reporting response (HTTP {status})"),
        }
    }
}
