use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::profile::{Codec, ProfileDoc};

/// Rewrites a path prefix, e.g. arr container paths to server paths.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathMap {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ArrKind {
    Radarr,
    Sonarr,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArrConfig {
    pub kind: ArrKind,
    /// Base URL, e.g. "http://radarr:7878".
    pub url: String,
    pub api_key: String,
    #[serde(default = "default_api_base")]
    pub api_base: String,
    /// Maps paths as the arr sees them to paths as this server sees them.
    #[serde(default)]
    pub path_map: Vec<PathMap>,
    /// Ask the arr to rescan the item after a file is replaced.
    #[serde(default = "yes")]
    pub rescan: bool,
    /// After the rescan, ask the arr to rename the item's files to its naming format, so names
    /// that mention codecs or audio match the new file. Implies `rescan`.
    #[serde(default)]
    pub rename: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JellyfinConfig {
    pub url: String,
    pub api_key: String,
    /// Maps server paths to paths as Jellyfin sees them.
    #[serde(default)]
    pub path_map: Vec<PathMap>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScanOnStart {
    /// Never scan at startup.
    Never,
    /// Scan at startup until one full scan of every library has finished.
    FirstRun,
    /// Scan at every startup.
    Always,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ScanConfig {
    /// Minutes between scheduled scans. 0 disables scheduled scans.
    pub interval_minutes: u64,
    /// Whether to scan when the server starts.
    pub on_start: ScanOnStart,
    /// Ignore files modified more recently than this (still being written or imported).
    pub min_file_age_secs: u64,
    /// File extensions to consider, without dot.
    pub extensions: Vec<String>,
    /// Skip paths containing any of these substrings (case-insensitive). Setting this replaces
    /// the default list.
    pub exclude: Vec<String>,
    /// Skip files and folders whose name starts with "." (macOS "._" files, .Trash-1000, .recycle).
    pub skip_hidden: bool,
    /// Files probed in parallel during a scan.
    pub probe_concurrency: usize,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            interval_minutes: 360,
            on_start: ScanOnStart::FirstRun,
            min_file_age_secs: 600,
            extensions: ["mkv", "mp4", "m4v", "mov", "avi", "ts", "m2ts", "webm"].map(String::from).to_vec(),
            exclude: ["@eaDir", "#recycle"].map(String::from).to_vec(),
            skip_hidden: true,
            probe_concurrency: 4,
        }
    }
}

/// Output checks before a file is replaced.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct VerifyConfig {
    /// Allowed duration difference in seconds.
    pub duration_tolerance_secs: f64,
    /// Allowed duration difference as a percentage of the source. The larger tolerance wins.
    pub duration_tolerance_percent: f64,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self { duration_tolerance_secs: 1.0, duration_tolerance_percent: 0.5 }
    }
}

