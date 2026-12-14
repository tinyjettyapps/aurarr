//! Queries for housekeeping, recovery and job listings.
use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::db::{Db, Fingerprint, JOB_COLS, JobRow, now, parse_kind, row_to_job};
use crate::media::encoders::ResolvedEncoder;
use crate::protocol::JobView;

impl Db {
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        self.with(|c| c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.with(|c| {
            c.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2", params![key, value])
                .map(|_| ())
        })
    }

    /// Running jobs whose lease has expired: (id, old lease).
    pub fn expired_leases(&self) -> Result<Vec<(i64, String)>> {
        self.with(|c| {
            c.prepare("SELECT id, lease FROM jobs WHERE status='running' AND lease_expires < ?1")?
                .query_map([now()], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
    }

    pub fn jobs_with_status(&self, status: &str) -> Result<Vec<JobRow>> {
        self.with(|c| c.prepare(&format!("SELECT {JOB_COLS} FROM jobs WHERE status=?1"))?.query_map([status], row_to_job)?.collect())
    }

    /// Returns a finalizing job to the queue, or fails it when out of attempts, and forgets its
    /// trash copy. Only for jobs whose original is still in place. Returns whether a row changed.
    pub fn requeue_finalizing(&self, id: i64, error: &str, max_attempts: u32) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET status = CASE WHEN attempts >= ?3 THEN 'failed' ELSE 'pending' END,
                 worker=NULL, lease=NULL, lease_expires=NULL, stage=NULL, trash_path=NULL, error=?2, updated_at=?4
                 WHERE id=?1 AND status='finalizing'",
                params![id, error, max_attempts, now()],
            )
            .map(|n| n == 1)
        })
    }

    pub fn set_trash(&self, id: i64, trash: Option<&str>) -> Result<()> {
        self.with(|c| c.execute("UPDATE jobs SET trash_path=?2 WHERE id=?1", params![id, trash]).map(|_| ()))
    }

    /// Finished jobs with a trash folder: (id, library, trash path, finished at).
    pub fn trash_entries(&self) -> Result<Vec<(i64, String, String, i64)>> {
        self.with(|c| {
            c.prepare("SELECT id, library, trash_path, updated_at FROM jobs WHERE trash_path IS NOT NULL AND status <> 'finalizing'")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
        })
    }

    pub fn list_jobs(&self, status: Option<&str>, limit: u32) -> Result<Vec<JobView>> {
        self.with(|c| {
            c.prepare(
                "SELECT id, path, library, kind, status, worker, encoder_json, attempts, progress, error, updated_at, stage
                 FROM jobs WHERE (?1 IS NULL OR status=?1) ORDER BY id DESC LIMIT ?2",
            )?
            .query_map(params![status, limit], |r| {
                let kind: String = r.get(3)?;
                let enc: Option<String> = r.get(6)?;
                Ok(JobView {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    library: r.get(2)?,
                    kind: parse_kind(&kind),
                    status: r.get(4)?,
                    worker: r.get(5)?,
                    encoder: enc.and_then(|e| serde_json::from_str::<ResolvedEncoder>(&e).ok()).map(|e| e.name),
                    attempts: r.get(7)?,
                    progress: r.get(8)?,
                    error: r.get(9)?,
                    updated_at: r.get(10)?,
                    stage: r.get(11)?,
                })
            })?
            .collect()
        })
    }
    /// Gives every running job a fresh lease window. Used at startup so downtime does not
    /// count against workers that kept encoding while the server was away.
    pub fn extend_running_leases(&self, lease_secs: u64) -> Result<usize> {
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET lease_expires=?1 WHERE status='running'",
                params![now() + lease_secs as i64],
            )
        })
    }

    /// Cancels a queued job whose source changed since it was planned (e.g. an upgrade imported
    /// in place), so the file can be planned again. Returns whether a job was cancelled.
    pub fn cancel_stale_pending(&self, path: &str, current: Fingerprint) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET status='cancelled', error='source changed before start', updated_at=?4
                 WHERE path=?1 AND status='pending' AND (source_size<>?2 OR source_mtime<>?3)",
                params![path, current.size as i64, current.mtime, now()],
            )
            .map(|n| n > 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_round_trips_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(db.meta("k").unwrap(), None);
        db.set_meta("k", "1").unwrap();
        db.set_meta("k", "2").unwrap();
        assert_eq!(db.meta("k").unwrap().as_deref(), Some("2"));
        drop(db);
        let reopened = Db::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(reopened.meta("k").unwrap().as_deref(), Some("2"));
    }

    #[test]
    fn requeue_finalizing_only_touches_finalizing_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let plan: crate::media::plan::JobPlan = serde_json::from_value(serde_json::json!({
            "kind": "remux", "keep": [0], "video": null, "set_first_audio_default": false,
            "output_extension": "mkv", "tag": null, "expected": { "video": 1, "audio": 0, "subtitle": 0 }, "summary": []
        }))
        .unwrap();
        let source = Fingerprint { size: 1, mtime: 1 };
        let job = super::super::db::NewJob { path: "/m/a.mkv", library: "m", arr_id: None, plan: &plan, source, duration: 1.0, target: "/m/a.mkv" };
        let id = db.insert_job(&job).unwrap().unwrap();
        assert!(db.start_job(id, "w", "lease", 60, None).unwrap());
        db.set_status(id, Some("lease"), "finalizing", None).unwrap();
        db.set_trash(id, Some("/trash/x")).unwrap();
        assert!(db.requeue_finalizing(id, "finalize: disk busy", 3).unwrap());
        assert_eq!(db.job(id).unwrap().unwrap().status, "pending");
        assert!(db.trash_entries().unwrap().is_empty());
        assert!(!db.requeue_finalizing(id, "again", 3).unwrap(), "a pending job is left alone");
    }
}
