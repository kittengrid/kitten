//! Guest operations. No gateway, HTTP or scheduler details cross this boundary.
mod microvm;

use anyhow::Result;
use async_trait::async_trait;
use bytes::Bytes;
pub use microvm::MicroVm;
use russh::keys::{PrivateKey, PublicKey};
use std::sync::Arc;
use tokio::io::DuplexStream;

#[derive(Clone, Copy, Debug)]
pub struct Spec<'a> {
    pub image: &'a str,
    pub cpu: u8,
    pub memory_mib: u32,
    pub disk_mib: u32,
}

/// Explicit argv, never interpreted by a host shell.
pub struct Command<'a> {
    pub program: &'a str,
    pub args: &'a [&'a str],
    pub cwd: &'a str,
    pub env: &'a [(&'a str, &'a str)],
}

impl<'a> Command<'a> {
    pub fn new(program: &'a str, args: &'a [&'a str]) -> Self {
        Self {
            program,
            args,
            cwd: "/",
            env: &[],
        }
    }
}

#[async_trait]
pub trait Runtime: Send + Sync {
    /// A returned guest can execute commands. Docker readiness is a separate step.
    async fn provision(&self, spec: Spec<'_>) -> Result<Arc<dyn Sandbox>>;
}

#[async_trait]
pub trait Sandbox: Send + Sync {
    async fn exec(&self, cmd: Command<'_>) -> Result<Box<dyn Execution>>;
    async fn read_file(&self, path: &str) -> Result<Bytes>;
    async fn write_file(&self, path: &str, data: &[u8]) -> Result<()>;
    /// Serve one authorized client on this guest, without listening on a host port.
    async fn serve_ssh(
        &self,
        host: &PrivateKey,
        clients: Vec<PublicKey>,
        io: DuplexStream,
    ) -> Result<()>;
    async fn destroy(&self) -> Result<()>;
}

#[async_trait]
pub trait Execution: Send {
    /// EOF without a terminal event is a failure, not exit code zero.
    async fn next(&mut self) -> Result<Event>;
    async fn signal(&mut self, signal: Signal) -> Result<()>;
}

#[derive(Clone, Copy)]
#[repr(i32)]
pub enum Signal {
    Terminate = 15,
    Kill = 9,
}

#[derive(Debug)]
pub enum Event {
    Started(u32),
    Stdout(Bytes),
    Stderr(Bytes),
    Exited(i32),
}
