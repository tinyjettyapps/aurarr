//! Radarr / Sonarr "On Import" webhooks: queue the imported file once it has settled.
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;

use super::api::token_matches;
use super::db::{Fingerprint, now};
use super::{Shared, scanner};
use crate::paths::map_path;
use crate::protocol::ScanRequest;

#[derive(Deserialize)]
pub struct TokenQuery {
    token: Option<String>,
}

pub async fn handle(
    State(s): State<Shared>,
    Path(arr): Path<String>,
    Query(q): Query<TokenQuery>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !s.rt.cfg.webhooks_enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let expected = &s.rt.cfg.token;
    let basic = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(basic_password);
    let authed = [q.token, basic].iter().flatten().any(|t| token_matches(t, expected));
    if !authed {
        return (StatusCode::UNAUTHORIZED, "token required (?token= or basic auth password)").into_response();
    }
    let Some(client) = s.arrs.get(&arr) else {
        return (StatusCode::NOT_FOUND, format!("unknown arr '{arr}'")).into_response();
    };
    let event = body.get("eventType").and_then(Value::as_str).unwrap_or("");
    if event != "Download" {
        return (StatusCode::OK, format!("ignored event '{event}'")).into_response();
    }
    let paths: Vec<String> = imported_paths(&body).iter().map(|p| map_path(p, &client.config().path_map)).collect();
    for path in paths {
        if s.library_for(&path).is_none() {
            tracing::warn!(%path, "webhook file is not inside any library");
            continue;
        }
        tracing::info!(%arr, %path, "webhook import");
        tokio::spawn(settle_then_scan(s.clone(), path));
    }
    StatusCode::ACCEPTED.into_response()
}

/// File paths in a Radarr or Sonarr import payload, as the arr sees them.
pub fn imported_paths(body: &Value) -> Vec<String> {
    let join = |dir: Option<&str>, rel: Option<&str>| match (dir, rel) {
        (Some(d), Some(r)) => Some(format!("{}/{}", d.trim_end_matches(['/', '\\']), r)),
        _ => None,
    };
    let file_path = |f: &Value, dir: Option<&str>| {
        f.get("path")
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| join(dir, f.get("relativePath").and_then(Value::as_str)))
    };
    let s = |p: &str| body.pointer(p).and_then(Value::as_str);
    let mut out = Vec::new();
    if let Some(f) = body.get("movieFile") {
        out.extend(file_path(f, s("/movie/folderPath")));
    }
    let series_dir = s("/series/path");
    if let Some(f) = body.get("episodeFile") {
        out.extend(file_path(f, series_dir));
    }
    if let Some(files) = body.get("episodeFiles").and_then(Value::as_array) {
        out.extend(files.iter().filter_map(|f| file_path(f, series_dir)));
    }
    out.sort();
    out.dedup();
    out
}

/// Extracts the password from an `Authorization: Basic` header.
fn basic_password(header: &str) -> Option<String> {
    let encoded = header.strip_prefix("Basic ")?.trim();
    let decoded = String::from_utf8(base64_decode(encoded)?).ok()?;
    decoded.split_once(':').map(|(_, p)| p.to_string())
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let (mut out, mut buf, mut bits) = (Vec::new(), 0u32, 0u32);
    for c in input.bytes().filter(|c| *c != b'=') {
        buf = (buf << 6) | u32::from(value(c)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// Waits until the file is older than `min_file_age_secs`, then scans it.
async fn settle_then_scan(s: Shared, path: String) {
    let min_age = s.rt.cfg.scan.min_file_age_secs as i64;
    for _ in 0..20 {
        let wait = match Fingerprint::of(std::path::Path::new(&path)) {
            Ok(fp) => min_age - (now() - fp.mtime),
            Err(_) => 30,
        };
        if wait <= 0 {
            let req = ScanRequest { path: Some(path.clone()), dry_run: false, force: true };
            match scanner::scan(&s, &req).await {
                Ok(entries) => entries.iter().for_each(|e| tracing::info!(path = %e.path, outcome = %e.outcome, "{}", e.details.join("; "))),
                Err(e) => tracing::warn!(%path, "webhook scan failed: {e:#}"),
            }
            return;
        }
        tokio::time::sleep(Duration::from_secs(wait as u64 + 1)).await;
    }
    tracing::warn!(%path, "file never settled; leaving it to the scheduled scan");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_radarr_and_sonarr_paths() {
        let radarr = json!({"eventType":"Download","movie":{"id":1,"folderPath":"/m/A"},"movieFile":{"relativePath":"A.mkv"}});
        assert_eq!(imported_paths(&radarr), vec!["/m/A/A.mkv"]);
        let sonarr = json!({"series":{"id":2,"path":"/tv/S"},"episodeFile":{"path":"/tv/S/1.mkv"},
            "episodeFiles":[{"relativePath":"Season 1/2.mkv"},{"path":"/tv/S/1.mkv"}]});
        assert_eq!(imported_paths(&sonarr), vec!["/tv/S/1.mkv", "/tv/S/Season 1/2.mkv"]);
    }

    #[test]
    fn decodes_basic_auth() {
        assert_eq!(basic_password("Basic dXNlcjpzM2NyZXQ=").as_deref(), Some("s3cret"));
        assert_eq!(basic_password("Bearer x"), None);
    }
}
