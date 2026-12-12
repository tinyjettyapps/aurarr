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

/// Overrides `token` in both sections, so the secret can live outside the config file.
pub const TOKEN_ENV: &str = "AURARR_TOKEN";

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
        let mut cfg: Config = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.apply_token(std::env::var(TOKEN_ENV).ok());
        ensure!(cfg.server.is_some() || cfg.worker.is_some(), "config needs a `server` or `worker` section");
        if let Some(server) = &cfg.server {
            ServerRuntime::new(server.clone())?;
        }
        if let Some(worker) = &cfg.worker {
            ensure!(!worker.token.trim().is_empty(), "worker.token is empty; set it or {TOKEN_ENV}");
            ensure!(!worker.accepts.is_empty(), "worker.accepts must not be empty");
            ensure!(worker.max_jobs > 0, "worker.max_jobs must be at least 1");
        }
        Ok(cfg)
    }

    /// A set, non-blank environment token replaces the configured one in every section.
    fn apply_token(&mut self, env: Option<String>) {
        let Some(token) = env.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) else {
            return;
        };
        if let Some(server) = &mut self.server {
            server.token = token.clone();
        }
        if let Some(worker) = &mut self.worker {
            worker.token = token;
        }
    }

    pub fn schema_json() -> String {
        serde_json::to_string_pretty(&schemars::schema_for!(Config)).expect("schema serializes")
    }
}

impl ServerRuntime {
    pub fn new(cfg: ServerConfig) -> Result<Self> {
        ensure!(!cfg.token.trim().is_empty(), "server.token is empty; set it or {TOKEN_ENV}");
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

#[cfg(test)]
mod tests {
    use super::*;

    fn both(token: &str) -> Config {
        let json = serde_json::json!({
            "server": { "token": token },
            "worker": { "server_url": "http://127.0.0.1:8790", "token": token }
        });
        serde_json::from_value(json).unwrap()
    }

    fn tokens(c: &Config) -> (&str, &str) {
        (&c.server.as_ref().unwrap().token, &c.worker.as_ref().unwrap().token)
    }

    #[test]
    fn env_token_overrides_both_sections() {
        let mut c = both("from-file");
        c.apply_token(Some(" from-env\n".into()));
        assert_eq!(tokens(&c), ("from-env", "from-env"));
    }

    #[test]
    fn unset_or_blank_env_keeps_configured_token() {
        for env in [None, Some(String::new()), Some("  ".into())] {
            let mut c = both("from-file");
            c.apply_token(env);
            assert_eq!(tokens(&c), ("from-file", "from-file"));
        }
    }

    #[test]
    fn token_may_be_omitted_from_the_file() {
        let c: Config = serde_json::from_value(serde_json::json!({ "server": {} })).unwrap();
        assert!(ServerRuntime::new(c.server.unwrap()).is_err());
    }
}
