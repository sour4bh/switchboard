use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// switchboard — unified local LLM gateway.
#[derive(Debug, Parser)]
#[command(name = "switchboard", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the proxy daemon.
    Serve(ServeArgs),
    /// Print aggregate savings/usage stats from the session logs.
    Stats(StatsArgs),
    /// Query a running daemon's /status endpoint.
    Status(StatusArgs),
}

#[derive(Debug, clap::Args)]
pub struct ServeArgs {
    /// Path to the config file (default: ~/.switchboard/config.toml).
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Override the listen address from config (loopback only).
    #[arg(long)]
    pub listen: Option<SocketAddr>,
    /// Disable cache warming for this run.
    #[arg(long)]
    pub no_warm: bool,
}

#[derive(Debug, clap::Args)]
pub struct StatsArgs {
    /// Logs directory to scan (default: from config, else ~/.switchboard/logs).
    #[arg(long)]
    pub logs_dir: Option<PathBuf>,
    /// Emit JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, clap::Args)]
pub struct StatusArgs {
    /// Address of the running daemon (default: 127.0.0.1:4141).
    #[arg(long, default_value = "127.0.0.1:4141")]
    pub addr: SocketAddr,
    /// Emit raw JSON instead of a summary.
    #[arg(long)]
    pub json: bool,
}
