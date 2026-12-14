//! Verifies a staged output and swaps it into the library.
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::Shared;
use super::db::{Fingerprint, JobRow, NewJob};
use super::swap::{SwapOutcome, SwapPaths, already_swapped, discard, final_path, remove_output, remove_replaced, swap};
use crate::config::server::LibraryConfig;
use crate::config::worker::JobKind;
use crate::jellyfin::{self, Change};
use crate::media::plan::{TAG_SKIP_ENCODE, drops_tracks, only_minor_changes};
use crate::media::probe::{MediaInfo, probe};
use crate::media::verify::{Verdict, verify};

/// Waits before each retry of a failed finalize. Retries are safe at any point: a finalize
/// interrupted after the swap resumes from the swapped files.
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(30), Duration::from_secs(120)];

pub async fn run(s: Shared, id: i64) {
    let mut waits = RETRY_WAITS.iter();
    loop {
        let Err(e) = finalize(&s, id).await else { return };
        match waits.next() {
            Some(wait) => {
                tracing::warn!(id, "finalize failed, retrying in {}s: {e:#}", wait.as_secs());
                tokio::time::sleep(*wait).await;
            }
            None => return give_up(&s, id, &e),
        }
    }
}

/// A job whose original is untouched goes back to the queue. One that failed after the swap
/// is marked failed: requeueing it would only cancel it as "source changed".
fn give_up(s: &Shared, id: i64, e: &anyhow::Error) {
    tracing::error!(id, "finalize failed: {e:#}");
    let msg = format!("finalize: {e:#}");
    let report = |r: Result<bool>| {
        if let Err(e) = r {
            tracing::error!(id, "database: {e:#}");
        }
    };
    match locate(s, id) {
        Ok(at) if Fingerprint::of(&at.paths.source).ok() == Some(at.job.source) && !already_swapped(&at.paths, at.job.source) => {
            let requeued = s.db.requeue_finalizing(id, &msg, s.rt.cfg.max_attempts);
            if matches!(requeued, Ok(true)) {
                discard(&at.paths, &at.staged);
            }
            report(requeued);
        }
        _ => match s.db.job(id) {
            Ok(Some(job)) if job.status == "finalizing" => report(s.db.set_status(id, None, "failed", Some(&msg))),
            Ok(_) => {}
            Err(e) => tracing::error!(id, "database: {e:#}"),
        },
    }
}

/// Re-runs finalization for jobs interrupted by a restart.
pub fn recover(s: &Shared) {
    match s.db.jobs_with_status("finalizing") {
        Ok(jobs) => {
            for job in jobs {
                tracing::info!(id = job.id, "resuming interrupted finalize");
                tokio::spawn(run(s.clone(), job.id));
            }
        }
        Err(e) => tracing::error!("listing finalizing jobs: {e:#}"),
    }
}

/// Where a finalizing job's files are.
struct Located {
    job: JobRow,
    lib: LibraryConfig,
    staged: PathBuf,
    paths: SwapPaths,
}

fn locate(s: &Shared, id: i64) -> Result<Located> {
    let job = s.db.job(id)?.context("job vanished")?;
    let lease = job.lease.clone().context("job has no lease")?;
    let lib = s.library(&job.library).context("library is no longer configured")?.clone();
    let staged = s.staging_path(&job, &lease).context("library is no longer configured")?;
    let trash_root = s.rt.cfg.library_trash(&lib);
    let paths = SwapPaths::new(Path::new(&job.path), &job.plan.output_extension, &trash_root, &format!("{id}-{lease}"));
    Ok(Located { job, lib, staged, paths })
}

async fn exists(p: &Path) -> bool {
    tokio::fs::try_exists(p).await.unwrap_or(false)
}

