//! Radarr / Sonarr API client: original language lookup and rescans.
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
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

/// How long a fetched item list is reused. Failures are reused for less, so a restarted arr
/// is noticed soon without every file of a scan waiting on a dead one.
const ITEMS_TTL: Duration = Duration::from_secs(60);
const ERROR_TTL: Duration = Duration::from_secs(30);
/// A file missing from a list at least this old refetches it, so items added since are found.
const MISS_REFETCH: Duration = Duration::from_secs(10);

/// How often and how long a command is polled while waiting for it to finish.
const COMMAND_POLL: Duration = Duration::from_secs(2);
const COMMAND_WAIT: Duration = Duration::from_secs(600);

type Fetched = Result<Arc<Vec<ArrItem>>, String>;

#[derive(Debug, Clone)]
pub struct ArrClient {
    cfg: ArrConfig,
    http: reqwest::Client,
    cache: Arc<tokio::sync::Mutex<Option<(Instant, Fetched)>>>,
}

impl ArrClient {
    pub fn new(cfg: ArrConfig, http: reqwest::Client) -> Self {
        Self { cfg, http, cache: Arc::default() }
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
        let title = v.get("originalTitle").and_then(Value::as_str).unwrap_or("");
        Some(ArrItem { id, path, original: original_of(name, title) })
    }

    /// The item whose folder holds `file`, from a briefly cached item list.
    /// Err holds the reason the list could not be fetched.
    pub async fn lookup(&self, file: &str) -> Result<Option<ArrItem>, String> {
        let mut cache = self.cache.lock().await;
        let expired = match cache.as_ref() {
            None => true,
            Some((at, Ok(_))) => at.elapsed() >= ITEMS_TTL,
            Some((at, Err(_))) => at.elapsed() >= ERROR_TTL,
        };
        if expired {
            *cache = Some((Instant::now(), self.fetch().await));
        }
        let Some((at, items)) = cache.as_ref() else { unreachable!("filled above") };
        if let Some(item) = find_item(items.as_ref().map_err(Clone::clone)?, file) {
            return Ok(Some(item.clone()));
        }
        if at.elapsed() < MISS_REFETCH {
            return Ok(None);
        }
        let fresh = self.fetch().await;
        let found = fresh.as_ref().map(|items| find_item(items, file).cloned()).map_err(Clone::clone);
        *cache = Some((Instant::now(), fresh));
        found
    }

    async fn fetch(&self) -> Fetched {
        let fetched = self.items().await.map(Arc::new).map_err(|e| format!("{e:#}"));
        if let Err(e) = &fetched {
            tracing::warn!(url = %self.cfg.url, "arr lookup failed: {e}");
        }
        fetched
    }

    /// Rescans the movie or series, then renames its files when `rename` is set. The arr folds a
    /// request into an identical command already queued or running; a running one may have read
    /// the old file, so that case waits for it to finish and asks again.
    pub async fn refresh(&self, id: i64) -> Result<()> {
        let (rescan, rename) = match self.cfg.kind {
            ArrKind::Radarr => (json!({ "name": "RescanMovie", "movieId": id }), json!({ "name": "RenameMovie", "movieIds": [id] })),
            ArrKind::Sonarr => (json!({ "name": "RescanSeries", "seriesId": id }), json!({ "name": "RenameSeries", "seriesIds": [id] })),
        };
        let (mut cmd, status) = self.command(&rescan).await?;
        if status == "started" {
            self.wait_for(cmd).await?;
            cmd = self.command(&rescan).await?.0;
        }
        if self.cfg.rename {
            self.wait_for(cmd).await?;
            self.command(&rename).await?;
        }
        Ok(())
    }

    /// Queues a command; returns its id and status.
    async fn command(&self, body: &Value) -> Result<(i64, String)> {
        let url = self.url("command");
        let v: Value = self
            .http
            .post(&url)
            .header("X-Api-Key", &self.cfg.api_key)
            .timeout(Duration::from_secs(30))
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?
            .error_for_status()?
            .json()
            .await?;
        let id = v.get("id").and_then(Value::as_i64).context("command reply has no id")?;
        Ok((id, v.get("status").and_then(Value::as_str).unwrap_or("").to_string()))
    }

    async fn wait_for(&self, cmd: i64) -> Result<()> {
        let started = Instant::now();
        loop {
            let v = self.get(&format!("command/{cmd}")).await?;
            match v.get("status").and_then(Value::as_str).unwrap_or("") {
                "queued" | "started" => {}
                "completed" => return Ok(()),
                other => bail!("command {cmd} ended as {other}"),
            }
            ensure!(started.elapsed() < COMMAND_WAIT, "command {cmd} still running after {}s", COMMAND_WAIT.as_secs());
            tokio::time::sleep(COMMAND_POLL).await;
        }
    }

    /// Whether the arr unmonitors an item whose file disappears from disk.
    pub async fn unmonitors_missing(&self) -> Result<bool> {
        let key = match self.cfg.kind {
            ArrKind::Radarr => "autoUnmonitorPreviouslyDownloadedMovies",
            ArrKind::Sonarr => "autoUnmonitorPreviouslyDownloadedEpisodes",
        };
        let v = self.get("config/mediamanagement").await?;
        Ok(v.get(key).and_then(Value::as_bool).unwrap_or(false))
    }
}

/// Maps the arr's language name. Placeholder names mean the arr does not know.
pub fn original_from_name(name: &str) -> OriginalLanguage {
    match name.trim().to_ascii_lowercase().as_str() {
        "" | "unknown" | "any" | "original" => OriginalLanguage::Unknown,
        _ => OriginalLanguage::Known(name.trim().to_string()),
    }
}

/// Both arrs report English when TMDB's language is missing from their table. An English
/// original title in a non-Latin script exposes that, so the language is treated as unknown.
/// Only Radarr sends `originalTitle`.
fn original_of(name: &str, original_title: &str) -> OriginalLanguage {
    match original_from_name(name) {
        OriginalLanguage::Known(n) if n.eq_ignore_ascii_case("english") && has_non_latin_letter(original_title) => {
            OriginalLanguage::Unknown
        }
        other => other,
    }
}

fn has_non_latin_letter(s: &str) -> bool {
    let latin = |c: char| matches!(c as u32, 0..=0x24F | 0x1E00..=0x1EFF | 0x2C60..=0x2C7F | 0xA720..=0xA7FF | 0xFF21..=0xFF5A);
    s.chars().any(|c| c.is_alphabetic() && !latin(c))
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

    #[test]
    fn english_with_a_non_latin_original_title_is_unknown() {
        let english = OriginalLanguage::Known("English".into());
        assert_eq!(original_of("English", "女兵外传"), OriginalLanguage::Unknown);
        assert_eq!(original_of("English", "Pokémon Đặc Biệt"), english);
        assert_eq!(original_of("English", ""), english);
        assert_eq!(original_of("Korean", "올드보이"), OriginalLanguage::Known("Korean".into()));
    }
}
