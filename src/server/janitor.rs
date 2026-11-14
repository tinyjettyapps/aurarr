//! Periodic housekeeping: expired leases and trash retention.
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use super::Shared;
use super::db::now;

const TICK: Duration = Duration::from_secs(30);
const TRASH_EVERY_TICKS: u32 = 120;

pub async fn run(s: Shared) {
    let mut tick = 0u32;
    loop {
        expire_leases(&s);
        if tick.is_multiple_of(TRASH_EVERY_TICKS) {
            purge_trash(&s).await;
        }
        tick = tick.wrapping_add(1);
        tokio::time::sleep(TICK).await;
    }
}

/// Requeues running jobs whose worker stopped heartbeating, and drops their partial output.
fn expire_leases(s: &Shared) {
    let expired = match s.db.expired_leases() {
        Ok(v) => v,
        Err(e) => return tracing::error!("listing expired leases: {e:#}"),
    };
    for (id, lease) in expired {
        let job = s.db.job(id).ok().flatten();
        match s.db.requeue(id, Some(&lease), "worker stopped responding (lease expired)", s.rt.cfg.max_attempts) {
            Ok(true) => {
                tracing::warn!(id, "lease expired; job requeued");
                if let Some(job) = job {
                    s.remove_staged(&job, &lease);
                }
            }
            Ok(false) => {}
            Err(e) => tracing::error!(id, "requeue failed: {e:#}"),
        }
    }
}

/// Deletes staged outputs left behind by jobs that are no longer running (crashes, failed finalizes).
/// Only touches files named like staged outputs: `<job id>-<32 hex lease>.<ext>[.part]`.
pub fn sweep_staging(s: &Shared) {
    let live: HashSet<String> = match s.db.jobs_with_status("running") {
        Ok(jobs) => jobs.into_iter().filter_map(|j| j.lease.map(|l| format!("{}-{l}", j.id))).collect(),
        Err(e) => return tracing::error!("listing running jobs: {e:#}"),
    };
    let cfg = &s.rt.cfg;
    let dirs: HashSet<PathBuf> =
        cfg.libraries.iter().map(|l| cfg.library_staging(l)).chain([cfg.staging_root()]).collect();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(key) = staged_key(&name) else { continue };
            if !live.contains(key) && std::fs::remove_file(e.path()).is_ok() {
                tracing::info!(file = %e.path().display(), "removed orphaned staged output");
            }
        }
    }
}

/// `"12-<lease>.mkv"` -> `Some("12-<lease>")`.
fn staged_key(name: &str) -> Option<&str> {
    let key = name.split('.').next()?;
    let (id, lease) = key.split_once('-')?;
    let valid = !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_digit())
        && lease.len() == 32
        && lease.bytes().all(|b| b.is_ascii_hexdigit());
    (valid && name.len() > key.len()).then_some(key)
}

/// Deletes kept originals older than their library's retention.
async fn purge_trash(s: &Shared) {
    let entries = match s.db.trash_entries() {
        Ok(v) => v,
        Err(e) => return tracing::error!("listing trash: {e:#}"),
    };
    for (id, library, path, finished) in entries {
        let days = s
            .library(&library)
            .and_then(|l| l.retention_days)
            .unwrap_or(s.rt.cfg.retention_days);
        if now() - finished < i64::from(days) * 86_400 {
            continue;
        }
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => tracing::info!(id, %path, "trash expired"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(id, %path, "removing trash: {e}");
                continue;
            }
        }
        if let Err(e) = s.db.set_trash(id, None) {
            tracing::error!(id, "clearing trash path: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn recognises_staged_names() {
        let lease = "0123456789abcdef0123456789abcdef";
        let key = format!("12-{lease}");
        assert_eq!(super::staged_key(&format!("{key}.mkv")), Some(key.as_str()));
        assert_eq!(super::staged_key(&format!("{key}.mkv.part")), Some(key.as_str()));
        assert_eq!(super::staged_key(&key), None);
        assert_eq!(super::staged_key("1408-dead.mkv"), None);
        assert_eq!(super::staged_key("notes.txt"), None);
    }
}