async fn finalize(s: &Shared, id: i64) -> Result<()> {
    let Located { job, lib, staged, paths } = locate(s, id)?;
    if job.status != "finalizing" {
        return Ok(());
    }

    let output = match (exists(&staged).await, exists(&paths.tmp).await) {
        (true, _) => staged,
        (false, true) => paths.tmp.clone(),
        (false, false) if exists(&paths.trash_file).await && already_swapped(&paths, job.source) => {
            return complete(s, &job, &lib, &paths).await;
        }
        (false, false) => bail!("staged output is missing; the original is untouched"),
    };
    // Every early exit below records the job's new status before deleting files, so a crash in
    // between never leaves a `finalizing` job that recovery would misread.
    if Fingerprint::of(&paths.source).ok() != Some(job.source) {
        s.db.set_status(id, None, "cancelled", Some("source changed before swap"))?;
        discard(&paths, &output);
        return Ok(());
    }

    let ffprobe = &s.rt.cfg.ffprobe_path;
    let src_info = probe(ffprobe, &paths.source).await.context("probing source")?;
    // A stream copy gives the same output every time, so only an unreadable output (a damaged
    // transfer) or an encode (another encoder may do better) is worth another attempt.
    let (verdict, retry) = match probe(ffprobe, &output).await {
        Ok(out_info) => (check(s, &job, &lib, &src_info, &out_info, &output).await?, job.plan.kind == JobKind::Encode),
        Err(e) => (Verdict::Invalid(format!("output cannot be probed: {e:#}")), true),
    };
    match verdict {
        Verdict::Invalid(msg) => {
            tracing::warn!(id, "output rejected: {msg}");
            let msg = format!("verify: {msg}");
            match retry {
                true => s.db.requeue(id, None, &msg, s.rt.cfg.max_attempts)?,
                false => s.db.set_status(id, None, "failed", Some(&msg))?,
            };
            discard(&paths, &output);
            Ok(())
        }
        Verdict::NotSmaller { source, output: out } => {
            not_smaller(s, &job, &lib, &src_info, source, out)?;
            discard(&paths, &output);
            Ok(())
        }
        Verdict::Ok => replace(s, &job, &lib, &paths, &output).await,
    }
}

/// Swaps a verified output into the library.
async fn replace(s: &Shared, job: &JobRow, lib: &LibraryConfig, paths: &SwapPaths, output: &Path) -> Result<()> {
    // Recorded first so the kept original is purged on schedule whatever happens next.
    s.db.set_trash(job.id, Some(&paths.trash_dir.to_string_lossy()))?;
    let (p, out, fp) = (paths.clone(), output.to_path_buf(), job.source);
    let swapped = tokio::task::spawn_blocking(move || swap(&p, &out, fp)).await.context("swap task panicked")?;
    match swapped {
        Ok(SwapOutcome::Swapped) => complete(s, job, lib, paths).await,
        Ok(SwapOutcome::SourceChanged) => {
            s.db.set_status(job.id, None, "cancelled", Some("source changed before swap"))?;
            s.db.set_trash(job.id, None)?;
            Ok(())
        }
        Err(e) => {
            tracing::error!(id = job.id, "swap failed: {e:#}");
            s.db.set_status(job.id, None, "failed", Some(&format!("swap: {e:#}")))?;
            // If the source changed meanwhile, the trash copy is the only copy of the planned
            // version: keep it for the retention period.
            match Fingerprint::of(&paths.source).ok() == Some(job.source) {
                true => {
                    discard(paths, output);
                    s.db.set_trash(job.id, None)?;
                }
                false => remove_output(paths, output),
            }
            Ok(())
        }
    }
}

async fn check(s: &Shared, job: &JobRow, lib: &LibraryConfig, src: &MediaInfo, out: &MediaInfo, output: &Path) -> Result<Verdict> {
    let size = tokio::fs::metadata(output).await?.len();
    let encoded = job.plan.video.as_ref().and(job.encoder.as_ref()).map(|e| e.codec);
    let min_savings = s.rt.profiles.get(&lib.profile).map(|p| p.video.min_savings_percent).unwrap_or(0.0);
    Ok(verify(src, out, size, &job.plan, encoded, min_savings, &s.rt.cfg.verify))
}

