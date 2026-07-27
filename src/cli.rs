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
    /// Manage the credentials switchboard uses on `auth = "managed"` routes.
    Accounts(AccountsArgs),
    /// Log in to a provider, giving switchboard its own refreshable credential.
    Login(LoginArgs),
}

#[derive(Debug, clap::Args)]
pub struct LoginArgs {
    /// Which provider to authorize. Only Anthropic subscriptions today.
    #[arg(value_enum, default_value = "anthropic")]
    pub provider: LoginProvider,
    /// Label to store it under, e.g. "work" or "personal". Run once per
    /// subscription, logging into a different account each time.
    #[arg(long, default_value = "default")]
    pub account: String,
    /// Credential directory (default: ~/.switchboard/auth).
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Print the URL instead of opening a browser.
    #[arg(long)]
    pub no_browser: bool,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum LoginProvider {
    Anthropic,
}

#[derive(Debug, clap::Args)]
pub struct AccountsArgs {
    #[command(subcommand)]
    pub command: AccountsCommand,
    /// Credential directory (default: ~/.switchboard/auth).
    #[arg(long, global = true)]
    pub dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum AccountsCommand {
    /// Show each account with its known 5h / 7d usage.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Copy a credential out of Claude Code or Codex into switchboard's store.
    Import {
        /// Which CLI to read from.
        #[arg(value_enum)]
        source: ImportSource,
        /// Label to store it under, e.g. "work" or "personal".
        account: String,
    },
    /// Store a raw API key.
    Add {
        #[arg(value_enum)]
        provider: ProviderArg,
        account: String,
        /// The key. Prefer `--stdin` so it stays out of your shell history.
        #[arg(long, conflicts_with = "stdin")]
        key: Option<String>,
        /// Read the key from stdin instead of an argument.
        #[arg(long)]
        stdin: bool,
    },
    /// Forget an account.
    Remove {
        #[arg(value_enum)]
        provider: ProviderArg,
        account: String,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum ImportSource {
    /// Claude Code's stored subscription credential (macOS Keychain, else file).
    ClaudeCode,
    /// Codex's ~/.codex/auth.json.
    Codex,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum ProviderArg {
    Anthropic,
    Openai,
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
