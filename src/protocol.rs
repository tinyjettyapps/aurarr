//! Types exchanged between server, workers and the CLI.
use serde::{Deserialize, Serialize};

use crate::config::worker::{JobKind, Transport};
use crate::media::encoders::{ResolvedEncoder, WorkerEncoder};
use crate::media::plan::JobPlan;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub worker: String,
    pub accepts: Vec<JobKind>,
    pub encoders: Vec<WorkerEncoder>,
    pub transport: Transport,
    /// Free bytes in the worker's scratch folder (http transport). Older workers omit it.
    #[serde(default)]
    pub scratch_free: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assignment {
    pub job_id: i64,
    pub lease: String,
    pub plan: JobPlan,
    pub encoder: Option<ResolvedEncoder>,
    /// Source path as the server sees it.
    pub source_path: String,
    /// Where the finished output must end up, as the server sees it (direct transport writes here).
    pub staging_path: String,
    pub source_size: u64,
    pub duration_secs: f64,
    /// Seconds between heartbeats the server expects.
    pub heartbeat_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Heartbeat {
    pub lease: String,
    pub progress: f64,
    pub stage: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatReply {
    pub cancel: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Complete {
    pub lease: String,
    pub output_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fail {
    pub lease: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanRequest {
    /// Limit the scan to this server path (file or folder).
    pub path: Option<String>,
    /// Plan only; do not queue jobs or record results.
    #[serde(default)]
    pub dry_run: bool,
    /// Re-evaluate files even if their fingerprint was already recorded.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanEntry {
    pub path: String,
    pub outcome: String,
    pub details: Vec<String>,
}

/// Space saved by finished jobs, per library and job kind.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsGroup {
    pub library: String,
    pub kind: JobKind,
    pub jobs: u64,
    pub source_bytes: u64,
    pub output_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsJob {
    pub id: i64,
    pub path: String,
    pub library: String,
    pub kind: JobKind,
    pub source_bytes: u64,
    pub output_bytes: u64,
    pub finished_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsView {
    pub groups: Vec<StatsGroup>,
    /// Most recently finished jobs, newest first.
    pub recent: Vec<StatsJob>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobView {
    pub id: i64,
    pub path: String,
    pub library: String,
    pub kind: JobKind,
    pub status: String,
    pub worker: Option<String>,
    pub encoder: Option<String>,
    pub attempts: u32,
    pub progress: f64,
    pub error: Option<String>,
    pub updated_at: i64,
    pub stage: Option<String>,
}
