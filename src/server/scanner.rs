//! Walks libraries, plans each changed file and queues jobs.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use walkdir::WalkDir;

use super::Shared;
use super::db::{Fingerprint, NewJob, now};
use super::swap::{TMP_SUFFIX, final_path};
use crate::config::server::LibraryConfig;
use crate::media::plan::{Decision, OriginalLanguage, PlanInput, plan};
use crate::media::probe::probe;
use crate::protocol::{ScanEntry, ScanRequest};

/// Meta key set once a full scan has walked every library root.
pub const INITIAL_SCAN_KEY: &str = "initial_scan_done";

pub async fn scan(state: &Shared, req: &ScanRequest) -> Result<Vec<ScanEntry>> {
    let _guard = state.scan_lock.lock().await;
    let targets: Vec<(LibraryConfig, PathBuf)> = match &req.path {
        Some(p) => match state.library_for(p) {
            Some(lib) => vec![(lib.clone(), PathBuf::from(p))],
            None => bail!("{p} is not inside any configured library"),
        },
        None => state.rt.cfg.libraries.iter().map(|l| (l.clone(), l.path.clone())).collect(),
    };
    let concurrency = state.rt.cfg.scan.probe_concurrency.max(1);
    let mut out = Vec::new();
    // A missing root (e.g. an unmounted share) must not count as a completed initial scan.
    let mut every_root = req.path.is_none() && !req.dry_run;
    for (lib, root) in targets {
        every_root &= tokio::fs::metadata(&root).await.is_ok_and(|m| m.is_dir());
        let files = list_files(state, &lib, root).await?;
        let lib = &lib;
        let entries = futures_util::stream::iter(files)
            .map(move |file| async move { evaluate(state, lib, &file, req).await })
            .buffered(concurrency)
            .filter_map(std::future::ready)
            .collect::<Vec<_>>()
            .await;
        out.extend(entries);
    }
    // Deferred files (e.g. arr unreachable) were not planned, so the startup scan must run again.
    every_root &= out.iter().all(|e| e.outcome != "deferred");
    if every_root && let Err(e) = state.db.set_meta(INITIAL_SCAN_KEY, &now().to_string()) {
        tracing::error!("database: {e:#}");
    }
    Ok(out)
}

async fn list_files(state: &Shared, lib: &LibraryConfig, root: PathBuf) -> Result<Vec<PathBuf>> {
    let cfg = &state.rt.cfg;
    let skip_dirs = [cfg.library_staging(lib), cfg.library_trash(lib)];
    let exts: Vec<String> = cfg.scan.extensions.iter().map(|e| e.trim_start_matches('.').to_lowercase()).collect();
    let exclude: Vec<String> = cfg.scan.exclude.iter().map(|e| e.to_lowercase()).collect();
    let skip_hidden = cfg.scan.skip_hidden;
    tokio::task::spawn_blocking(move || {
        let wanted = |p: &Path| {
            let ext_ok = p
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .is_some_and(|e| exts.contains(&e));
            let s = p.to_string_lossy().to_lowercase();
            ext_ok && !s.contains(TMP_SUFFIX) && !exclude.iter().any(|x| s.contains(x.as_str()))
        };
        WalkDir::new(&root)
            .follow_links(true)
            .into_iter()
            .filter_entry(|e| !((skip_hidden && is_hidden(e)) || skip_dirs.iter().any(|d| e.path().starts_with(d))))
            .filter_map(|e| match e {
                Ok(e) => Some(e),
                Err(err) => {
                    tracing::warn!("scan: {err}");
                    None
                }
            })
            // Symlinked files are skipped: the original could not be kept in trash.
            .filter(|e| e.file_type().is_file() && !e.path_is_symlink() && wanted(e.path()))
            .map(|e| e.into_path())
            .collect()
    })
    .await
    .context("scan task panicked")
}

/// Dot-named entries below the walk root. The root itself is always walked.
fn is_hidden(e: &walkdir::DirEntry) -> bool {
    e.depth() > 0 && e.file_name().to_string_lossy().starts_with('.')
}

/// True when the job would write to a different, already existing file.
fn occupied(source: &Path, ext: &str) -> bool {
    let target = final_path(source, ext);
    target != source && target.exists()
}

fn entry(path: &str, outcome: &str, details: Vec<String>) -> Option<ScanEntry> {
    Some(ScanEntry { path: path.to_string(), outcome: outcome.to_string(), details })
}

