mod cli;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use switchboard::{config, eventlog, flush, proxy, refresher, state, stats, warmer};

use crate::cli::{Cli, Command};

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("SWITCHBOARD_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Serve(args) => serve(args),
        Command::Stats(args) => run_stats(args),
        Command::Status(args) => run_status(args),
        Command::Accounts(args) => run_accounts(args),
        Command::Login(args) => run_login(args),
    }
}

/// `switchboard login <provider>` — authorize an account switchboard owns.
///
/// The client has no loopback redirect registered, so this is the same
/// copy-the-code flow the official CLI uses rather than a local callback server.
fn run_login(args: cli::LoginArgs) -> ExitCode {
    use switchboard::auth::oauth::{self, Pkce};
    use switchboard::auth::store;

    let dir = args.dir.clone().unwrap_or_else(|| {
        config::load(&config::default_config_path())
            .map(|c| c.accounts.dir)
            .unwrap_or_else(|_| store::default_auth_dir())
    });

    let (Ok(pkce), Ok(state)) = (Pkce::generate(), oauth::new_state()) else {
        eprintln!("could not generate PKCE parameters (no system entropy?)");
        return ExitCode::FAILURE;
    };
    let url = oauth::authorize_url(&pkce, &state);

    println!(
        "Authorize switchboard for the \"{}\" account:\n",
        args.account
    );
    println!("  {url}\n");
    if !args.no_browser {
        // Best effort — the printed URL above is the real interface.
        let _ = std::process::Command::new("open").arg(&url).status();
    }
    println!("Then paste the code the page shows (it looks like `code#state`):");
    print!("code> ");
    let _ = std::io::Write::flush(&mut std::io::stdout());

    let mut line = String::new();
    if std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line).is_err() {
        eprintln!("could not read the code");
        return ExitCode::FAILURE;
    }
    let Some((code, pasted_state)) = oauth::parse_pasted_code(&line) else {
        eprintln!("no code entered; nothing stored");
        return ExitCode::FAILURE;
    };
    if let Some(got) = &pasted_state
        && *got != state
    {
        eprintln!("state mismatch — that code is from a different login attempt; start over");
        return ExitCode::FAILURE;
    }

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("failed to start async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cred = match runtime.block_on(oauth::exchange_code(
        &code,
        pasted_state.as_deref(),
        &pkce,
        &args.account,
    )) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("login failed: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    match store::save(&dir, &cred) {
        Ok(path) => {
            println!(
                "\nstored anthropic account \"{}\" -> {}",
                args.account,
                path.display()
            );
            if cred.refresh_token().is_none() {
                println!(
                    "warning: no refresh token was issued, so this credential cannot be \
                     kept alive and will stop working when it expires"
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("failed to save credential: {e}");
            ExitCode::FAILURE
        }
    }
}

fn serve(args: cli::ServeArgs) -> ExitCode {
    let config_path = args.config.unwrap_or_else(config::default_config_path);

    let mut cfg = match config::load(&config_path) {
        Ok(cfg) => cfg,
        Err(config::ConfigError::NotFound(path)) => {
            eprintln!(
                "No config at {}.\n\nWrite one like this:\n\n{}",
                path.display(),
                config::SAMPLE_CONFIG
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(addr) = args.listen {
        if !addr.ip().is_loopback() {
            eprintln!("--listen must be a loopback address, got {addr}");
            return ExitCode::FAILURE;
        }
        cfg.listen = addr;
    }
    if args.no_warm {
        cfg.warming.enabled = false;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("failed to start async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run(cfg)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cfg: config::Config) -> anyhow::Result<()> {
    let listen = cfg.listen;
    let logs_dir = cfg.logs.dir.clone();
    let warming_enabled = cfg.warming.enabled;

    let (writer, writer_join) = eventlog::spawn_event_writer(logs_dir);
    let app = state::AppState::new(cfg, writer.clone())?;

    let warmer_handle = if warming_enabled {
        Some(tokio::spawn(warmer::run(app.clone())))
    } else {
        None
    };
    let flusher_handle = tokio::spawn(flush::run(app.clone()));
    // Only does anything when the pool holds credentials from `switchboard
    // login`; imported ones are deliberately left to expire.
    let refresher_handle = tokio::spawn(refresher::run(app.clone()));

    let router = proxy::router(app.clone());
    let listener = tokio::net::TcpListener::bind(listen).await.map_err(|e| {
        anyhow::anyhow!("failed to bind {listen} ({e}); is switchboard already running?")
    })?;
    tracing::info!(%listen, warming = warming_enabled, "switchboard listening");

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // Stop background tasks, then end + flush every live session and drain the
    // writer before exit so nothing buffered is lost.
    if let Some(handle) = warmer_handle {
        handle.abort();
    }
    flusher_handle.abort();
    refresher_handle.abort();
    flush::shutdown_flush(&app);
    writer.barrier().await;
    writer.shutdown();
    let _ = tokio::task::spawn_blocking(move || writer_join.join()).await;
    tracing::info!("switchboard stopped");
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutdown signal received");
}

fn run_stats(args: cli::StatsArgs) -> ExitCode {
    let logs_dir = args.logs_dir.unwrap_or_else(default_logs_dir);
    match stats::run_stats(&logs_dir, args.json) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_status(args: cli::StatusArgs) -> ExitCode {
    let url = format!("http://{}/status", args.addr);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("failed to start async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let body = runtime.block_on(async {
        reqwest::Client::new()
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await
    });
    match body {
        Ok(text) => {
            // Pretty-print if it parses as JSON; otherwise echo.
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or(text)),
                Err(_) => println!("{text}"),
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("failed to query {url}: {e}\n(is switchboard running?)");
            ExitCode::FAILURE
        }
    }
}

/// A coarse "3h 20m" / "12m" / "expired" for a seconds-remaining count.
fn format_duration(secs: f64) -> String {
    if secs <= 0.0 {
        return "expired".into();
    }
    let (h, m) = ((secs / 3600.0) as u64, ((secs % 3600.0) / 60.0) as u64);
    if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

/// Resolve the logs directory when not given: from the config if present, else
/// the built-in default.
fn default_logs_dir() -> PathBuf {
    config::load(&config::default_config_path())
        .map(|c| c.logs.dir)
        .unwrap_or_else(|_| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".switchboard")
                .join("logs")
        })
}

/// `switchboard accounts …` — inspect and manage managed credentials.
fn run_accounts(args: cli::AccountsArgs) -> ExitCode {
    use switchboard::auth::store::{self, Credential, Provider, Secret};

    let dir = args.dir.clone().unwrap_or_else(|| {
        // Prefer the configured directory so the CLI and the daemon agree.
        config::load(&config::default_config_path())
            .map(|c| c.accounts.dir)
            .unwrap_or_else(|_| store::default_auth_dir())
    });
    let provider_of = |p: cli::ProviderArg| match p {
        cli::ProviderArg::Anthropic => Provider::Anthropic,
        cli::ProviderArg::Openai => Provider::Openai,
    };

    match args.command {
        cli::AccountsCommand::List { json } => {
            let creds = store::load_all(&dir);
            if json {
                let rows: Vec<_> = creds
                    .iter()
                    .map(|c| {
                        serde_json::json!({
                            "provider": c.provider.as_str(),
                            "account": c.account,
                            "kind": match c.secret {
                                Secret::ApiKey(_) => "api_key",
                                Secret::OAuth { .. } => "oauth",
                            },
                            "subscription": c.subscription,
                            "origin": match c.origin {
                                store::Origin::Imported => "imported",
                                store::Origin::Login => "login",
                            },
                            "refreshable": c.is_refreshable(),
                            "expires_in_sec": c.expires_in(state::unix_now()).map(f64::round),
                            "expired": c.is_expired(state::unix_now()),
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rows).unwrap_or_default()
                );
                return ExitCode::SUCCESS;
            }
            if creds.is_empty() {
                println!("No accounts in {}.", dir.display());
                println!("Add one with:  switchboard accounts import claude-code work");
                return ExitCode::SUCCESS;
            }
            // Live quota lives in the running daemon, not on disk; point at
            // /status rather than printing zeros that look like real data.
            println!(
                "{:<10} {:<14} {:<8} {:<10} {:<9} {:<10} STATE",
                "PROVIDER", "ACCOUNT", "KIND", "SUB", "ORIGIN", "EXPIRES"
            );
            let now = state::unix_now();
            let mut any_dying = false;
            for c in &creds {
                let expired = c.is_expired(now);
                any_dying |= expired || (!c.is_refreshable() && c.expires_in(now).is_some());
                println!(
                    "{:<10} {:<14} {:<8} {:<10} {:<9} {:<10} {}",
                    c.provider.as_str(),
                    c.account,
                    match c.secret {
                        Secret::ApiKey(_) => "api_key",
                        Secret::OAuth { .. } => "oauth",
                    },
                    c.subscription.as_deref().unwrap_or("-"),
                    match c.origin {
                        store::Origin::Imported => "imported",
                        store::Origin::Login => "login",
                    },
                    c.expires_in(now).map_or("never".into(), format_duration),
                    if expired { "expired" } else { "ok" },
                );
            }
            if any_dying {
                // The distinction that actually matters day to day: an imported
                // credential dies for good in a few hours, a login one renews.
                println!(
                    "\nOnly `login` credentials are refreshed; imported ones expire for good.\
                     \nMake one durable with:  switchboard login anthropic --account <label>"
                );
            }
            println!("\nLive 5h/7d usage is tracked by the running daemon: switchboard status");
            ExitCode::SUCCESS
        }

        cli::AccountsCommand::Import { source, account } => {
            let (blob, parsed) = match source {
                cli::ImportSource::ClaudeCode => (
                    store::read_claude_code_keychain(),
                    store::import_claude_code as fn(&serde_json::Value, &str) -> Option<Credential>,
                ),
                cli::ImportSource::Codex => (
                    store::read_codex_auth(),
                    store::import_codex as fn(&serde_json::Value, &str) -> Option<Credential>,
                ),
            };
            let Some(blob) = blob else {
                eprintln!(
                    "could not read that CLI's credentials — is it logged in on this machine?"
                );
                return ExitCode::FAILURE;
            };
            let Some(cred) = parsed(&blob, &account) else {
                eprintln!("credentials found but not in the expected shape; nothing imported");
                return ExitCode::FAILURE;
            };
            match store::save(&dir, &cred) {
                Ok(path) => {
                    println!(
                        "imported {} account \"{}\" -> {}",
                        cred.provider.as_str(),
                        account,
                        path.display()
                    );
                    if cred.refresh_token().is_none() {
                        println!(
                            "note: no refresh token in the source; this credential \
                             will stop working when it expires"
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("failed to save credential: {e}");
                    ExitCode::FAILURE
                }
            }
        }

        cli::AccountsCommand::Add {
            provider,
            account,
            key,
            stdin,
        } => {
            let key = match (key, stdin) {
                (Some(k), _) => k,
                (None, true) => {
                    let mut buf = String::new();
                    if std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf).is_err() {
                        eprintln!("failed to read the key from stdin");
                        return ExitCode::FAILURE;
                    }
                    buf.trim().to_string()
                }
                (None, false) => {
                    eprintln!("supply the key with --key <KEY> or pipe it via --stdin");
                    return ExitCode::FAILURE;
                }
            };
            if key.is_empty() {
                eprintln!("the key is empty; nothing stored");
                return ExitCode::FAILURE;
            }
            let cred = Credential {
                provider: provider_of(provider),
                account: account.clone(),
                secret: Secret::ApiKey(key),
                subscription: None,
                // An API key does not expire and is never refreshed.
                origin: store::Origin::Imported,
            };
            match store::save(&dir, &cred) {
                Ok(path) => {
                    println!(
                        "stored {} account \"{}\" -> {}",
                        cred.provider.as_str(),
                        account,
                        path.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("failed to save credential: {e}");
                    ExitCode::FAILURE
                }
            }
        }

        cli::AccountsCommand::Remove { provider, account } => {
            match store::delete(&dir, provider_of(provider), &account) {
                Ok(()) => {
                    println!(
                        "removed {} account \"{}\"",
                        provider_of(provider).as_str(),
                        account
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("failed to remove: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
