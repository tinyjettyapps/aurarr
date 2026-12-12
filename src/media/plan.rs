use serde::{Deserialize, Serialize};

use super::probe::{MediaInfo, StreamInfo, StreamKind};
use super::tracks::{audio_gated, select_audio, select_subtitles, uses_original};
use crate::config::Profile;
use crate::config::profile::{Codec, DolbyVisionPolicy, HdrPolicy, TrackChange};
use crate::config::worker::JobKind;
use crate::lang::LanguageTable;

pub const TAG_ENCODED: &str = "encoded";
pub const TAG_SKIP_ENCODE: &str = "skip-encode";
const OUTPUT_CONTAINERS: &[&str] = &["mkv", "mp4", "m4v", "mov"];

/// Original language as reported by the arr for the file's movie/series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginalLanguage {
    Known(String),
    /// The arr has no usable value, or the library has no arr configured.
    Unknown,
    /// The arr could not be reached; retry later.
    Unavailable(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VideoPlan {
    pub stream: u32,
    pub source_codec: String,
    pub targets: Vec<Codec>,
    pub ten_bit: bool,
    pub allow_software: bool,
    pub filter: Option<String>,
    pub color_primaries: Option<String>,
    pub color_transfer: Option<String>,
    pub color_space: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamCounts {
    pub video: usize,
    pub audio: usize,
    pub subtitle: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JobPlan {
    pub kind: JobKind,
    /// Input stream indexes to keep, in source order.
    pub keep: Vec<u32>,
    pub video: Option<VideoPlan>,
    pub set_first_audio_default: bool,
    /// Input subtitle indexes converted to SubRip (mov_text cannot be stream-copied into MKV).
    #[serde(default)]
    pub to_srt: Vec<u32>,
    pub output_extension: String,
    /// Processed tag (key, value) written into the output.
    pub tag: Option<(String, String)>,
    pub expected: StreamCounts,
    pub summary: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Skip { reason: String, transient: bool },
    Job(Box<JobPlan>),
}

pub struct PlanInput<'a> {
    pub info: &'a MediaInfo,
    pub profile: &'a Profile,
    pub original: &'a OriginalLanguage,
    pub langs: &'a LanguageTable,
    pub processed_tag: &'a str,
    pub source_ext: &'a str,
}

fn skip(reason: impl Into<String>, transient: bool) -> Decision {
    Decision::Skip { reason: reason.into(), transient }
}

pub fn plan(input: &PlanInput) -> Decision {
    let PlanInput { info, profile, original, langs, .. } = input;
    if let OriginalLanguage::Unavailable(err) = original
        && (audio_gated(&profile.audio) || uses_original(&profile.subtitles.keep))
    {
        return skip(format!("original language unavailable: {err}"), true);
    }
    let original_codes = match original {
        OriginalLanguage::Known(name) => Some(langs.codes_for(name)),
        _ => None,
    };
    let main_video = info.of_kind(StreamKind::Video).find(|s| !s.attached_pic);
    if main_video.is_some_and(|v| v.dolby_vision) && profile.dolby_vision == DolbyVisionPolicy::Skip {
        return skip("dolby vision (policy: skip)", false);
    }
    let output_extension = profile
        .output_extension
        .clone()
        .unwrap_or_else(|| input.source_ext.to_string())
        .trim_start_matches('.')
        .to_lowercase();
    if !OUTPUT_CONTAINERS.contains(&output_extension.as_str()) {
        return skip(format!("unsupported output container '.{output_extension}'; set output_extension"), false);
    }

    let mut summary = Vec::new();
    let audio: Vec<&StreamInfo> = info.of_kind(StreamKind::Audio).collect();
    let audio_keep = select_audio(&audio, profile, langs, original_codes.as_ref(), &mut summary);
    let subs: Vec<&StreamInfo> = info.of_kind(StreamKind::Subtitle).collect();
    let sub_keep = select_subtitles(&subs, profile, langs, original_codes.as_ref(), &mut summary);

    let mp4_family = output_extension != "mkv";
    if mp4_family && let Some(bad) = subs.iter().find(|s| sub_keep.contains(&s.index) && !mp4_family_holds(&output_extension, &s.codec)) {
        return skip(format!("subtitle codec '{}' cannot be stored in .{output_extension}", bad.codec), false);
    }

    let data_ok = output_extension == "mov";
    if profile.keep_data_streams
        && !data_ok
        && let Some(d) = info.of_kind(StreamKind::Data).find(|s| !is_derived(s))
    {
        let tag = d.codec_tag.as_deref().unwrap_or(&d.codec);
        return skip(format!("data stream '{tag}' cannot be stored in .{output_extension}; set keep_data_streams false or output_extension mov"), false);
    }

    let mut keep = Vec::new();
    for s in info.streams.iter().filter(|s| !is_derived(s)) {
        let kept = match s.kind {
            StreamKind::Video => true,
            StreamKind::Audio => audio_keep.contains(&s.index),
            StreamKind::Subtitle => sub_keep.contains(&s.index),
            StreamKind::Attachment => profile.keep_attachments && !mp4_family,
            // Only QuickTime takes arbitrary data streams (e.g. GoPro telemetry) as a copy.
            StreamKind::Data => profile.keep_data_streams && data_ok,
        };
        if kept {
            keep.push(s.index);
        } else {
            let lang = s.language.as_deref().unwrap_or("und");
            summary.push(format!("drop {:?} #{} ({lang}, {})", s.kind, s.index, s.codec).to_lowercase());
        }
    }

    let video = main_video.and_then(|v| video_plan(v, input, &mut summary));
    let dropped_any = info.streams.iter().any(|s| !is_derived(s) && !keep.contains(&s.index));
    if !dropped_any && video.is_none() {
        let reason = if summary.is_empty() { "no changes".to_string() } else { summary.join("; ") };
        return skip(reason, false);
    }
    if video.is_none()
        && let Some(why) = only_minor_changes(&keep, info, &profile.skip_when_only)
    {
        return skip(format!("{why}; {}", summary.join("; ")), false);
    }

    let default_dropped = audio.iter().any(|a| a.default && !audio_keep.contains(&a.index));
    let kept_of = |k: StreamKind| info.streams.iter().filter(|s| s.kind == k && keep.contains(&s.index)).count();
    let expected = StreamCounts {
        video: kept_of(StreamKind::Video),
        audio: kept_of(StreamKind::Audio),
        subtitle: kept_of(StreamKind::Subtitle),
    };
    let to_srt = match mp4_family {
        true => vec![],
        false => subs.iter().filter(|s| sub_keep.contains(&s.index) && s.codec == "mov_text").map(|s| s.index).collect(),
    };
    let kind = if video.is_some() { JobKind::Encode } else { JobKind::Remux };
    let tag = video.as_ref().map(|_| (input.processed_tag.to_string(), TAG_ENCODED.to_string()));
    Decision::Job(Box::new(JobPlan {
        kind,
        keep,
        video,
        set_first_audio_default: default_dropped && expected.audio > 0,
        to_srt,
        output_extension,
        tag,
        expected,
        summary,
    }))
}

/// Streams the muxer rebuilds from metadata instead of copying: MP4/MOV chapter text tracks
/// (from `-map_chapters`) and timecode tracks (from the `timecode` tag). Neither can be
/// stream-copied, so they are never mapped and never count as dropped.
pub fn is_derived(s: &StreamInfo) -> bool {
    s.kind == StreamKind::Data && matches!(s.codec_tag.as_deref(), Some("tmcd" | "text"))
}

/// True if the plan leaves out any source stream other than derived ones.
pub fn drops_tracks(plan: &JobPlan, source: &MediaInfo) -> bool {
    source.streams.iter().any(|s| !is_derived(s) && !plan.keep.contains(&s.index))
}

/// Some(reason) when every stream left out of `keep` is a change listed in `skip_when_only`,
/// so a track-only job is not worth the transfer. Callers handle video encodes separately.
pub fn only_minor_changes(keep: &[u32], source: &MediaInfo, skip_when_only: &[TrackChange]) -> Option<String> {
    let mut changes = Vec::new();
    for s in source.streams.iter().filter(|s| !is_derived(s) && !keep.contains(&s.index)) {
        let change = match s.kind {
            StreamKind::Subtitle => TrackChange::Subtitles,
            StreamKind::Audio => TrackChange::Audio,
            StreamKind::Attachment => TrackChange::Attachments,
            StreamKind::Data => TrackChange::Data,
            StreamKind::Video => return None,
        };
        if !skip_when_only.contains(&change) {
            return None;
        }
        if !changes.contains(&change) {
            changes.push(change);
        }
    }
    if changes.is_empty() {
        return None;
    }
    let names: Vec<&str> = changes
        .iter()
        .map(|c| match c {
            TrackChange::Subtitles => "subtitles",
            TrackChange::Audio => "audio",
            TrackChange::Attachments => "attachments",
            TrackChange::Data => "data",
        })
        .collect();
    Some(format!("only {} would change (skip_when_only)", names.join(" and ")))
}

fn video_plan(v: &StreamInfo, input: &PlanInput, summary: &mut Vec<String>) -> Option<VideoPlan> {
    let rules = &input.profile.video;
    let info = input.info;
    let not = |summary: &mut Vec<String>, why: &str| {
        summary.push(format!("video not encoded: {why}"));
        None
    };
    if !rules.enabled {
        return None;
    }
    if info.tag(input.processed_tag).is_some() {
        return not(summary, "already processed");
    }
    if v.dolby_vision {
        return not(summary, "dolby vision (policy: remux_only)");
    }
    let codec = v.codec.to_lowercase();
    if rules.skip_codecs.iter().any(|c| c.eq_ignore_ascii_case(&codec)) {
        return not(summary, &format!("codec {codec} in skip_codecs"));
    }
    if rules.targets.iter().any(|t| t.probe_name() == codec) {
        return not(summary, &format!("codec {codec} is already a target"));
    }
    if v.is_hdr() && rules.hdr == HdrPolicy::Skip {
        return not(summary, "HDR (policy: skip)");
    }
    if v.is_interlaced() && !rules.encode_interlaced {
        return not(summary, "interlaced");
    }
    if !thresholds_exceeded(info, rules) {
        return not(summary, "below thresholds");
    }
    summary.push(format!("encode video #{} {codec} -> {:?}", v.index, rules.targets).to_lowercase());
    Some(VideoPlan {
        stream: v.index,
        source_codec: codec,
        targets: rules.targets.clone(),
        ten_bit: v.is_ten_bit(),
        allow_software: rules.allow_software,
        filter: rules.filter.clone(),
        color_primaries: v.color_primaries.clone(),
        color_transfer: v.color_transfer.clone(),
        color_space: v.color_space.clone(),
    })
}

fn thresholds_exceeded(info: &MediaInfo, r: &crate::config::profile::VideoRules) -> bool {
    let size_mb = info.size_bytes as f64 / 1_048_576.0;
    let hours = info.duration_secs / 3600.0;
    let checks = [
        r.min_bitrate_kbps.map(|m| info.bitrate_kbps.is_some_and(|b| b > m)),
        r.min_size_mb.map(|m| size_mb > m as f64),
        r.min_gb_per_hour.map(|m| hours > 0.0 && (size_mb / 1024.0) / hours > m),
    ];
    let set: Vec<bool> = checks.into_iter().flatten().collect();
    set.is_empty() || set.into_iter().any(|x| x)
}

/// Subtitle codecs ffmpeg can stream-copy into an MP4-family container. The m4v (ipod) muxer
/// takes text only; PGS has no MP4 mapping at all.
fn mp4_family_holds(ext: &str, codec: &str) -> bool {
    match codec {
        "mov_text" => true,
        "dvd_subtitle" => matches!(ext, "mp4" | "mov"),
        _ => false,
    }
}

#[cfg(test)]
#[path = "plan_tests.rs"]
mod tests;
