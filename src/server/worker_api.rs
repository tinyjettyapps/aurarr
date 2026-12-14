//! Endpoints workers use: claim, heartbeat, transfer, complete, fail.
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::api::{ApiError, ApiResult};
use super::db::{Fingerprint, JobRow};
use super::{Shared, finalize, part_path};
use crate::config::server::LibraryConfig;
use crate::protocol::{Assignment, ClaimRequest, Complete, Fail, Heartbeat, HeartbeatReply};

/// Read size for serving sources; the 64 KiB default costs a syscall per small chunk.
const TRANSFER_CHUNK: usize = 1 << 20;

/// Unpredictable token identifying one claim of a job.
fn new_lease() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let part = || {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u64(n);
        h.finish()
    };
    format!("{:016x}{:016x}", part(), part())
}

fn conflict(msg: &str) -> ApiError {
    ApiError(StatusCode::CONFLICT, msg.to_string())
}

fn leased(s: &Shared, id: i64, lease: &str) -> ApiResult<JobRow> {
    s.db.leased_job(id, lease)?.ok_or_else(|| conflict("lease is no longer valid"))
}

/// Headroom kept free beyond a job's own files.
const SPACE_MARGIN: u64 = 1 << 30;
static LAST_SPACE_WARNING: AtomicU64 = AtomicU64::new(0);

/// Why the job cannot run now for lack of disk: the worker's scratch needs the source and an
/// output of up to the same size, the library's staging folder needs the output.
fn short_of_space(s: &Shared, lib: &LibraryConfig, job: &JobRow, req: &ClaimRequest) -> Option<String> {
    let size = job.source.size;
    let staging = s.rt.cfg.library_staging(lib);
    let worker_need = size.saturating_mul(2).saturating_add(SPACE_MARGIN);
    let server_need = size.saturating_add(SPACE_MARGIN);
    match (req.scratch_free, crate::disk::available_space(&staging)) {
        (Some(free), _) if free < worker_need => Some(format!("worker scratch has {free} bytes free, needs {worker_need}")),
        (_, Some(free)) if free < server_need => Some(format!("{} has {free} bytes free, needs {server_need}", staging.display())),
        _ => None,
    }
}

/// Logs at most every ten minutes, since every poll of an idle worker would repeat it.
fn warn_space(id: i64, worker: &str, why: &str) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let last = LAST_SPACE_WARNING.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= 600 && LAST_SPACE_WARNING.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        tracing::warn!(id, worker, "not enough disk space to start the job: {why}");
    }
}

fn source_unchanged(job: &JobRow) -> bool {
    Fingerprint::of(std::path::Path::new(&job.path)).is_ok_and(|fp| fp == job.source)
}

