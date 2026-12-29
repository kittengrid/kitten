use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Organization,
    Personal,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Identity {
    pub kitten_id: String,
    pub name: String,
    pub scope: Scope,
}

impl Identity {
    pub fn validate(&self) -> Result<()> {
        let valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        ensure!(
            self.kitten_id.len() == 12 && self.kitten_id.bytes().all(valid),
            "Invalid kitten ID"
        );
        ensure!(
            (1..=63).contains(&self.name.len())
                && !self.name.starts_with('-')
                && !self.name.ends_with('-')
                && self.name.bytes().all(|b| valid(b) || b == b'-'),
            "Invalid kitten name"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct SavedIdentity {
    api_url: String,
    #[serde(flatten)]
    identity: Identity,
}

pub struct IdentityStore {
    path: PathBuf,
    // Lock a separate inode: saving atomically replaces the identity file.
    _lock: File,
}

impl IdentityStore {
    pub fn open(path: &Path) -> Result<Self> {
        ensure!(!path.as_os_str().is_empty(), "Missing identity file path");
        let mut dir = fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(parent(path))
            .context("Cannot create identity directory")?;
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = OpenOptions::new()
            .create(true)
            .append(true)
            .open(lock_path)?;
        match lock.try_lock() {
            Ok(()) => Ok(Self {
                path: path.into(),
                _lock: lock,
            }),
            Err(fs::TryLockError::WouldBlock) => {
                bail!("Another Kitten process is using this identity")
            }
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub fn load(&self, api_url: &str) -> Result<Option<Identity>> {
        let data = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("Cannot read kitten identity"),
        };
        let saved: SavedIdentity = serde_json::from_slice(&data)
            .map_err(|_| anyhow::anyhow!("Invalid kitten identity file"))?;
        ensure!(
            saved.api_url == api_url,
            "Identity belongs to another backend; select a different --identity-file"
        );
        saved.identity.validate()?;
        Ok(Some(saved.identity))
    }

    pub fn save(&self, api_url: &str, identity: &Identity) -> Result<()> {
        let mut file = NamedTempFile::new_in(parent(&self.path))?;
        serde_json::to_writer_pretty(
            &mut file,
            &SavedIdentity {
                api_url: api_url.to_owned(),
                identity: identity.clone(),
            },
        )?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        Ok(())
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}
