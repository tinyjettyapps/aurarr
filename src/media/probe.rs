use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Attachment,
    Data,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamInfo {
    pub index: u32,
    pub kind: StreamKind,
    pub codec: String,
    pub language: Option<String>,
    pub forced: bool,
    pub default: bool,
    pub attached_pic: bool,
    pub codec_tag: Option<String>,
    pub field_order: Option<String>,
    pub pix_fmt: Option<String>,
    pub color_primaries: Option<String>,
    pub color_transfer: Option<String>,
    pub color_space: Option<String>,
    pub dolby_vision: bool,
    pub hdr10_plus: bool,
    /// The stream's own length, which can differ from the container's.
    #[serde(default)]
    pub duration_secs: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaInfo {
    pub format_name: String,
    pub duration_secs: f64,
    pub size_bytes: u64,
    pub bitrate_kbps: Option<u64>,
    pub tags: Vec<(String, String)>,
    pub streams: Vec<StreamInfo>,
}

impl StreamInfo {
    pub fn is_hdr(&self) -> bool {
        matches!(self.color_transfer.as_deref(), Some("smpte2084" | "arib-std-b67")) || self.hdr10_plus
    }

    pub fn is_ten_bit(&self) -> bool {
        self.pix_fmt.as_deref().is_some_and(|p| p.contains("10") || p.contains("12"))
    }

    pub fn is_interlaced(&self) -> bool {
        matches!(self.field_order.as_deref(), Some("tt" | "bb" | "tb" | "bt"))
    }
}

impl MediaInfo {
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    pub fn of_kind(&self, kind: StreamKind) -> impl Iterator<Item = &StreamInfo> {
        self.streams.iter().filter(move |s| s.kind == kind)
    }

    /// How long an output keeping only `keep` should last: the longest kept stream, capped at
    /// the container's duration. Dropping a track that runs past the video shortens the file.
    pub fn kept_duration(&self, keep: &[u32]) -> f64 {
        let longest = self
            .streams
            .iter()
            .filter(|s| keep.contains(&s.index) && s.kind != StreamKind::Attachment)
            .filter_map(|s| s.duration_secs)
            .reduce(f64::max);
        match longest {
            Some(d) if self.duration_secs > 0.0 => d.min(self.duration_secs),
            Some(d) => d,
            None => self.duration_secs,
        }
    }
}

/// Runs ffprobe on a file and parses the result.
pub async fn probe(ffprobe: &str, path: &Path) -> Result<MediaInfo> {
    let out = Command::new(ffprobe)
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(path)
        .output()
        .await
        .with_context(|| format!("running {ffprobe}"))?;
    if !out.status.success() {
        bail!("ffprobe failed on {}: {}", path.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    let json: Value = serde_json::from_slice(&out.stdout).context("parsing ffprobe output")?;
    parse(&json)
}

/// Parses ffprobe `-show_format -show_streams` JSON.
pub fn parse(json: &Value) -> Result<MediaInfo> {
    let format = json.get("format").context("ffprobe output has no format")?;
    let streams = json
        .get("streams")
        .and_then(Value::as_array)
        .context("ffprobe output has no streams")?
        .iter()
        .filter_map(parse_stream)
        .collect();
    let tags = format
        .get("tags")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect())
        .unwrap_or_default();
    Ok(MediaInfo {
        format_name: str_field(format, "format_name").unwrap_or_default(),
        duration_secs: num_field(format, "duration").unwrap_or(0.0),
        size_bytes: num_field(format, "size").unwrap_or(0.0) as u64,
        bitrate_kbps: num_field(format, "bit_rate").map(|b| (b / 1000.0) as u64),
        tags,
        streams,
    })
}

fn parse_stream(s: &Value) -> Option<StreamInfo> {
    let kind = match s.get("codec_type")?.as_str()? {
        "video" => StreamKind::Video,
        "audio" => StreamKind::Audio,
        "subtitle" => StreamKind::Subtitle,
        "attachment" => StreamKind::Attachment,
        _ => StreamKind::Data,
    };
    let disposition = |key: &str| {
        s.get("disposition").and_then(|d| d.get(key)).and_then(Value::as_i64) == Some(1)
    };
    let side_data = s.get("side_data_list").and_then(Value::as_array);
    let has_side_data = |needle: &str| {
        side_data.is_some_and(|list| {
            list.iter().any(|d| {
                d.get("side_data_type").and_then(Value::as_str).is_some_and(|t| t.contains(needle))
            })
        })
    };
    let tag = |key: &str| {
        s.get("tags")
            .and_then(Value::as_object)
            .and_then(|m| m.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)))
            .and_then(|(_, v)| v.as_str())
            .map(str::to_string)
    };
    Some(StreamInfo {
        index: s.get("index")?.as_u64()? as u32,
        kind,
        codec: str_field(s, "codec_name").unwrap_or_default(),
        language: tag("language"),
        forced: disposition("forced"),
        default: disposition("default"),
        attached_pic: disposition("attached_pic"),
        codec_tag: str_field(s, "codec_tag_string"),
        field_order: str_field(s, "field_order"),
        pix_fmt: str_field(s, "pix_fmt"),
        color_primaries: str_field(s, "color_primaries"),
        color_transfer: str_field(s, "color_transfer"),
        color_space: str_field(s, "color_space"),
        dolby_vision: has_side_data("DOVI")
            || str_field(s, "codec_tag_string").is_some_and(|t| matches!(t.as_str(), "dvh1" | "dvhe" | "dva1" | "dvav")),
        hdr10_plus: has_side_data("HDR10+") || has_side_data("SMPTE2094-40"),
        duration_secs: stream_duration(s),
    })
}

/// Matroska's per-track `DURATION` tag (`DURATION-eng` from older mkvmerge) is preferred:
/// ffprobe reports the container's duration for some subtitle streams.
fn stream_duration(s: &Value) -> Option<f64> {
    let tagged = s
        .get("tags")
        .and_then(Value::as_object)
        .and_then(|m| m.iter().find(|(k, _)| k.to_ascii_uppercase().starts_with("DURATION")))
        .and_then(|(_, v)| v.as_str())
        .and_then(parse_hms);
    tagged.or_else(|| num_field(s, "duration")).filter(|d| *d > 0.0)
}

/// Parses `HH:MM:SS.fraction`.
fn parse_hms(v: &str) -> Option<f64> {
    let mut parts = v.trim().split(':');
    let (h, m, sec) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    Some(h.parse::<f64>().ok()? * 3600.0 + m.parse::<f64>().ok()? * 60.0 + sec.parse::<f64>().ok()?)
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty() && *s != "unknown").map(str::to_string)
}

fn num_field(v: &Value, key: &str) -> Option<f64> {
    match v.get(key)? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}
