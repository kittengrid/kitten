use super::{Command, Event, Execution, Runtime, Sandbox, Signal, Spec};
use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use microsandbox::{
    Context, ExecEvent, LocalContext, MicrosandboxError, NetworkPolicy, NetworkProfile,
    RegistryAuth, sandbox::DestroyOptions,
};
use russh::keys::{PrivateKey, PublicKey, PublicKeyBase64};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{io::DuplexStream, sync::OnceCell};
use uuid::Uuid;

pub struct MicroVm {
    home: Option<PathBuf>,
    local: OnceCell<LocalContext>,
}

impl Default for MicroVm {
    fn default() -> Self {
        Self {
            home: dirs::data_local_dir().map(|dir| dir.join("kitten/msb")),
            local: OnceCell::new(),
        }
    }
}

impl MicroVm {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home: Some(home),
            local: OnceCell::new(),
        }
    }
}

#[async_trait]
impl Runtime for MicroVm {
    async fn provision(&self, spec: Spec<'_>) -> Result<Arc<dyn Sandbox>> {
        // Initialize lazily: registration, login and probes do not boot a VM.
        let local = self
            .local
            .get_or_try_init(|| async {
                let home = self.home.as_ref().context("No local data directory")?;
                Ok::<_, anyhow::Error>(
                    LocalContext::builder()
                        .config_path(home.join("config.json"))
                        .home(home)
                        .build()?,
                )
            })
            .await?;
        let guest = local
            .sandboxes()
            .builder(format!("kg-{}", Uuid::new_v4().simple()))
            .image(spec.image)
            .ephemeral(true)
            .registry(|r| r.auth(RegistryAuth::Anonymous))
            .cpus(spec.cpu)
            .memory(spec.memory_mib)
            .root_disk_with(|d| d.flat().size(spec.disk_mib))
            .network(|n| n.policy(NetworkPolicy::from_profiles([NetworkProfile::Public])))
            .create()
            .await?;
        Ok(Arc::new(guest))
    }
}

#[async_trait]
impl Sandbox for microsandbox::Sandbox {
    async fn exec(&self, cmd: Command<'_>) -> Result<Box<dyn Execution>> {
        let process = self
            .exec_stream_with(cmd.program, |opts| {
                opts.args(cmd.args.iter().copied())
                    .cwd(cmd.cwd)
                    .envs(cmd.env.iter().copied())
                    .stdin_null()
            })
            .await?;
        Ok(Box::new(process))
    }

    async fn read_file(&self, path: &str) -> Result<Bytes> {
        Ok(self.fs().read(path).await?)
    }

    async fn write_file(&self, path: &str, data: &[u8]) -> Result<()> {
        Ok(self.fs().write(path, data).await?)
    }

    async fn serve_ssh(
        &self,
        host: &PrivateKey,
        clients: Vec<PublicKey>,
        io: DuplexStream,
    ) -> Result<()> {
        // An empty list would make Microsandbox consult the host authorized_keys.
        anyhow::ensure!(!clients.is_empty(), "missing SSH client keys");
        let server = self
            .ssh()
            .server_with(|s| {
                let mut server = s.host_key(host.clone());
                for key in clients {
                    server = server.authorized_key(key.public_key_base64());
                }
                server
                    .user("root")
                    .sftp(true)
                    .inactivity_timeout(Duration::from_secs(30 * 60))
            })
            .await?;
        Ok(server.serve(io).await?)
    }

    async fn destroy(&self) -> Result<()> {
        // Destroy the exact run, never an unrelated sandbox reusing its name.
        let mut result = microsandbox::Sandbox::destroy(self).await;
        if matches!(result, Err(MicrosandboxError::StopTimeout { .. })) {
            // DELETE is destructive. A guest that ignores graceful shutdown
            // must not keep running just because its agent stopped responding.
            result = self
                .destroy_with(DestroyOptions {
                    force: true,
                    ..Default::default()
                })
                .await;
        }
        match result {
            // An ephemeral VM may have exited and removed itself first.
            Err(MicrosandboxError::SandboxNotFound(name)) if name == self.name() => Ok(()),
            other => Ok(other?),
        }
    }
}

#[async_trait]
impl Execution for microsandbox::ExecHandle {
    async fn next(&mut self) -> Result<Event> {
        let event = self
            .recv()
            .await
            .context("VM exec ended without an exit code")?;
        Ok(match event {
            ExecEvent::Started { pid } => Event::Started(pid),
            ExecEvent::Stdout(data) => Event::Stdout(data),
            ExecEvent::Stderr(data) => Event::Stderr(data),
            ExecEvent::Exited { code } => Event::Exited(code),
            ExecEvent::Failed(error) => bail!("guest spawn: {}", error.message),
            ExecEvent::StdinError(error) => bail!("guest stdin: {}", error.message),
        })
    }

    async fn signal(&mut self, signal: Signal) -> Result<()> {
        Ok(microsandbox::ExecHandle::signal(self, signal as i32).await?)
    }
}
