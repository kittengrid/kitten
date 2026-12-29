use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use kittengrid_core::{AuthConfig, LoginOptions};
use serde::Deserialize;
use std::{
    fs, io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

const DEFAULT_API_URL: &str = "https://app.kittengrid.com";

#[derive(Parser)]
#[command(version, about)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Read this file instead of ./kitten.yml or ./kitten.yaml.
    #[arg(short, long, global = true, env = "KITTENGRID_CONFIG_PATH")]
    config: Option<PathBuf>,
    #[arg(long, global = true, env = "KITTENGRID_GLOBAL_CONFIG")]
    global_config: Option<PathBuf>,
    #[arg(long, global = true)]
    no_global_config: bool,
    #[arg(long, global = true)]
    no_auth_file: bool,
    #[command(flatten)]
    settings: Settings,
}

#[derive(Subcommand)]
pub enum Command {
    /// Authorize Kitten with your Kittengrid account.
    Login(LoginOptions),
}

// Keep omitted values distinct from explicit values such as bind_port: 0.
#[derive(Args, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// Node name. The backend generates one if omitted on first registration.
    #[arg(long, global = true, env = "KITTENGRID_NAME")]
    name: Option<String>,
    /// Logical cores available to sandboxes (default: all detected cores).
    #[arg(long, global = true, env = "KITTENGRID_CPU")]
    cpu: Option<usize>,
    /// Memory available to sandboxes in MiB (default: all detected memory).
    #[arg(long, global = true, env = "KITTENGRID_MEMORY")]
    memory: Option<u64>,
    #[arg(long, global = true, env = "KITTENGRID_API_URL")]
    api_url: Option<String>,
    #[arg(
        long,
        global = true,
        env = "KITTENGRID_API_KEY",
        hide_env_values = true
    )]
    api_key: Option<String>,
    #[arg(long, global = true, env = "KITTENGRID_AUTH_FILE")]
    auth_file: Option<PathBuf>,
    #[arg(long, global = true, env = "KITTENGRID_IDENTITY_FILE")]
    identity_file: Option<PathBuf>,
    /// Local HTTP address (default: 127.0.0.1).
    #[arg(long, global = true, env = "KITTENGRID_BIND_ADDRESS")]
    bind_address: Option<IpAddr>,
    /// HTTP port (default: 8080; use 0 for an ephemeral port).
    #[arg(long, global = true, env = "KITTENGRID_BIND_PORT")]
    bind_port: Option<u16>,
    #[arg(short, long, global = true, env = "KITTENGRID_LOG_LEVEL")]
    log_level: Option<String>,
}

pub struct Config {
    pub name: Option<String>,
    pub cpu: Option<usize>,
    pub memory: Option<u64>,
    pub identity_file: PathBuf,
    pub bind: SocketAddr,
    pub log_level: String,
    api_url: String,
    api_key: String,
    auth_file: PathBuf,
}

impl Config {
    pub fn credentials(&self) -> AuthConfig<'_> {
        AuthConfig {
            api_url: &self.api_url,
            api_key: &self.api_key,
            auth_file: &self.auth_file,
            client_id: "kittengrid-kitten",
            display_name: "Kittengrid Kitten",
        }
    }
}

fn read_yaml(path: &Path) -> Result<Option<Settings>> {
    let input = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Cannot read {}", path.display())),
    };
    // YAML error messages can include the value of a secret.
    match serde_yaml::from_slice::<Option<Settings>>(&input) {
        Ok(settings) => Ok(Some(settings.unwrap_or_default())),
        Err(error) => {
            let line = error.location().map(|pos| pos.line()).unwrap_or(1);
            bail!("Invalid configuration in {} at line {line}", path.display())
        }
    }
}

fn layer(explicit: Option<&Path>, defaults: &[&Path]) -> Result<Settings> {
    if let Some(path) = explicit {
        return read_yaml(path)?
            .with_context(|| format!("Missing configuration {}", path.display()));
    }
    for path in defaults {
        if let Some(settings) = read_yaml(path)? {
            return Ok(settings);
        }
    }
    Ok(Settings::default())
}

impl Cli {
    pub fn load(self) -> Result<(Config, Option<Command>)> {
        let dir = dirs::config_dir()
            .context("No user configuration directory available")?
            .join("kittengrid-kitten");
        let global = if self.no_global_config {
            Settings::default()
        } else {
            layer(self.global_config.as_deref(), &[&dir.join("config.yaml")])?
        };
        let local = layer(
            self.config.as_deref(),
            &[Path::new("kitten.yml"), Path::new("kitten.yaml")],
        )?;
        // A checkout should not be able to redirect a developer's saved credentials
        // to an arbitrary host just because Kitten was launched in that directory.
        if self.config.is_none()
            && self.settings.api_url.is_none()
            && let Some(url) = &local.api_url
        {
            let trusted = global.api_url.as_deref().unwrap_or(DEFAULT_API_URL);
            ensure!(
                url.trim_end_matches('/') == trusted.trim_end_matches('/'),
                "To change the backend from a local YAML file, select it explicitly with --config or set --api-url"
            );
        }
        // Clap already gives explicit flags precedence over environment variables.
        macro_rules! setting {
            ($field:ident) => {
                self.settings.$field.or(local.$field).or(global.$field)
            };
        }
        let auth_file = setting!(auth_file);
        let explicit_auth_file = auth_file.is_some();
        let config = Config {
            name: setting!(name),
            cpu: setting!(cpu),
            memory: setting!(memory),
            api_url: setting!(api_url).unwrap_or_else(|| DEFAULT_API_URL.into()),
            api_key: setting!(api_key).unwrap_or_default(),
            auth_file: if self.no_auth_file {
                PathBuf::new()
            } else {
                auth_file.unwrap_or_else(|| dir.join("authn.json"))
            },
            identity_file: setting!(identity_file).unwrap_or_else(|| dir.join("identity.json")),
            bind: SocketAddr::new(
                setting!(bind_address).unwrap_or(Ipv4Addr::LOCALHOST.into()),
                setting!(bind_port).unwrap_or(8080),
            ),
            log_level: setting!(log_level).unwrap_or_else(|| "info".into()),
        };
        config.credentials().backend()?;
        ensure!(
            config.identity_file != config.auth_file,
            "Use separate identity and credential files"
        );
        if self.command.is_none()
            && !self.no_auth_file
            && config.api_key.is_empty()
            && explicit_auth_file
        {
            // Validate an explicit path at startup without pinning a file-backed
            // key in memory. The credential provider rereads it on heartbeats.
            kittengrid_core::load_api_key(&config.auth_file, true)?;
        }
        Ok((config, self.command))
    }
}
