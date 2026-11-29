mod cli;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use switchboard::{config, eventlog, flush, proxy, state, stats, warmer};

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
