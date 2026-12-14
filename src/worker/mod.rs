pub mod client;
pub mod ffmpeg;
pub mod job;
mod transfer;

use std::sync::Arc;
use std::time::Duration;

use std::process::Stdio;

use anyhow::{Context, Result, ensure};

pub use client::ServerClient;

use crate::config::WorkerConfig;
use crate::config::worker::{JobKind, Transport};
use crate::media::detect::detect;
use crate::protocol::ClaimRequest;

pub struct Ctx {
    pub cfg: WorkerConfig,
    pub client: ServerClient,
    pub claim: ClaimRequest,
}

/// Runs the worker until the process exits.
pub async fn run(cfg: WorkerConfig) -> Result<()> {
    let ffmpeg_ok = tokio::process::Command::new(&cfg.ffmpeg_path)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success());
    ensure!(ffmpeg_ok, "cannot run ffmpeg at '{}'; set worker.ffmpeg_path", cfg.ffmpeg_path);
    let encoders = match cfg.accepts.contains(&JobKind::Encode) {
        true => detect(&cfg.ffmpeg_path, cfg.encoders.as_deref()).await?,
        false => vec![],
    };
    if cfg.accepts.contains(&JobKind::Encode) && encoders.is_empty() {
        tracing::warn!("no working encoders found; only remux jobs will be taken");
    }
    std::fs::create_dir_all(&cfg.scratch_dir).with_context(|| format!("creating {}", cfg.scratch_dir.display()))?;
    sweep_scratch(&cfg.scratch_dir).await;
    let claim = ClaimRequest { worker: cfg.name.clone(), accepts: cfg.accepts.clone(), encoders, transport: cfg.transport, scratch_free: None };
    let ctx = Arc::new(Ctx { client: ServerClient::new(&cfg.server_url, &cfg.token)?, cfg, claim });
    tracing::info!(
        name = %ctx.cfg.name,
        server = %ctx.cfg.server_url,
        encoders = ?ctx.claim.encoders.iter().map(|e| &e.name).collect::<Vec<_>>(),
        "worker started"
    );
    let mut slots = tokio::task::JoinSet::new();
    for _ in 0..ctx.cfg.max_jobs {
        slots.spawn(slot(ctx.clone()));
    }
    while let Some(r) = slots.join_next().await {
        r.context("worker slot panicked")?;
    }
    Ok(())
}

async fn slot(ctx: Arc<Ctx>) {
    let idle = Duration::from_secs(ctx.cfg.poll_secs.max(1));
    let mut failures = 0u32;
    loop {
        let mut claim = ctx.claim.clone();
        if ctx.cfg.transport == Transport::Http {
            claim.scratch_free = crate::disk::available_space(&ctx.cfg.scratch_dir);
        }
        match ctx.client.claim(&claim).await {
            Ok(Some(a)) => match job::process(&ctx, a).await {
                true => failures = 0,
                false => {
                    // Exponential back-off so a broken setup does not burn through the whole queue.
                    failures = (failures + 1).min(6);
                    let wait = idle * 2u32.pow(failures - 1);
                    tracing::warn!(secs = wait.as_secs(), "job failed; pausing before the next claim");
                    tokio::time::sleep(wait).await;
                }
            },
            Ok(None) => tokio::time::sleep(idle).await,
            Err(e) => {
                tracing::warn!("claim failed: {e:#}");
                tokio::time::sleep(idle).await;
            }
        }
    }
}

/// Removes job folders left by a previous run of this worker.
async fn sweep_scratch(dir: &std::path::Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else { return };
    while let Ok(Some(e)) = entries.next_entry().await {
        if e.file_name().to_string_lossy().starts_with(job::SCRATCH_PREFIX) {
            job::remove_scratch(&e.path()).await;
        }
    }
}
