use clap::Parser;
use kitten::config::{Cli, Command};
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    match start().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Kitten: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn start() -> anyhow::Result<()> {
    let (config, action) = Cli::parse().load()?;
    kittengrid_core::initialize_logger(&config.log_level);
    match action {
        Some(Command::Login(options)) => {
            kittengrid_core::login(&config.credentials(), &options).await?
        }
        None => kitten::run(config).await?,
    }
    Ok(())
}
