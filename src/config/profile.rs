use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Hevc,
    Av1,
    H264,
}

impl Codec {
    /// The codec name ffprobe reports for this codec.
    pub fn probe_name(self) -> &'static str {
        match self {
            Codec::Hevc => "hevc",
            Codec::Av1 => "av1",
            Codec::H264 => "h264",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HdrPolicy {
    /// Never re-encode HDR video (PQ / HLG). Track cleanup still applies.
    Skip,
    /// Re-encode HDR video as 10-bit, copying color tags. Static mastering metadata may be lost.
    Encode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DolbyVisionPolicy {
    /// Leave Dolby Vision files completely untouched.
    Skip,
    /// Allow track cleanup (stream copy) but never re-encode the video.
    RemuxOnly,
}

/// What to do with a file that has other hard links, e.g. a copy a torrent client still seeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HardlinkPolicy {
    /// Leave it until the other links are gone. Replacing it would keep both versions on disk.
    Skip,
    /// Process it anyway. The other links keep the original, so no space is freed until they go.
    Replace,
}

/// A kind of track change that `skip_when_only` can mark as not worth a job on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrackChange {
    /// Dropping subtitle tracks.
    Subtitles,
    /// Dropping audio tracks.
    Audio,
    /// Dropping attachments (fonts, cover art).
    Attachments,
    /// Dropping data streams.
    Data,
}

/// Rules for audio tracks.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AudioRules {
    /// Languages to keep. Tokens: "*" (all), "original" (from Radarr/Sonarr), a language name, or a code.
    pub keep: Vec<String>,
    /// Languages to always drop, applied after `keep`.
    pub drop: Vec<String>,
    /// Keep tracks with no language tag (or "und").
    pub keep_untagged: bool,
    /// Change audio only when Radarr/Sonarr reports the original language and at least one track
    /// is tagged with it; otherwise leave every audio track as it is. Always on when `keep`
    /// contains "original". Set false to apply lists like ["eng"] without asking the arr.
    pub require_original: bool,
}

impl Default for AudioRules {
    fn default() -> Self {
        Self { keep: vec!["*".into()], drop: vec![], keep_untagged: true, require_original: true }
    }
}

/// Rules for subtitle tracks.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SubtitleRules {
    /// Languages to keep. Same tokens as audio. An empty list drops all subtitles (except forced, if kept).
    /// If "original" is listed and the original language is unknown, subtitles are untouched.
    pub keep: Vec<String>,
    /// Languages to always drop, applied after `keep`.
    pub drop: Vec<String>,
    /// Keep subtitles with no language tag (or "und").
    pub keep_untagged: bool,
    /// Keep forced subtitles regardless of language lists.
    pub keep_forced: bool,
}

impl Default for SubtitleRules {
    fn default() -> Self {
        Self { keep: vec!["*".into()], drop: vec![], keep_untagged: true, keep_forced: true }
    }
}

/// Rules for re-encoding video.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct VideoRules {
    /// Enable video re-encoding.
    pub enabled: bool,
    /// Target codecs in preference order. A worker uses the first one it can encode.
    pub targets: Vec<Codec>,
    /// Source codecs (ffprobe names) that are never re-encoded.
    pub skip_codecs: Vec<String>,
    /// Encode when the overall bitrate exceeds this (kbps).
    pub min_bitrate_kbps: Option<u64>,
    /// Encode when the file size exceeds this (MB).
    pub min_size_mb: Option<u64>,
    /// Encode when size per hour of runtime exceeds this (GB).
    pub min_gb_per_hour: Option<f64>,
    /// Reject the output unless it is at least this many percent smaller than the source.
    pub min_savings_percent: f64,
    /// Allow software encoders (libx265, libsvtav1, ...) when a worker has no hardware encoder.
    pub allow_software: bool,
    pub hdr: HdrPolicy,
    /// Re-encode interlaced sources. Off by default; add a deinterlace `filter` if enabled.
    pub encode_interlaced: bool,
    /// Optional ffmpeg video filter, e.g. "scale=-2:'min(1080,ih)'".
    pub filter: Option<String>,
}

impl Default for VideoRules {
    fn default() -> Self {
        Self {
            enabled: false,
            targets: vec![Codec::Hevc],
            skip_codecs: vec!["hevc".into(), "av1".into()],
            min_bitrate_kbps: None,
            min_size_mb: None,
            min_gb_per_hour: None,
            min_savings_percent: 10.0,
            allow_software: false,
            hdr: HdrPolicy::Skip,
            encode_interlaced: false,
            filter: None,
        }
    }
}

