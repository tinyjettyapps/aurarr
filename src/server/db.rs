use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::config::worker::JobKind;
use crate::media::encoders::ResolvedEncoder;
use crate::media::plan::JobPlan;

pub const ACTIVE: &str = "('pending','running','finalizing')";

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// File size and modification time, used to detect changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    pub size: u64,
    pub mtime: i64,
}

impl Fingerprint {
    pub fn of(path: &Path) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        let mtime = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Ok(Self { size: meta.len(), mtime })
    }
}

#[derive(Debug, Clone)]
pub struct JobRow {
    pub id: i64,
    pub path: String,
    pub library: String,
    pub arr_id: Option<i64>,
    pub plan: JobPlan,
    pub status: String,
    pub encoder: Option<ResolvedEncoder>,
    pub lease: Option<String>,
    pub source: Fingerprint,
    pub duration: f64,
}

pub struct NewJob<'a> {
    pub path: &'a str,
    pub library: &'a str,
    pub arr_id: Option<i64>,
    pub plan: &'a JobPlan,
    pub source: Fingerprint,
    pub duration: f64,
    /// The file the job will write, so two jobs never target the same name.
    pub target: &'a str,
}

pub struct Db {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS files(
  path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
  status TEXT NOT NULL, reason TEXT, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS jobs(
  id INTEGER PRIMARY KEY AUTOINCREMENT, path TEXT NOT NULL, library TEXT NOT NULL,
  arr_id INTEGER, kind TEXT NOT NULL, plan_json TEXT NOT NULL, status TEXT NOT NULL,
  worker TEXT, encoder_json TEXT, lease TEXT, lease_expires INTEGER,
  attempts INTEGER NOT NULL DEFAULT 0, progress REAL NOT NULL DEFAULT 0, error TEXT,
  source_size INTEGER NOT NULL, source_mtime INTEGER NOT NULL, duration REAL NOT NULL DEFAULT 0,
  stage TEXT, trash_path TEXT, target TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// Created after migrations, which may add the columns they index.
const INDEXES: &str = "
CREATE UNIQUE INDEX IF NOT EXISTS jobs_active_path ON jobs(path)
  WHERE status IN ('pending','running','finalizing');
CREATE UNIQUE INDEX IF NOT EXISTS jobs_active_target ON jobs(target)
  WHERE status IN ('pending','running','finalizing');
CREATE INDEX IF NOT EXISTS jobs_status ON jobs(status);
";

pub(super) const JOB_COLS: &str =
    "id, path, library, arr_id, plan_json, status, encoder_json, lease, source_size, source_mtime, duration";

pub(super) fn row_to_job(r: &rusqlite::Row) -> rusqlite::Result<JobRow> {
    let plan_json: String = r.get(4)?;
    let enc_json: Option<String> = r.get(6)?;
    let bad = |e: serde_json::Error| rusqlite::Error::ToSqlConversionFailure(Box::new(e));
    Ok(JobRow {
        id: r.get(0)?,
        path: r.get(1)?,
        library: r.get(2)?,
        arr_id: r.get(3)?,
        plan: serde_json::from_str(&plan_json).map_err(bad)?,
        status: r.get(5)?,
        encoder: enc_json.map(|j| serde_json::from_str(&j)).transpose().map_err(bad)?,
        lease: r.get(7)?,
        source: Fingerprint { size: r.get::<_, i64>(8)? as u64, mtime: r.get(9)? },
        duration: r.get(10)?,
    })
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
        conn.execute_batch(SCHEMA)?;
        if !has_column(&conn, "target")? {
            conn.execute_batch("ALTER TABLE jobs ADD COLUMN target TEXT")?;
        }
        if !has_column(&conn, "output_size")? {
            // Jobs finished before the column existed take the size recorded for their output file.
            conn.execute_batch(
                "ALTER TABLE jobs ADD COLUMN output_size INTEGER;
                 UPDATE jobs SET output_size = (SELECT size FROM files WHERE files.path = COALESCE(jobs.target, jobs.path))
                 WHERE status = 'done';",
            )?;
        }
        conn.execute_batch(INDEXES)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub(super) fn with<T>(&self, f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Result<T> {
        let mut conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        Ok(f(&mut conn)?)
    }

    pub fn file_status(&self, path: &str) -> Result<Option<(Fingerprint, String)>> {
        self.with(|c| {
            c.query_row("SELECT size, mtime, status FROM files WHERE path = ?1", [path], |r| {
                Ok((Fingerprint { size: r.get::<_, i64>(0)? as u64, mtime: r.get(1)? }, r.get(2)?))
            })
            .optional()
        })
    }

    pub fn record_file(&self, path: &str, fp: Fingerprint, status: &str, reason: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO files(path, size, mtime, status, reason, updated_at) VALUES(?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(path) DO UPDATE SET size=?2, mtime=?3, status=?4, reason=?5, updated_at=?6",
                params![path, fp.size as i64, fp.mtime, status, reason, now()],
            )
            .map(|_| ())
        })
    }

    pub fn has_active_job(&self, path: &str) -> Result<bool> {
        self.with(|c| {
            c.query_row(&format!("SELECT 1 FROM jobs WHERE path = ?1 AND status IN {ACTIVE}"), [path], |_| Ok(()))
                .optional()
                .map(|r| r.is_some())
        })
    }

    /// True if the newest job for `path` failed permanently on this exact source.
    pub fn failed_with(&self, path: &str, fp: Fingerprint) -> Result<bool> {
        self.with(|c| {
            c.query_row(
                "SELECT status = 'failed' AND source_size = ?2 AND source_mtime = ?3 FROM jobs WHERE path = ?1 ORDER BY id DESC LIMIT 1",
                params![path, fp.size as i64, fp.mtime],
                |r| r.get(0),
            )
            .optional()
            .map(|r| r.unwrap_or(false))
        })
    }

    /// Inserts a pending job. Returns None if an active job already has this path or target.
    pub fn insert_job(&self, job: &NewJob) -> Result<Option<i64>> {
        let plan = serde_json::to_string(job.plan)?;
        let kind = serde_json::to_value(job.plan.kind)?.as_str().unwrap_or_default().to_string();
        self.with(|c| {
            let t = now();
            let n = c.execute(
                "INSERT OR IGNORE INTO jobs(path, library, arr_id, kind, plan_json, status, source_size, source_mtime, duration, target, created_at, updated_at)
                 VALUES(?1,?2,?3,?4,?5,'pending',?6,?7,?8,?10,?9,?9)",
                params![job.path, job.library, job.arr_id, kind, plan, job.source.size as i64, job.source.mtime, job.duration, t, job.target],
            )?;
            Ok((n == 1).then(|| c.last_insert_rowid()))
        })
    }

    pub fn pending_jobs(&self, kinds: &[JobKind]) -> Result<Vec<JobRow>> {
        let kinds: Vec<String> = kinds.iter().map(|k| format!("'{}'", kind_str(*k))).collect();
        let sql = format!(
            "SELECT {JOB_COLS} FROM jobs WHERE status = 'pending' AND kind IN ({}) ORDER BY id",
            kinds.join(",")
        );
        self.with(|c| c.prepare(&sql)?.query_map([], row_to_job)?.collect())
    }

    /// Atomically moves a pending job to running. Returns false if another worker won.
    pub fn start_job(&self, id: i64, worker: &str, lease: &str, lease_secs: u64, enc: Option<&ResolvedEncoder>) -> Result<bool> {
        let enc = enc.map(serde_json::to_string).transpose()?;
        self.with(|c| {
            let t = now();
            c.execute(
                "UPDATE jobs SET status='running', worker=?2, lease=?3, lease_expires=?4, encoder_json=?5,
                 attempts=attempts+1, progress=0, error=NULL, updated_at=?6 WHERE id=?1 AND status='pending'",
                params![id, worker, lease, t + lease_secs as i64, enc, t],
            )
            .map(|n| n == 1)
        })
    }

    pub fn job(&self, id: i64) -> Result<Option<JobRow>> {
        self.with(|c| c.query_row(&format!("SELECT {JOB_COLS} FROM jobs WHERE id=?1"), [id], row_to_job).optional())
    }

    /// Returns the job only if it is running under this lease.
    pub fn leased_job(&self, id: i64, lease: &str) -> Result<Option<JobRow>> {
        Ok(self.job(id)?.filter(|j| j.status == "running" && j.lease.as_deref() == Some(lease)))
    }

    pub fn heartbeat(&self, id: i64, lease: &str, progress: f64, stage: &str, lease_secs: u64) -> Result<bool> {
        self.with(|c| {
            let t = now();
            c.execute(
                "UPDATE jobs SET progress=?3, stage=?4, lease_expires=?5, updated_at=?6 WHERE id=?1 AND lease=?2 AND status='running'",
                params![id, lease, progress, stage, t + lease_secs as i64, t],
            )
            .map(|n| n == 1)
        })
    }

    /// Changes status, optionally only when the job holds `lease`. Returns whether a row changed.
    pub fn set_status(&self, id: i64, lease: Option<&str>, status: &str, error: Option<&str>) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET status=?2, error=?3, updated_at=?4, progress=CASE WHEN ?2='done' THEN 1 ELSE progress END
                 WHERE id=?1 AND (?5 IS NULL OR (lease=?5 AND status='running'))",
                params![id, status, error, now(), lease],
            )
            .map(|n| n == 1)
        })
    }

    /// Returns a job to the queue, or fails it when out of attempts. With `lease`, only a job
    /// running under that lease is affected. Returns whether a row changed.
    pub fn requeue(&self, id: i64, lease: Option<&str>, error: &str, max_attempts: u32) -> Result<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET status = CASE WHEN attempts >= ?3 THEN 'failed' ELSE 'pending' END,
                 worker=NULL, lease=NULL, lease_expires=NULL, stage=NULL, error=?2, updated_at=?4
                 WHERE id=?1 AND (?5 IS NULL OR (lease=?5 AND status='running'))",
                params![id, error, max_attempts, now(), lease],
            )
            .map(|n| n == 1)
        })
    }
}

fn has_column(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT COUNT(*) FROM pragma_table_info('jobs') WHERE name=?1", [name], |r| r.get::<_, i64>(0))
        .map(|n| n > 0)
}

pub fn parse_kind(s: &str) -> JobKind {
    match s {
        "encode" => JobKind::Encode,
        _ => JobKind::Remux,
    }
}

pub fn kind_str(k: JobKind) -> &'static str {
    match k {
        JobKind::Remux => "remux",
        JobKind::Encode => "encode",
    }
}
