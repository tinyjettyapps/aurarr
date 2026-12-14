use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::server::PathMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    /// Stream copy only: drop audio/subtitle tracks.
    Remux,
    /// Re-encode video (and drop tracks in the same pass).
    Encode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    /// Download the source and upload the result over HTTP.
    Http,
    /// Read the source and write the result through paths this worker can see (with path_map).
    Direct,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    /// Name shown in job listings. Defaults to the machine hostname.
    #[serde(default = "default_name")]
    pub name: String,
    /// e.g. "http://192.168.1.10:8790".
    pub server_url: String,
    /// The server's token. Required unless AURARR_TOKEN is set, which overrides it.
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_accepts")]
    pub accepts: Vec<JobKind>,
    /// Jobs processed in parallel.
    #[serde(default = "one")]
    pub max_jobs: usize,
    /// Encoders to use, in preference order. Omit or null to auto-detect. Each is test-encoded at startup.
    pub encoders: Option<Vec<String>>,
    #[serde(default = "default_transport")]
    pub transport: Transport,
    /// Maps server paths to paths on this worker (direct transport only).
    #[serde(default)]
    pub path_map: Vec<PathMap>,
    /// Temporary space for downloads and encodes (http transport). Default: `aurarr` in the OS temp dir.
    #[serde(default = "default_scratch")]
    #[schemars(transform = drop_default)]
    pub scratch_dir: PathBuf,
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg_path: String,
    /// Seconds between polls when no job is available.
    #[serde(default = "default_poll")]
    pub poll_secs: u64,
    /// Abort a download or upload that moves no data for this many seconds.
    #[serde(default = "default_transfer_idle")]
    pub transfer_idle_secs: u64,
    /// Kill ffmpeg when its output position stops advancing for this many seconds. 0 disables.
    #[serde(default = "default_ffmpeg_stall")]
    pub ffmpeg_stall_secs: u64,
}

fn default_name() -> String {
    let host = gethostname::gethostname().to_string_lossy().trim().to_string();
    match host.is_empty() {
        true => "worker".into(),
        false => host,
    }
}
fn default_transfer_idle() -> u64 {
    300
}
fn default_ffmpeg_stall() -> u64 {
    1800
}
fn default_accepts() -> Vec<JobKind> {
    vec![JobKind::Remux, JobKind::Encode]
}
fn one() -> usize {
    1
}
fn default_transport() -> Transport {
    Transport::Http
}
/// The default depends on the machine, so it is left out of the published schema.
fn drop_default(schema: &mut schemars::Schema) {
    schema.remove("default");
}
fn default_scratch() -> PathBuf {
    std::env::temp_dir().join("aurarr")
}
fn default_ffmpeg() -> String {
    "ffmpeg".into()
}
fn default_poll() -> u64 {
    15
}
