use crate::{
    config::Config,
    identity::IdentityStore,
    kittengrid_api::{self, Heartbeat, Registration},
    network::Network,
    node::{Node, Resources},
    router,
    runtime::{MicroVm, Runtime},
    sandboxes::{Reporter, Sandboxes},
};
use anyhow::{Context, Result, ensure};
use kittengrid_core::management::{ManagementState, Verifier};
use log::{info, warn};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use tokio::{
    net::TcpListener,
    sync::oneshot,
    time::{self, Duration, MissedTickBehavior},
};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

pub struct KittenState {
    pub node: Arc<Node>,
    pub(crate) sandboxes: Arc<Sandboxes>,
    pub(crate) registration: OnceLock<Registration>,
    pub(crate) tunnels_available: AtomicBool,
    shutting_down: AtomicBool,
}

impl ManagementState for KittenState {
    fn verifier(&self) -> Option<&Verifier> {
        if self.shutting_down.load(Ordering::Relaxed) {
            return None;
        }
        self.registration.get().map(|r| &r.management)
    }
}

impl KittenState {
    pub fn new(node: Node) -> Self {
        Self::with_runtime(node, Arc::new(MicroVm::default()))
    }

    pub(crate) fn with_runtime(node: Node, runtime: Arc<dyn Runtime>) -> Self {
        let node = Arc::new(node);
        Self {
            sandboxes: Sandboxes::new(node.clone(), runtime),
            node,
            registration: OnceLock::new(),
            tunnels_available: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub fn ready(&self) -> bool {
        self.registration.get().is_some()
            && self.tunnels_available.load(Ordering::Relaxed)
            && !self.shutting_down.load(Ordering::Relaxed)
            && self.node.available().usable()
    }
}

pub async fn run(config: Config) -> Result<()> {
    let credentials = config.credentials();
    let backend = credentials.backend()?;
    let store = IdentityStore::open(&config.identity_file)?;
    let saved = store.load(backend.as_str())?;
    let bearer = credentials.bearer().await?;
    ensure!(
        !bearer.is_empty(),
        "Run `kitten login` or supply an API key"
    );

    let node = Node::new(Resources::detect()?, config.cpu, config.memory)?;
    info!(
        "Allocatable: {} of {} CPUs, {} of {} MiB",
        node.allocatable().cpu,
        node.total().cpu,
        node.allocatable().memory,
        node.total().memory
    );
    let state = Arc::new(KittenState::new(node));
    let listener = TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("Cannot bind {}", config.bind))?;
    let address = listener.local_addr()?;
    info!("Listening on {address}");

    let shutdown_state = state.clone();
    let (replaced, replacement) = oneshot::channel();
    let server = axum::serve(listener, router(state.clone()))
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = shutdown_signal() => {},
                Ok(()) = replacement => info!("Kitten replaced by a newer registration"),
            }
            shutdown_state.shutting_down.store(true, Ordering::Relaxed);
            info!("Shutting down Kitten");
        })
        .into_future();
    tokio::pin!(server);

    // Serve liveness throughout startup. Persist the identity before requesting
    // peers so a gateway outage cannot orphan a newly registered kitten.
    info!("Registering with {backend}");
    let registration = tokio::select! {
        result = &mut server => return Ok(result?),
        result = kittengrid_api::register(&backend, &bearer, saved.as_ref(), config.name.as_deref()) => result?,
    };
    store
        .save(backend.as_str(), &registration.identity)
        .with_context(|| {
            format!(
                "Registered kitten {}, but could not save identity to {}",
                registration.identity.kitten_id,
                config.identity_file.display()
            )
        })?;
    info!(
        "Registered {} ({}); requesting private tunnels",
        registration.identity.name, registration.identity.kitten_id
    );
    drop(bearer);
    let mut network = Network::new(address)?;
    let startup = tokio::select! {
        result = &mut server => return Ok(result?),
        result = network.refresh(&backend, &credentials, &registration, &state.tunnels_available) => result,
    };
    if let Err(error) = startup {
        if !error.is::<kittengrid_api::Replaced>() {
            return Err(error);
        }
        let _ = replaced.send(());
        return Ok(server.await?);
    }
    let current = state.registration.get_or_init(|| registration);
    let client = kittengrid_api::client()?;
    let heartbeat = || kittengrid_api::heartbeat(&client, &backend, &credentials, current);
    let mut reporter = Reporter::new(&state.sandboxes, &client, &backend, &credentials, current);
    info!("Local startup complete; gateway reachability is checked by the backend");
    tokio::select! {
        result = &mut server => {
            state.sandboxes.shutdown().await;
            reporter.finish().await;
            return Ok(result?);
        },
        _ = network.monitor(&backend, &credentials, current, &state.tunnels_available) => {},
        _ = until_replaced(heartbeat) => {},
        _ = reporter.run() => {},
    }
    let _ = replaced.send(());
    let (result, ()) = tokio::join!(server, state.sandboxes.shutdown());
    result?;
    Ok(())
}

async fn until_replaced(mut heartbeat: impl AsyncFnMut() -> Result<Heartbeat>) {
    // First tick is immediate. A laptop waking from sleep should send one
    // heartbeat, not replay every interval it missed while suspended.
    let mut ticks = time::interval(HEARTBEAT_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        match heartbeat().await {
            Ok(Heartbeat::Accepted) => {}
            Ok(Heartbeat::Replaced) => return,
            Err(error) => warn!("Kitten heartbeat failed: {error}"),
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn heartbeats_resume_after_errors_and_skip_missed_ticks() {
    let start = time::Instant::now();
    let mut attempts = Vec::new();
    until_replaced(async || {
        attempts.push(start.elapsed().as_secs());
        match attempts.len() {
            1 => anyhow::bail!("backend unavailable"),
            2 => {
                // Simulate a long interruption with a request still pending.
                time::advance(Duration::from_secs(100)).await;
                Ok(Heartbeat::Accepted)
            }
            3 => Ok(Heartbeat::Accepted),
            _ => Ok(Heartbeat::Replaced),
        }
    })
    .await;
    assert_eq!(attempts, [0, 30, 130, 150]);
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("Cannot listen for SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
