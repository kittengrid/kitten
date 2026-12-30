//! A usable development machine needs a private Docker daemon, not merely a
//! working guest agent. Keep draining the daemon's pipes for its whole lifetime.
use crate::runtime::{Command, Event, Execution, Sandbox, Signal};
use anyhow::{Context, Result, bail, ensure};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

async fn exit_code(process: &mut dyn Execution) -> Result<i32> {
    loop {
        if let Event::Exited(code) = process.next().await? {
            return Ok(code);
        }
    }
}

async fn docker(guest: &dyn Sandbox, args: &[&str]) -> Result<i32> {
    let mut probe = guest
        .exec(Command::new("/usr/local/bin/docker", args))
        .await?;
    exit_code(&mut *probe).await
}

async fn wait_ready(guest: &dyn Sandbox) -> Result<()> {
    while docker(guest, &["info"]).await? != 0 {
        sleep(Duration::from_millis(250)).await;
    }
    ensure!(
        docker(guest, &["compose", "version"]).await? == 0,
        "Docker Compose unavailable"
    );
    Ok(())
}

pub(super) async fn supervise(
    guest: &dyn Sandbox,
    stop: &CancellationToken,
    ready: impl FnOnce(),
) -> Result<()> {
    let start = guest.exec(Command::new(
        "/usr/local/bin/dockerd",
        &[
            "--host=unix:///var/run/docker.sock",
            "--log-level=warn",
            "--exec-opt=native.cgroupdriver=cgroupfs",
            "--storage-driver=overlay2",
        ],
    ));
    let mut daemon = tokio::select! {
        _ = stop.cancelled() => return Ok(()),
        result = timeout(Duration::from_secs(10), start) => result.context("Starting Docker timed out")??,
    };
    let lifecycle = async {
        timeout(Duration::from_secs(60), wait_ready(guest))
            .await
            .context("Docker readiness timeout")??;
        ready();
        stop.cancelled().await;
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        biased;
        _ = stop.cancelled() => {},
        code = exit_code(&mut *daemon) => bail!("dockerd exited unexpectedly: {}", code?),
        result = lifecycle => result?,
    }
    // The owner still destroys the VM if the daemon cannot shut down cleanly.
    timeout(Duration::from_secs(10), async {
        daemon.signal(Signal::Terminate).await?;
        ensure!(
            exit_code(&mut *daemon).await? == 0,
            "Docker shutdown failed"
        );
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("Docker shutdown timed out")?
}
