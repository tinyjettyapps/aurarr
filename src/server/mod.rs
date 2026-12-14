pub mod api;
pub mod db;
pub mod db_maint;
pub mod db_stats;
pub mod finalize;
mod fs_check;
pub mod janitor;
pub mod scanner;
pub mod swap;
pub mod webhook;
pub mod worker_api;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::arr::ArrClient;
use crate::config::ServerRuntime;
use crate::config::profile::HardlinkPolicy;
use crate::config::server::{LibraryConfig, ScanOnStart};
use crate::lang::LanguageTable;
use crate::protocol::ScanRequest;
use db::{Db, JobRow};

pub struct AppState {
    pub rt: ServerRuntime,
    pub db: Db,
    pub langs: LanguageTable,
    pub arrs: BTreeMap<String, ArrClient>,
    pub http: reqwest::Client,
    /// Serialises scans so two never walk the library at once.
    pub scan_lock: tokio::sync::Mutex<()>,
}

pub type Shared = Arc<AppState>;

impl AppState {
    pub fn new(rt: ServerRuntime) -> Result<Self> {
        let cfg = &rt.cfg;
        std::fs::create_dir_all(&cfg.data_dir).with_context(|| format!("creating {}", cfg.data_dir.display()))?;
        for lib in &cfg.libraries {
            for dir in [cfg.library_staging(lib), cfg.library_trash(lib)] {
                std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
                fs_check::warn_if_other_device(&lib.path, &dir);
            }
        }
        let db = Db::open(&cfg.data_dir.join("aurarr.db"))?;
        let http = reqwest::Client::new();
        let arrs = cfg.arrs.iter().map(|(k, v)| (k.clone(), ArrClient::new(v.clone(), http.clone()))).collect();
        let langs = LanguageTable::new(&cfg.languages);
        Ok(Self { rt, db, langs, arrs, http, scan_lock: tokio::sync::Mutex::new(()) })
    }

    pub fn library(&self, name: &str) -> Option<&LibraryConfig> {
        self.rt.cfg.library(name)
    }

    /// The library whose root contains `path` (longest root wins).
    pub fn library_for(&self, path: &str) -> Option<&LibraryConfig> {
        self.rt.cfg.library_for(path)
    }

    /// The link count of a file the library's profile leaves alone while it has other hard
    /// links. None when the file may be processed.
    pub fn held_by_hardlinks(&self, lib: &LibraryConfig, path: &Path) -> Option<u64> {
        let profile = self.rt.profiles.get(&lib.profile)?;
        if profile.hardlinked == HardlinkPolicy::Replace {
            return None;
        }
        fs_check::link_count(path).filter(|&n| n > 1)
    }

    /// Where a worker's output for this job lease is staged.
    pub fn staging_path(&self, job: &JobRow, lease: &str) -> Option<PathBuf> {
        let lib = self.library(&job.library)?;
        let name = format!("{}-{lease}.{}", job.id, job.plan.output_extension);
        Some(self.rt.cfg.library_staging(lib).join(name))
    }

    /// Removes the staged output and any partial upload for a lease.
    pub fn remove_staged(&self, job: &JobRow, lease: &str) {
        if let Some(p) = self.staging_path(job, lease) {
            let _ = std::fs::remove_file(part_path(&p));
            let _ = std::fs::remove_file(&p);
        }
    }
}

pub fn part_path(staged: &Path) -> PathBuf {
    let mut s = staged.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Runs the server until the process exits.
pub async fn run(rt: ServerRuntime) -> Result<()> {
    let listen = rt.cfg.listen.clone();
    let state: Shared = Arc::new(AppState::new(rt)?);
    match state.db.extend_running_leases(state.rt.cfg.lease_secs) {
        Ok(0) => {}
        Ok(n) => tracing::info!(jobs = n, "renewed leases of running jobs after restart"),
        Err(e) => tracing::error!("renewing leases: {e:#}"),
    }
    finalize::recover(&state);
    janitor::sweep_staging(&state);
    tokio::spawn(janitor::run(state.clone()));
    tokio::spawn(schedule(state.clone()));
    tokio::spawn(warn_unmonitor(state.clone()));
    let listener = tokio::net::TcpListener::bind(&listen).await.with_context(|| format!("binding {listen}"))?;
    tracing::info!(%listen, "server listening");
    axum::serve(listener, api::router(state)).await?;
    Ok(())
}

/// An arr that unmonitors items whose file vanishes will unmonitor every item whose file this
/// server gives a new extension: its rescan sees the old name gone before it imports the new one.
async fn warn_unmonitor(state: Shared) {
    let renames = |lib: &&LibraryConfig| state.rt.profiles.get(&lib.profile).is_some_and(|p| p.output_extension.is_some());
    let arrs: std::collections::BTreeSet<&String> = state.rt.cfg.libraries.iter().filter(renames).filter_map(|l| l.arr.as_ref()).collect();
    for name in arrs {
        let Some(client) = state.arrs.get(name) else { continue };
        match client.unmonitors_missing().await {
            Ok(true) => tracing::warn!(
                arr = %name,
                "this arr unmonitors items whose file is deleted, and a profile here changes file extensions; \
                 turn off \"Unmonitor Deleted Movies/Episodes\" in its Media Management settings or replaced items stop being monitored"
            ),
            Ok(false) => {}
            Err(e) => tracing::warn!(arr = %name, "could not read media management settings: {e:#}"),
        }
    }
}

async fn schedule(state: Shared) {
    let scan = &state.rt.cfg.scan;
    let on_start = match scan.on_start {
        ScanOnStart::Never => false,
        ScanOnStart::Always => true,
        ScanOnStart::FirstRun => match state.db.meta(scanner::INITIAL_SCAN_KEY) {
            Ok(done) => done.is_none(),
            Err(e) => {
                tracing::error!("database: {e:#}");
                false
            }
        },
    };
    if on_start {
        tracing::info!("startup scan");
        full_scan(&state).await;
    }
    if scan.interval_minutes == 0 {
        return;
    }
    let every = Duration::from_secs(scan.interval_minutes * 60);
    loop {
        tokio::time::sleep(every).await;
        full_scan(&state).await;
    }
}

async fn full_scan(state: &Shared) {
    match scanner::scan(state, &ScanRequest::default()).await {
        Ok(entries) => {
            let queued = entries.iter().filter(|e| e.outcome == "queued").count();
            tracing::info!(evaluated = entries.len(), queued, "scheduled scan finished");
        }
        Err(e) => tracing::error!("scheduled scan failed: {e:#}"),
    }
}
