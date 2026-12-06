//! `rustedharness-web` entry point: the HTTP/WebSocket server and embedded UI.
//!
//! This is deliberately separate from the TUI binary. A UI that only needs the
//! browser does not link ratatui/crossterm, and the TUI does not link axum or
//! the web assets.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use rustedharness_core::{Config, VERSION};

#[derive(Parser)]
#[command(
    name = "rustedharness-web",
    version = VERSION,
    about = "RustedHarness web UI and REST/WebSocket API"
)]
struct Cli {
    /// Config file or directory (defaults to `~/.rustedharness`).
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Workspace directory (defaults to the current directory).
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Override the agent model.
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,
    /// Bind address (defaults to config web.host).
    #[arg(long, value_name = "HOST")]
    host: Option<String>,
    /// Port (defaults to config web.port).
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
    /// Bearer token protecting the API (defaults to config web.auth_token).
    #[arg(long, value_name = "TOKEN", env = "RUSTEDHARNESS_TOKEN")]
    token: Option<String>,
    /// Open the UI in the default browser.
    #[arg(long)]
    open: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut config = match &cli.config {
        Some(path) => Config::load_from(path)
            .with_context(|| format!("cannot load config {}", path.display()))?,
        None => Config::load().context("cannot load configuration")?,
    };
    if let Some(model) = &cli.model {
        config
            .set_agent_model(model)
            .with_context(|| format!("unknown model `{model}`"))?;
    }
    let cwd = cli
        .cwd
        .clone()
        .unwrap_or(std::env::current_dir().context("cannot read current directory")?);
    let host = cli.host.unwrap_or_else(|| config.web.host.clone());
    let port = cli.port.unwrap_or(config.web.port);
    let token = cli.token.or_else(|| config.web.auth_token.clone());
    rustedharness_web::serve(config, cwd, host, port, token, cli.open).await
}
