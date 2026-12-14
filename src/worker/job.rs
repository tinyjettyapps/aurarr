//! Runs one assignment: fetch, process, return, while heartbeating.
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use tokio_util::sync::CancellationToken;

use super::Ctx;
use super::ffmpeg;
use crate::config::worker::Transport;
use crate::media::command;
use crate::paths::map_path;
use crate::protocol::{Assignment, Complete, Fail, Heartbeat};

/// Prefix of per-job scratch folders; anything with it is removed at worker start.
pub const SCRATCH_PREFIX: &str = "job-";

/// Progress shared with the heartbeat task.
#[derive(Default)]
struct Status {
    progress: Arc<AtomicU64>,
    stage: Mutex<&'static str>,
}

impl Status {
    fn set_stage(&self, stage: &'static str) {
        if let Ok(mut s) = self.stage.lock() {
            *s = stage;
        }
    }
}

/// Runs a job and reports the outcome. Returns false when the job failed on this worker.
pub async fn process(ctx: &Ctx, a: Assignment) -> bool {
    let id = a.job_id;
    tracing::info!(id, path = %a.source_path, "starting: {}", a.plan.summary.join("; "));
    let status = Arc::new(Status::default());
    let cancel = CancellationToken::new();
    let beat = tokio::spawn(heartbeat_loop(ctx.client.clone(), a.clone(), status.clone(), cancel.clone()));

    let scratch = ctx.cfg.scratch_dir.join(format!("{SCRATCH_PREFIX}{id}-{}", a.lease));
    let result = execute(ctx, &a, &scratch, &status, &cancel).await;
    beat.abort();
    remove_scratch(&scratch).await;

    let (reported, ok) = match result {
        _ if cancel.is_cancelled() => {
            tracing::warn!(id, "cancelled by server");
            (Ok(()), true)
        }
        Ok(output_size) => {
            tracing::info!(id, output_size, "finished; handing back to server");
            (ctx.client.complete(id, &Complete { lease: a.lease.clone(), output_size }).await, true)
        }
        Err(e) => {
            tracing::error!(id, "failed: {e:#}");
            (ctx.client.fail(id, &Fail { lease: a.lease.clone(), error: format!("{e:#}") }).await, false)
        }
    };
    if let Err(e) = reported {
        tracing::error!(id, "reporting result: {e:#}");
    }
    ok
}

/// Removes a scratch folder, retrying while files are still being released (Windows).
pub async fn remove_scratch(dir: &Path) {
    for attempt in 1..=5 {
        match tokio::fs::remove_dir_all(dir).await {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) if attempt == 5 => tracing::warn!(dir = %dir.display(), "removing scratch: {e}"),
            Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
}

async fn heartbeat_loop(client: super::ServerClient, a: Assignment, status: Arc<Status>, cancel: CancellationToken) {
    let every = Duration::from_secs(a.heartbeat_secs.max(1));
    loop {
        tokio::time::sleep(every).await;
        let hb = Heartbeat {
            lease: a.lease.clone(),
            progress: f64::from_bits(status.progress.load(Ordering::Relaxed)),
            stage: status.stage.lock().map(|s| s.to_string()).unwrap_or_default(),
        };
        match client.heartbeat(a.job_id, &hb).await {
            Ok(r) if r.cancel => {
                cancel.cancel();
                return;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(id = a.job_id, "heartbeat failed: {e:#}"),
        }
    }
}

/// Runs `fut` unless the job is cancelled first.
async fn unless_cancelled<T>(cancel: &CancellationToken, fut: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::select! {
        r = fut => r,
        _ = cancel.cancelled() => bail!("cancelled"),
    }
}

/// Produces the output and returns its size. For http transport the output is uploaded.
async fn execute(ctx: &Ctx, a: &Assignment, scratch: &Path, status: &Status, cancel: &CancellationToken) -> Result<u64> {
    let ext = &a.plan.output_extension;
    let idle = Duration::from_secs(ctx.cfg.transfer_idle_secs.max(1));
    let (input, output): (PathBuf, PathBuf) = match ctx.cfg.transport {
        Transport::Http => {
            tokio::fs::create_dir_all(scratch).await?;
            let src_ext = Path::new(&a.source_path).extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
            let input = scratch.join(format!("source.{src_ext}"));
            status.set_stage("downloading");
            unless_cancelled(cancel, ctx.client.download(a.job_id, &a.lease, &input, a.source_size, idle)).await?;
            (input, scratch.join(format!("output.{ext}")))
        }
        Transport::Direct => (
            PathBuf::from(map_path(&a.source_path, &ctx.cfg.path_map)),
            PathBuf::from(map_path(&a.staging_path, &ctx.cfg.path_map)),
        ),
    };
    status.set_stage("processing");
    let args = command::build(&a.plan, a.encoder.as_ref(), &input, &output);
    tracing::debug!(id = a.job_id, ?args, "ffmpeg");
    let stall = std::time::Duration::from_secs(ctx.cfg.ffmpeg_stall_secs);
    ffmpeg::run(&ctx.cfg.ffmpeg_path, args, a.duration_secs, status.progress.clone(), stall, cancel).await?;
    let size = tokio::fs::metadata(&output).await?.len();
    if ctx.cfg.transport == Transport::Http {
        status.set_stage("uploading");
        unless_cancelled(cancel, ctx.client.upload(a.job_id, &a.lease, &output, idle)).await?;
    }
    Ok(size)
}