/// The encode did not save enough. Keep the original; queue a remux if tracks still need
/// dropping and the drops are worth a job under the profile's `skip_when_only`.
fn not_smaller(s: &Shared, job: &JobRow, lib: &LibraryConfig, src: &MediaInfo, source: u64, output: u64) -> Result<()> {
    let skip_when_only = s.rt.profiles.get(&lib.profile).map(|p| p.skip_when_only.as_slice()).unwrap_or_default();
    let minor = only_minor_changes(&job.plan.keep, src, skip_when_only);
    let mut reason = format!("encoded size {output} is not smaller enough than source {source}");
    if let Some(why) = &minor {
        reason = format!("{reason}; remux not queued: {why}");
    }
    tracing::info!(id = job.id, "{reason}");
    s.db.set_status(job.id, None, "skipped", Some(&reason))?;
    if minor.is_none() && drops_tracks(&job.plan, src) {
        let mut remux = job.plan.clone();
        remux.kind = JobKind::Remux;
        remux.video = None;
        remux.tag = Some((s.rt.cfg.processed_tag.clone(), TAG_SKIP_ENCODE.into()));
        remux.summary.push("encode was not smaller; dropping tracks only".into());
        let target = final_path(Path::new(&job.path), &remux.output_extension).to_string_lossy().into_owned();
        let new = NewJob {
            path: &job.path,
            library: &job.library,
            arr_id: job.arr_id,
            plan: &remux,
            source: job.source,
            duration: job.duration,
            target: &target,
        };
        s.db.insert_job(&new)?;
    } else {
        s.db.record_file(&job.path, job.source, "skipped", Some(&reason))?;
    }
    Ok(())
}

/// Records the swap, applies trash retention and notifies the arr and Jellyfin.
async fn complete(s: &Shared, job: &JobRow, lib: &LibraryConfig, paths: &SwapPaths) -> Result<()> {
    let p = paths.clone();
    let _ = tokio::task::spawn_blocking(move || remove_replaced(&p)).await;
    let final_str = paths.final_path.to_string_lossy().into_owned();
    if let Ok(fp) = Fingerprint::of(&paths.final_path) {
        s.db.record_file(&final_str, fp, "done", None)?;
        s.db.set_output_size(job.id, fp.size)?;
    }
    s.db.set_trash(job.id, Some(&paths.trash_dir.to_string_lossy()))?;
    s.db.set_status(job.id, None, "done", None)?;
    if lib.retention_days.unwrap_or(s.rt.cfg.retention_days) == 0 {
        let _ = tokio::fs::remove_dir_all(&paths.trash_dir).await;
        s.db.set_trash(job.id, None)?;
    }
    tracing::info!(id = job.id, path = %final_str, "replaced: {}", job.plan.summary.join("; "));
    tokio::spawn(notify(s.clone(), lib.arr.clone(), job.arr_id, paths.source.clone(), paths.final_path.clone()));
    Ok(())
}

async fn notify(s: Shared, arr: Option<String>, arr_id: Option<i64>, source: PathBuf, final_path: PathBuf) {
    if let (Some(name), Some(id)) = (arr, arr_id)
        && let Some(client) = s.arrs.get(&name)
        && (client.config().rescan || client.config().rename)
        && let Err(e) = client.refresh(id).await
    {
        tracing::warn!(arr = %name, "rescan failed: {e:#}");
    }
    if let Some(jf) = &s.rt.cfg.jellyfin {
        let (src, dst) = (source.to_string_lossy(), final_path.to_string_lossy());
        let changes = match source == final_path {
            true => vec![Change::Modified(&dst)],
            false => vec![Change::Deleted(&src), Change::Created(&dst)],
        };
        if let Err(e) = jellyfin::notify(&s.http, jf, &changes).await {
            tracing::warn!("jellyfin notify failed: {e:#}");
        }
    }
}