/// Overrides or adds an ffmpeg encoder definition.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EncoderOverride {
    /// Required when defining an encoder that is not built in.
    pub codec: Option<Codec>,
    pub hardware: Option<bool>,
    /// Arguments placed before `-i`.
    pub input_args: Option<Vec<String>>,
    /// Encoder arguments (quality, preset).
    pub args: Option<Vec<String>>,
    /// Extra arguments for 10-bit sources. An empty list marks 10-bit as unsupported.
    pub args_10bit: Option<Vec<String>>,
    /// Video filter appended for this encoder (e.g. hwupload for VAAPI).
    pub video_filter: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LibraryConfig {
    pub name: String,
    /// Library root as this server sees it.
    pub path: PathBuf,
    #[serde(default = "default_profile")]
    pub profile: String,
    /// Key into `arrs` used for original-language lookup and rescans.
    pub arr: Option<String>,
    /// Overrides the server staging_dir. Use the same filesystem as `path` for instant swaps.
    pub staging_dir: Option<PathBuf>,
    /// Overrides the server trash_dir.
    pub trash_dir: Option<PathBuf>,
    /// Overrides the server retention_days.
    pub retention_days: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Shared secret workers and webhooks must present. Required unless AURARR_TOKEN is set, which overrides it.
    #[serde(default)]
    pub token: String,
    /// Holds the SQLite database and default staging/trash folders.
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default = "default_ffprobe")]
    pub ffprobe_path: String,
    pub staging_dir: Option<PathBuf>,
    pub trash_dir: Option<PathBuf>,
    /// Days to keep replaced originals in trash. 0 deletes them right after a successful swap.
    #[serde(default = "default_retention")]
    pub retention_days: u32,
    #[serde(default)]
    pub scan: ScanConfig,
    #[serde(default = "yes")]
    pub webhooks_enabled: bool,
    #[serde(default)]
    pub verify: VerifyConfig,
    /// Seconds a job stays claimed without a heartbeat before it is requeued.
    #[serde(default = "default_lease")]
    pub lease_secs: u64,
    #[serde(default = "default_attempts")]
    pub max_attempts: u32,
    /// Metadata tag written into processed files to prevent re-encoding loops.
    #[serde(default = "default_tag")]
    pub processed_tag: String,
    #[serde(default)]
    pub arrs: BTreeMap<String, ArrConfig>,
    pub jellyfin: Option<JellyfinConfig>,
    /// Language name -> codes. Replaces the built-in codes for that name.
    #[serde(default)]
    pub languages: HashMap<String, Vec<String>>,
    /// Encoder name -> override of the built-in definition.
    #[serde(default)]
    pub encoders: BTreeMap<String, EncoderOverride>,
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, ProfileDoc>")]
    pub profiles: BTreeMap<String, Value>,
    #[serde(default)]
    pub libraries: Vec<LibraryConfig>,
}

impl ServerConfig {
    pub fn staging_root(&self) -> PathBuf {
        self.staging_dir.clone().unwrap_or_else(|| self.data_dir.join("staging"))
    }

    pub fn trash_root(&self) -> PathBuf {
        self.trash_dir.clone().unwrap_or_else(|| self.data_dir.join("trash"))
    }

    pub fn library(&self, name: &str) -> Option<&LibraryConfig> {
        self.libraries.iter().find(|l| l.name == name)
    }

    /// The library whose root contains `path` (longest root wins).
    /// Paths with `..` components are rejected so they cannot escape a library.
    pub fn library_for(&self, path: &str) -> Option<&LibraryConfig> {
        if Path::new(path).components().any(|c| c == std::path::Component::ParentDir) {
            return None;
        }
        self.libraries
            .iter()
            .filter(|l| crate::paths::has_prefix(path, &l.path.to_string_lossy()))
            .max_by_key(|l| l.path.as_os_str().len())
    }

    pub fn library_staging(&self, lib: &LibraryConfig) -> PathBuf {
        lib.staging_dir.clone().unwrap_or_else(|| self.staging_root())
    }

    pub fn library_trash(&self, lib: &LibraryConfig) -> PathBuf {
        lib.trash_dir.clone().unwrap_or_else(|| self.trash_root())
    }
}

fn yes() -> bool {
    true
}
fn default_api_base() -> String {
    "/api/v3".into()
}
fn default_profile() -> String {
    "default".into()
}
fn default_listen() -> String {
    "0.0.0.0:8790".into()
}
fn default_data_dir() -> PathBuf {
    PathBuf::from("./data")
}
fn default_ffprobe() -> String {
    "ffprobe".into()
}
fn default_retention() -> u32 {
    7
}
fn default_lease() -> u64 {
    120
}
fn default_attempts() -> u32 {
    3
}
fn default_tag() -> String {
    "AURARR".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_start_parses_and_defaults_to_first_run() {
        assert_eq!(ScanConfig::default().on_start, ScanOnStart::FirstRun);
        let parse = |v: &str| serde_json::from_str::<ScanConfig>(&format!(r#"{{"on_start":{v}}}"#)).map(|c| c.on_start);
        assert_eq!(parse(r#""never""#).unwrap(), ScanOnStart::Never);
        assert_eq!(parse(r#""always""#).unwrap(), ScanOnStart::Always);
        assert!(parse("true").is_err(), "old boolean form is rejected");
    }
}
