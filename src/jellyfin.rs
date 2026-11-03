//! Tells Jellyfin which files changed so it refreshes only those.
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;

use crate::config::server::JellyfinConfig;
use crate::paths::map_path;

pub enum Change<'a> {
    Created(&'a str),
    Modified(&'a str),
    Deleted(&'a str),
}

pub async fn notify(http: &reqwest::Client, cfg: &JellyfinConfig, changes: &[Change<'_>]) -> Result<()> {
    let updates: Vec<_> = changes
        .iter()
        .map(|c| {
            let (path, kind) = match c {
                Change::Created(p) => (p, "Created"),
                Change::Modified(p) => (p, "Modified"),
                Change::Deleted(p) => (p, "Deleted"),
            };
            json!({ "Path": map_path(path, &cfg.path_map), "UpdateType": kind })
        })
        .collect();
    let url = format!("{}/Library/Media/Updated", cfg.url.trim_end_matches('/'));
    http.post(&url)
        .header("Authorization", format!("MediaBrowser Token=\"{}\"", cfg.api_key))
        .timeout(Duration::from_secs(30))
        .json(&json!({ "Updates": updates }))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?
        .error_for_status()?;
    Ok(())
}
