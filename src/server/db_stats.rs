//! Space-savings queries over finished jobs.
use anyhow::Result;
use rusqlite::params;

use super::db::{Db, parse_kind};
use crate::protocol::{StatsGroup, StatsJob, StatsView};

impl Db {
    pub fn set_output_size(&self, id: i64, size: u64) -> Result<()> {
        self.with(|c| c.execute("UPDATE jobs SET output_size=?2 WHERE id=?1", params![id, size as i64]).map(|_| ()))
    }

    /// Totals per library and kind, plus the `recent` newest finished jobs.
    pub fn stats(&self, recent: u32) -> Result<StatsView> {
        self.with(|c| {
            let groups = c
                .prepare(
                    "SELECT library, kind, COUNT(*), SUM(source_size), SUM(output_size) FROM jobs
                     WHERE status='done' AND output_size IS NOT NULL GROUP BY library, kind ORDER BY library, kind",
                )?
                .query_map([], |r| {
                    Ok(StatsGroup {
                        library: r.get(0)?,
                        kind: parse_kind(&r.get::<_, String>(1)?),
                        jobs: r.get::<_, i64>(2)? as u64,
                        source_bytes: r.get::<_, i64>(3)? as u64,
                        output_bytes: r.get::<_, i64>(4)? as u64,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let recent = c
                .prepare(
                    "SELECT id, path, library, kind, source_size, output_size, updated_at FROM jobs
                     WHERE status='done' AND output_size IS NOT NULL ORDER BY updated_at DESC, id DESC LIMIT ?1",
                )?
                .query_map([recent], |r| {
                    Ok(StatsJob {
                        id: r.get(0)?,
                        path: r.get(1)?,
                        library: r.get(2)?,
                        kind: parse_kind(&r.get::<_, String>(3)?),
                        source_bytes: r.get::<_, i64>(4)? as u64,
                        output_bytes: r.get::<_, i64>(5)? as u64,
                        finished_at: r.get(6)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(StatsView { groups, recent })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::db::{Fingerprint, NewJob};

    fn plan() -> crate::media::plan::JobPlan {
        serde_json::from_value(serde_json::json!({
            "kind": "remux", "keep": [0], "video": null, "set_first_audio_default": false,
            "output_extension": "mkv", "tag": null, "expected": { "video": 1, "audio": 0, "subtitle": 0 }, "summary": []
        }))
        .unwrap()
    }

    #[test]
    fn stats_sum_only_done_jobs_with_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let p = plan();
        let fp = Fingerprint { size: 1000, mtime: 1 };
        for path in ["/m/a.mkv", "/m/b.mkv", "/m/c.mkv"] {
            let new = NewJob { path, library: "tv", arr_id: None, plan: &p, source: fp, duration: 1.0, target: path };
            db.insert_job(&new).unwrap();
        }
        db.set_status(1, None, "done", None).unwrap();
        db.set_output_size(1, 600).unwrap();
        db.set_status(2, None, "done", None).unwrap();
        db.set_output_size(2, 900).unwrap();
        let s = db.stats(10).unwrap();
        assert_eq!(s.groups.len(), 1);
        assert_eq!((s.groups[0].jobs, s.groups[0].source_bytes, s.groups[0].output_bytes), (2, 2000, 1500));
        assert_eq!(s.recent.len(), 2);
    }

    #[test]
    fn migration_backfills_done_jobs_from_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT, path TEXT NOT NULL, library TEXT NOT NULL,
                  arr_id INTEGER, kind TEXT NOT NULL, plan_json TEXT NOT NULL, status TEXT NOT NULL,
                  worker TEXT, encoder_json TEXT, lease TEXT, lease_expires INTEGER,
                  attempts INTEGER NOT NULL DEFAULT 0, progress REAL NOT NULL DEFAULT 0, error TEXT,
                  source_size INTEGER NOT NULL, source_mtime INTEGER NOT NULL, duration REAL NOT NULL DEFAULT 0,
                  stage TEXT, trash_path TEXT, target TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                 CREATE TABLE files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
                  status TEXT NOT NULL, reason TEXT, updated_at INTEGER NOT NULL);
                 INSERT INTO jobs(path, library, kind, plan_json, status, source_size, source_mtime, target, created_at, updated_at)
                  VALUES('/m/a.mp4', 'tv', 'remux', '{}', 'done', 1000, 1, '/m/a.mkv', 1, 1),
                        ('/m/b.mkv', 'tv', 'remux', '{}', 'pending', 1000, 1, '/m/b.mkv', 1, 1);
                 INSERT INTO files VALUES('/m/a.mkv', 700, 2, 'done', NULL, 1), ('/m/b.mkv', 1000, 1, 'skipped', NULL, 1);",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let s = db.stats(10).unwrap();
        assert_eq!((s.groups[0].jobs, s.groups[0].output_bytes), (1, 700));
    }
}