/// A processing profile. Built-in defaults change nothing; set only what you need.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub audio: AudioRules,
    pub subtitles: SubtitleRules,
    pub video: VideoRules,
    pub dolby_vision: DolbyVisionPolicy,
    /// Keep attachment streams (fonts for styled subtitles).
    pub keep_attachments: bool,
    /// Keep data streams such as GoPro telemetry. Only carried into .mov outputs; other containers
    /// cannot take them as a copy. Chapter and timecode tracks are always rebuilt by the muxer.
    pub keep_data_streams: bool,
    /// Output file extension without dot, e.g. "mkv". null keeps the source extension.
    pub output_extension: Option<String>,
    /// Track changes not worth a job on their own. When every planned change is in this list
    /// (and the video is not re-encoded), the file is skipped instead of sent to a worker.
    /// E.g. ["subtitles"] skips files that would only lose subtitles.
    pub skip_when_only: Vec<TrackChange>,
    /// Files with other hard links. Checked at every scan, so a skipped file is processed once
    /// its other copies are deleted.
    pub hardlinked: HardlinkPolicy,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            audio: AudioRules::default(),
            subtitles: SubtitleRules::default(),
            video: VideoRules::default(),
            dolby_vision: DolbyVisionPolicy::Skip,
            keep_attachments: true,
            keep_data_streams: true,
            output_extension: None,
            skip_when_only: vec![],
            hardlinked: HardlinkPolicy::Skip,
        }
    }
}

/// Profile as written in config: any subset of Profile fields plus an optional parent.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ProfileDoc {
    /// Name of the profile to inherit unset fields from.
    pub inherits: Option<String>,
    #[serde(flatten)]
    pub profile: Profile,
}

/// Resolves every profile by merging its JSON over its `inherits` chain, then built-in defaults.
/// A no-op `default` profile exists unless the config defines one.
pub fn resolve_profiles(raw: &BTreeMap<String, Value>) -> Result<BTreeMap<String, Profile>> {
    let mut raw = raw.clone();
    raw.entry("default".into()).or_insert_with(|| Value::Object(Map::new()));
    let raw = &raw;
    raw.keys()
        .map(|name| {
            let merged = merged_value(raw, name, &mut HashSet::new())?;
            let profile: Profile = serde_json::from_value(Value::Object(merged))
                .with_context(|| format!("invalid profile '{name}'"))?;
            Ok((name.clone(), profile))
        })
        .collect()
}

fn merged_value(raw: &BTreeMap<String, Value>, name: &str, seen: &mut HashSet<String>) -> Result<Map<String, Value>> {
    if !seen.insert(name.to_string()) {
        bail!("profile inheritance cycle at '{name}'");
    }
    let mut own = raw
        .get(name)
        .with_context(|| format!("unknown profile '{name}'"))?
        .as_object()
        .with_context(|| format!("profile '{name}' must be an object"))?
        .clone();
    let parent = match own.remove("inherits") {
        None | Some(Value::Null) => return Ok(own),
        Some(Value::String(p)) => p,
        Some(_) => bail!("profile '{name}': inherits must be a string"),
    };
    let mut base = merged_value(raw, &parent, seen)?;
    deep_merge(&mut base, own);
    Ok(base)
}

/// Child values win. Objects merge recursively; arrays and scalars replace.
fn deep_merge(base: &mut Map<String, Value>, child: Map<String, Value>) {
    for (key, value) in child {
        match (base.get_mut(&key), value) {
            (Some(Value::Object(b)), Value::Object(c)) => deep_merge(b, c),
            (_, v) => {
                base.insert(key, v);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw(v: Value) -> BTreeMap<String, Value> {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn child_overrides_parent_and_keeps_rest() {
        let p = resolve_profiles(&raw(json!({
            "default": { "audio": { "keep": ["original"] }, "video": { "enabled": true } },
            "anime": { "inherits": "default", "audio": { "keep": ["original", "eng"] } }
        })))
        .unwrap();
        assert_eq!(p["anime"].audio.keep, vec!["original", "eng"]);
        assert!(p["anime"].video.enabled);
        assert!(p["anime"].audio.keep_untagged);
    }

    #[test]
    fn empty_profile_is_noop_defaults() {
        let p = resolve_profiles(&raw(json!({ "x": {} }))).unwrap();
        assert_eq!(p["x"].audio.keep, vec!["*"]);
        assert!(!p["x"].video.enabled);
        assert_eq!(p["x"].hardlinked, HardlinkPolicy::Skip);
    }

    #[test]
    fn cycle_and_unknown_fields_are_errors() {
        assert!(resolve_profiles(&raw(json!({ "a": { "inherits": "b" }, "b": { "inherits": "a" } }))).is_err());
        assert!(resolve_profiles(&raw(json!({ "a": { "audoi": {} } }))).is_err());
        assert!(resolve_profiles(&raw(json!({ "a": { "inherits": "missing" } }))).is_err());
    }
}