/// Plans one file. Returns None for files that were already evaluated and have not changed.
pub async fn evaluate(
    state: &Shared,
    lib: &LibraryConfig,
    path: &Path,
    req: &ScanRequest,
) -> Option<ScanEntry> {
    let p = path.to_string_lossy().to_string();
    let db = &state.db;
    let fp = Fingerprint::of(path).ok()?;
    let report = |r: Result<()>| {
        if let Err(e) = r {
            tracing::error!("database: {e:#}");
        }
    };
    let min_age = state.rt.cfg.scan.min_file_age_secs as i64;
    if now() - fp.mtime < min_age {
        return entry(&p, "too-new", vec![format!("modified less than {min_age}s ago")]);
    }
    if !req.force && db.file_status(&p).ok().flatten().is_some_and(|(old, _)| old == fp) {
        return None;
    }
    if !req.force && db.failed_with(&p, fp).unwrap_or(false) {
        return None;
    }
    if !req.dry_run && db.cancel_stale_pending(&p, fp).unwrap_or(false) {
        tracing::info!(path = %p, "source changed since it was queued; planning again");
    }
    if db.has_active_job(&p).unwrap_or(true) {
        return entry(&p, "active", vec![]);
    }
    // Not recorded: removing the other links changes neither size nor mtime.
    if let Some(n) = state.held_by_hardlinks(lib, path) {
        return entry(&p, "hardlinked", vec![format!("{n} hard links; processed once the other copies are gone")]);
    }
    let info = match probe(&state.rt.cfg.ffprobe_path, path).await {
        Ok(i) => i,
        Err(e) => {
            if !req.dry_run {
                report(db.record_file(&p, fp, "error", Some(&format!("{e:#}"))));
            }
            return entry(&p, "error", vec![format!("{e:#}")]);
        }
    };
    let (original, arr_id) = original_for(state, lib, &p).await;
    let profile = state.rt.profiles.get(&lib.profile)?;
    let source_ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let input = PlanInput {
        info: &info,
        profile,
        original: &original,
        langs: &state.langs,
        processed_tag: &state.rt.cfg.processed_tag,
        source_ext: &source_ext,
    };
    match plan(&input) {
        Decision::Skip { reason, transient } => {
            if !transient && !req.dry_run {
                report(db.record_file(&p, fp, "skipped", Some(&reason)));
            }
            entry(&p, if transient { "deferred" } else { "skip" }, vec![reason])
        }
        Decision::Job(job) if occupied(path, &job.output_extension) => {
            let reason = format!("output name {} already exists", final_path(path, &job.output_extension).display());
            if !req.dry_run {
                report(db.record_file(&p, fp, "skipped", Some(&reason)));
            }
            entry(&p, "skip", vec![reason])
        }
        Decision::Job(job) if req.dry_run => entry(&p, "would-queue", job.summary),
        Decision::Job(job) => {
            let target = final_path(path, &job.output_extension).to_string_lossy().into_owned();
            let new = NewJob { path: &p, library: &lib.name, arr_id, plan: &job, source: fp, duration: info.duration_secs, target: &target };
            match db.insert_job(&new) {
                Ok(Some(id)) => {
                    tracing::info!(id, path = %p, "queued: {}", job.summary.join("; "));
                    entry(&p, "queued", job.summary)
                }
                Ok(None) => entry(&p, "active", vec![format!("another job already writes to {target}")]),
                Err(e) => entry(&p, "error", vec![format!("{e:#}")]),
            }
        }
    }
}

/// Original language for a file, and the arr item id used for rescans.
async fn original_for(state: &Shared, lib: &LibraryConfig, path: &str) -> (OriginalLanguage, Option<i64>) {
    let Some(client) = lib.arr.as_ref().and_then(|name| state.arrs.get(name)) else {
        return (OriginalLanguage::Unknown, None);
    };
    match client.lookup(path).await {
        Err(e) => (OriginalLanguage::Unavailable(e), None),
        Ok(Some(item)) => (item.original, Some(item.id)),
        Ok(None) => (OriginalLanguage::Unknown, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_entries_below_root_are_detected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".media");
        for f in ["a.mkv", "._a.mkv", ".Trash-1000/b.mkv", "Show/c.mkv"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        }
        let mut kept: Vec<String> = WalkDir::new(&root)
            .into_iter()
            .filter_entry(|e| !is_hidden(e))
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        kept.sort();
        assert_eq!(kept, ["a.mkv", "c.mkv"]);
    }
}
