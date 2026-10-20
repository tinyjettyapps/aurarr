pub mod profile;
pub mod server;
pub mod worker;

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use profile::Profile;
pub use server::ServerConfig;
pub use worker::WorkerConfig;

use crate::media::encoders::EncoderTable;

/// aurarr configuration. Each top-level section enables a role.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Path or URL of the JSON Schema, for editor support. Ignored at runtime.
    #[serde(rename = "$schema", default)]
    pub schema: Option<String>,
    /// tracing filter, e.g. "info" or "aurarr=debug".
    #[serde(default = "default_log")]
    pub log_level: String,
    /// Present on the machine that owns the library.
    pub server: Option<ServerConfig>,
    /// Present on every machine that should process jobs (including the server, if wanted).
    pub worker: Option<WorkerConfig>,
}

fn default_log() -> String {
    "info".into()
}

/// Validated server config with resolved profiles and encoder table.
#[derive(Debug, Clone)]
pub struct ServerRuntime {
    pub cfg: ServerConfig,
    pub profiles: BTreeMap<String, Profile>,
    pub encoders: EncoderTable,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        ensure!(cfg.server.is_some() || cfg.worker.is_some(), "config needs a `server` or `worker` section");
        if let Some(server) = &cfg.server {
            ServerRuntime::new(server.clone())?;
        }
        if let Some(worker) = &cfg.worker {
            ensure!(!worker.accepts.is_empty(), "worker.accepts must not be empty");
            ensure!(worker.max_jobs > 0, "worker.max_jobs must be at least 1");
        }
        Ok(cfg)
    }

    pub fn schema_json() -> String {
        serde_json::to_string_pretty(&schemars::schema_for!(Config)).expect("schema serializes")
    }
}

impl ServerRuntime {
    pub fn new(cfg: ServerConfig) -> Result<Self> {
        ensure!(!cfg.token.trim().is_empty(), "server.token must not be empty");
        let profiles = profile::resolve_profiles(&cfg.profiles)?;
        let mut names = std::collections::HashSet::new();
        for lib in &cfg.libraries {
            ensure!(names.insert(&lib.name), "duplicate library name '{}'", lib.name);
            if !profiles.contains_key(&lib.profile) {
                bail!("library '{}' uses unknown profile '{}'", lib.name, lib.profile);
            }
            if let Some(arr) = &lib.arr {
                ensure!(cfg.arrs.contains_key(arr), "library '{}' uses unknown arr '{arr}'", lib.name);
            }
        }
        let encoders = EncoderTable::new(&cfg.encoders)?;
        Ok(Self { cfg, profiles, encoders })
    }
}
