mod arr;
mod cli;
mod config;
mod disk;
mod jellyfin;
mod lang;
mod media;
mod paths;
mod protocol;
mod server;
mod worker;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use config::{Config, ServerRuntime};
use protocol::ScanRequest;

/// Distributed media cleanup and transcoding for arr + Jellyfin libraries.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the roles (server and/or worker) enabled in the config.
    Run {
        #[arg(short, long, default_value = "config.json")]
        config: PathBuf,
    },
    /// Validate a config file.
    Check {
        #[arg(short, long, default_value = "config.json")]
        config: PathBuf,
    },
    /// Print the config JSON Schema.
    Schema,
    /// Show what would be done to one file, without changing it.
    Plan {
        file: PathBuf,
        #[arg(short, long, default_value = "config.json")]
        config: PathBuf,
        /// Profile to use instead of the file's library profile.
        #[arg(long)]
        profile: Option<String>,
        /// Original language to assume instead of asking the arr (name or code).
        #[arg(long)]
        original_lang: Option<String>,
    },
    /// Test which encoders work on this machine.
    Encoders {
        #[arg(short, long)]
        config: Option<PathBuf>,
        #[arg(long)]
        ffmpeg: Option<String>,
    },
    /// Ask the server to scan its libraries, or one path.
    Scan {
        #[arg(short, long, default_value = "config.json")]
        config: PathBuf,
        /// Server-side file or folder to scan.
        #[arg(long)]
        path: Option<String>,
        /// Plan only; queue nothing.
        #[arg(long)]
        dry_run: bool,
        /// Re-evaluate files that were already evaluated.
        #[arg(long)]
        force: bool,
    },
    /// List recent jobs.
    Jobs {
        #[arg(short, long, default_value = "config.json")]
        config: PathBuf,
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Show space saved by finished jobs.
    Stats {
        #[arg(short, long, default_value = "config.json")]
        config: PathBuf,
        /// Also list this many recently finished jobs.
        #[arg(long, default_value_t = 0)]
        jobs: u32,
    },
}

fn init_logging(level: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    // No colour codes when logs go to a file, `docker logs` or the macOS/Windows service log.
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stdout());
    tracing_subscriber::fmt().with_env_filter(filter).with_ansi(ansi).init();
}

async fn run(config: PathBuf) -> Result<()> {
    let cfg = Config::load(&config)?;
    init_logging(&cfg.log_level);
    let mut roles = tokio::task::JoinSet::new();
    if let Some(server) = cfg.server {
        let rt = ServerRuntime::new(server)?;
        roles.spawn(server::run(rt));
    }
    if let Some(w) = cfg.worker {
        roles.spawn(worker::run(w));
    }
    tokio::select! {
        r = roles.join_next() => r.context("no roles configured")?.context("role panicked")?,
        _ = shutdown_signal() => {
            tracing::info!("shutting down");
            Ok(())
        }
    }
}

/// Ctrl-C, or SIGTERM on Unix (`docker stop`, systemd).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Run { config } => run(config).await,
        Cmd::Check { config } => {
            let cfg = Config::load(&config)?;
            let roles: Vec<&str> = [cfg.server.as_ref().map(|_| "server"), cfg.worker.as_ref().map(|_| "worker")]
                .into_iter()
                .flatten()
                .collect();
            println!("config ok; roles: {}", roles.join(", "));
            Ok(())
        }
        Cmd::Schema => {
            println!("{}", Config::schema_json());
            Ok(())
        }
        Cmd::Plan { file, config, profile, original_lang } => {
            init_logging("warn");
            cli::plan_file(&config, &file, profile, original_lang).await
        }
        Cmd::Encoders { config, ffmpeg } => {
            init_logging("info");
            cli::encoders(config.as_deref(), ffmpeg).await
        }
        Cmd::Scan { config, path, dry_run, force } => cli::scan(&config, ScanRequest { path, dry_run, force }).await,
        Cmd::Jobs { config, status, limit } => cli::jobs(&config, status, limit).await,
        Cmd::Stats { config, jobs } => cli::stats(&config, jobs).await,
    }
}