pub async fn claim(State(s): State<Shared>, Json(req): Json<ClaimRequest>) -> ApiResult<Response> {
    let cfg = &s.rt.cfg;
    for job in s.db.pending_jobs(&req.accepts)? {
        let encoder = match &job.plan.video {
            None => None,
            Some(v) => match s.rt.encoders.select(&v.targets, v.ten_bit, v.allow_software, &req.encoders) {
                Some(e) => Some(e),
                None => continue,
            },
        };
        let Some(lib) = s.library(&job.library) else {
            s.db.set_status(job.id, None, "cancelled", Some("library is no longer configured"))?;
            continue;
        };
        if !source_unchanged(&job) {
            s.db.set_status(job.id, None, "cancelled", Some("source changed or missing before start"))?;
            continue;
        }
        // The next scan after the other links are gone queues it again.
        if let Some(n) = s.held_by_hardlinks(lib, std::path::Path::new(&job.path)) {
            s.db.set_status(job.id, None, "cancelled", Some(&format!("source has {n} hard links")))?;
            continue;
        }
        if let Some(why) = short_of_space(&s, lib, &job, &req) {
            warn_space(job.id, &req.worker, &why);
            continue;
        }
        let lease = new_lease();
        if !s.db.start_job(job.id, &req.worker, &lease, cfg.lease_secs, encoder.as_ref())? {
            continue;
        }
        let staging = s.staging_path(&job, &lease).context("library vanished")?;
        tracing::info!(id = job.id, worker = %req.worker, encoder = ?encoder.as_ref().map(|e| &e.name), "job claimed");
        let assignment = Assignment {
            job_id: job.id,
            lease,
            plan: job.plan,
            encoder,
            source_path: job.path,
            staging_path: staging.to_string_lossy().into_owned(),
            source_size: job.source.size,
            duration_secs: job.duration,
            heartbeat_secs: (cfg.lease_secs / 4).max(1),
        };
        return Ok(Json(assignment).into_response());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn heartbeat(State(s): State<Shared>, Path(id): Path<i64>, Json(hb): Json<Heartbeat>) -> ApiResult<Json<HeartbeatReply>> {
    let Some(job) = s.db.leased_job(id, &hb.lease)? else {
        return Ok(Json(HeartbeatReply { cancel: true }));
    };
    if !source_unchanged(&job) {
        tracing::warn!(id, "source changed during processing; cancelling");
        s.db.set_status(id, Some(&hb.lease), "cancelled", Some("source changed during processing"))?;
        s.remove_staged(&job, &hb.lease);
        return Ok(Json(HeartbeatReply { cancel: true }));
    }
    let alive = s.db.heartbeat(id, &hb.lease, hb.progress, &hb.stage, s.rt.cfg.lease_secs)?;
    Ok(Json(HeartbeatReply { cancel: !alive }))
}

#[derive(Deserialize)]
pub struct LeaseQuery {
    lease: String,
}

/// Serves the source file (with Range support) to the worker holding the lease.
pub async fn source(State(s): State<Shared>, Path(id): Path<i64>, Query(q): Query<LeaseQuery>, req: Request) -> ApiResult<Response> {
    let job = leased(&s, id, &q.lease)?;
    let Ok(resp) = ServeFile::new(&job.path).with_buf_chunk_size(TRANSFER_CHUNK).oneshot(req).await;
    Ok(resp.into_response())
}

/// Streams the worker's output into `<staging>.part`.
pub async fn result(State(s): State<Shared>, Path(id): Path<i64>, Query(q): Query<LeaseQuery>, body: Body) -> ApiResult<StatusCode> {
    let job = leased(&s, id, &q.lease)?;
    let staged = s.staging_path(&job, &q.lease).context("library vanished")?;
    let part = part_path(&staged);
    let mut file = tokio::fs::File::create(&part).await.with_context(|| format!("creating {}", part.display()))?;
    let mut stream = body.into_data_stream();
    // A worker that vanishes mid-upload must not pin this handler and its file forever.
    let idle = std::time::Duration::from_secs(s.rt.cfg.lease_secs.max(1));
    loop {
        let chunk = match tokio::time::timeout(idle, stream.next()).await {
            Err(_) => return Err(ApiError(StatusCode::REQUEST_TIMEOUT, "upload stalled".into())),
            Ok(None) => break,
            Ok(Some(chunk)) => chunk.map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("upload interrupted: {e}")))?,
        };
        file.write_all(&chunk).await.with_context(|| format!("writing {}", part.display()))?;
    }
    file.sync_all().await.context("syncing upload")?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn complete(State(s): State<Shared>, Path(id): Path<i64>, Json(c): Json<Complete>) -> ApiResult<StatusCode> {
    // A retry after a lost reply: this lease's result was already accepted.
    if let Some(job) = s.db.job(id)?
        && job.lease.as_deref() == Some(c.lease.as_str())
        && matches!(job.status.as_str(), "finalizing" | "done" | "skipped")
    {
        return Ok(StatusCode::ACCEPTED);
    }
    let job = leased(&s, id, &c.lease)?;
    let staged = s.staging_path(&job, &c.lease).context("library vanished")?;
    let part = part_path(&staged);
    if tokio::fs::try_exists(&part).await.unwrap_or(false) {
        tokio::fs::rename(&part, &staged).await.context("moving upload into place")?;
    }
    let size = tokio::fs::metadata(&staged).await.map(|m| m.len()).ok();
    if size != Some(c.output_size) {
        let msg = format!("staged output size {size:?} does not match reported {}", c.output_size);
        s.db.requeue(id, Some(&c.lease), &msg, s.rt.cfg.max_attempts)?;
        s.remove_staged(&job, &c.lease);
        return Err(conflict(&msg));
    }
    // Durable before the job commits to finalizing: recovery trusts whatever staged file it finds.
    let file = tokio::fs::File::open(&staged).await.context("opening staged output")?;
    file.sync_all().await.context("syncing staged output")?;
    if !s.db.set_status(id, Some(&c.lease), "finalizing", None)? {
        return Err(conflict("lease is no longer valid"));
    }
    tokio::spawn(finalize::run(s.clone(), id));
    Ok(StatusCode::ACCEPTED)
}

pub async fn fail(State(s): State<Shared>, Path(id): Path<i64>, Json(f): Json<Fail>) -> ApiResult<StatusCode> {
    let job = leased(&s, id, &f.lease)?;
    tracing::warn!(id, "worker reported failure: {}", f.error);
    s.db.requeue(id, Some(&f.lease), &f.error, s.rt.cfg.max_attempts)?;
    s.remove_staged(&job, &f.lease);
    Ok(StatusCode::NO_CONTENT)
}
