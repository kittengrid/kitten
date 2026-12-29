use crate::{
    config::Config,
    identity::IdentityStore,
    kittengrid_api::{self, Registration},
    network,
    node::{Node, Resources},
    router,
};
use anyhow::{Context, Result, ensure};
use log::info;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use tokio::net::TcpListener;

pub struct KittenState {
    pub node: Node,
    pub(crate) registration: OnceLock<Registration>,
    shutting_down: AtomicBool,
}

impl KittenState {
    pub fn new(node: Node) -> Self {
        Self {
            node,
            registration: OnceLock::new(),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub fn ready(&self) -> bool {
        self.registration.get().is_some()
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
    let server = axum::serve(listener, router(state.clone()))
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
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
    let tunnels = tokio::select! {
        result = &mut server => return Ok(result?),
        result = network::start(&backend, &bearer, &registration, address) => result?,
    };
    state.registration.get_or_init(|| registration);
    info!("Local startup complete; gateway reachability is checked by the backend");
    tokio::select! {
        result = &mut server => Ok(result?),
        result = network::monitor(tunnels) => result,
    }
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
