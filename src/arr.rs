//! Radarr / Sonarr API client: original language lookup and rescans.
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::config::server::{ArrConfig, ArrKind};
use crate::media::plan::OriginalLanguage;
use crate::paths::{has_prefix, map_path};

/// A movie or series, with its folder mapped to a server path.
#[derive(Debug, Clone)]
pub struct ArrItem {
    pub id: i64,
    pub path: String,
    pub original: OriginalLanguage,
}

#[derive(Debug, Clone)]
pub struct ArrClient {
    cfg: ArrConfig,
    http: reqwest::Client,
}

impl ArrClient {
    pub fn new(cfg: ArrConfig, http: reqwest::Client) -> Self {
        Self { cfg, http }
    }

    pub fn config(&self) -> &ArrConfig {
        &self.cfg
    }

    fn endpoint(&self) -> &'static str {
        match self.cfg.kind {
            ArrKind::Radarr => "movie",
            ArrKind::Sonarr => "series",
        }
    }

    fn url(&self, rest: &str) -> String {
        let base = self.cfg.url.trim_end_matches('/');
        let api = self.cfg.api_base.trim_matches('/');
        format!("{base}/{api}/{rest}")
    }

    async fn get(&self, rest: &str) -> Result<Value> {
        let url = self.url(rest);
        let resp = self
            .http
            .get(&url)
            .header("X-Api-Key", &self.cfg.api_key)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        let resp = resp.error_for_status().with_context(|| format!("GET {url}"))?;
        Ok(resp.json().await?)
    }

    /// All movies or series.
    pub async fn items(&self) -> Result<Vec<ArrItem>> {
        let v = self.get(self.endpoint()).await?;
        let list = v.as_array().context("expected a JSON array")?;
        Ok(list.iter().filter_map(|i| self.item_from(i)).collect())
    }

    fn item_from(&self, v: &Value) -> Option<ArrItem> {
        let id = v.get("id")?.as_i64()?;
        let path = map_path(v.get("path")?.as_str()?, &self.cfg.path_map);
        let name = v.pointer("/originalLanguage/name").and_then(Value::as_str).unwrap_or("");
        Some(ArrItem { id, path, original: original_from_name(name) })
    }

    /// Asks the arr to rescan the movie or series.
    pub async fn rescan(&self, id: i64) -> Result<()> {
        let body = match self.cfg.kind {
            ArrKind::Radarr => json!({ "name": "RescanMovie", "movieId": id }),
            ArrKind::Sonarr => json!({ "name": "RescanSeries", "seriesId": id }),
        };
        let url = self.url("command");
        self.http
            .post(&url)
            .header("X-Api-Key", &self.cfg.api_key)
            .timeout(Duration::from_secs(30))
            .json(&body)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?
            .error_for_status()?;
        Ok(())
    }
}

/// Maps the arr's language name. Placeholder names mean the arr does not know.
pub fn original_from_name(name: &str) -> OriginalLanguage {
    match name.trim().to_ascii_lowercase().as_str() {
        "" | "unknown" | "any" | "original" => OriginalLanguage::Unknown,
        _ => OriginalLanguage::Known(name.trim().to_string()),
    }
}

/// The item whose folder contains `file` (longest match wins).
pub fn find_item<'a>(items: &'a [ArrItem], file: &str) -> Option<&'a ArrItem> {
    items.iter().filter(|i| has_prefix(file, &i.path)).max_by_key(|i| i.path.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i64, path: &str) -> ArrItem {
        ArrItem { id, path: path.into(), original: OriginalLanguage::Unknown }
    }

    #[test]
    fn finds_containing_folder() {
        let items = [item(1, "/tv/Show"), item(2, "/tv/Show 2"), item(3, "/tv/Show/Extras")];
        assert_eq!(find_item(&items, "/tv/Show 2/S01/e1.mkv").unwrap().id, 2);
        assert_eq!(find_item(&items, "/tv/Show/S01/e1.mkv").unwrap().id, 1);
        assert_eq!(find_item(&items, "/tv/Show/Extras/x.mkv").unwrap().id, 3);
        assert!(find_item(&items, "/tv/Other/x.mkv").is_none());
    }

    #[test]
    fn placeholder_names_are_unknown() {
        assert_eq!(original_from_name("Unknown"), OriginalLanguage::Unknown);
        assert_eq!(original_from_name(""), OriginalLanguage::Unknown);
        assert_eq!(original_from_name("Japanese"), OriginalLanguage::Known("Japanese".into()));
    }
}
