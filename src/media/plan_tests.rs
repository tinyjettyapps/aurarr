use std::collections::HashMap;

use super::*;
use crate::media::probe::StreamInfo;

fn stream(index: u32, kind: StreamKind, codec: &str, lang: Option<&str>) -> StreamInfo {
    StreamInfo {
        index,
        kind,
        codec: codec.into(),
        language: lang.map(str::to_string),
        forced: false,
        default: false,
        attached_pic: false,
        codec_tag: None,
        field_order: None,
        pix_fmt: Some("yuv420p".into()),
        color_primaries: None,
        color_transfer: None,
        color_space: None,
        dolby_vision: false,
        hdr10_plus: false,
        duration_secs: None,
    }
}

fn media(streams: Vec<StreamInfo>) -> MediaInfo {
    MediaInfo {
        format_name: "matroska,webm".into(),
        duration_secs: 3600.0,
        size_bytes: 8 * 1024 * 1024 * 1024,
        bitrate_kbps: Some(18_000),
        tags: vec![],
        streams,
    }
}

fn sample() -> MediaInfo {
    let mut eng = stream(1, StreamKind::Audio, "aac", Some("eng"));
    eng.default = true;
    let mut forced = stream(5, StreamKind::Subtitle, "subrip", Some("fre"));
    forced.forced = true;
    media(vec![
        stream(0, StreamKind::Video, "h264", None),
        eng,
        stream(2, StreamKind::Audio, "aac", Some("jpn")),
        stream(3, StreamKind::Audio, "aac", None),
        stream(4, StreamKind::Subtitle, "subrip", Some("eng")),
        forced,
        stream(6, StreamKind::Subtitle, "ass", Some("ger")),
    ])
}

fn profile(json: serde_json::Value) -> Profile {
    serde_json::from_value(json).unwrap()
}

fn run(info: &MediaInfo, p: &Profile, orig: OriginalLanguage) -> Decision {
    let langs = LanguageTable::new(&HashMap::new());
    plan(&PlanInput { info, profile: p, original: &orig, langs: &langs, processed_tag: "AURARR", source_ext: "mkv" })
}

fn job(d: Decision) -> JobPlan {
    match d {
        Decision::Job(j) => *j,
        other => panic!("expected job, got {other:?}"),
    }
}

fn original_only() -> Profile {
    profile(serde_json::json!({ "audio": { "keep": ["original"], "keep_untagged": false } }))
}

#[test]
fn original_known_and_matched_drops_others() {
    let j = job(run(&sample(), &original_only(), OriginalLanguage::Known("Japanese".into())));
    assert_eq!(j.keep, vec![0, 2, 4, 5, 6]);
    assert_eq!(j.kind, JobKind::Remux);
    assert!(j.set_first_audio_default, "default eng track dropped");
    assert_eq!(j.expected.audio, 1);
}

#[test]
fn original_unknown_leaves_audio_untouched() {
    let d = run(&sample(), &original_only(), OriginalLanguage::Unknown);
    assert!(matches!(d, Decision::Skip { transient: false, .. }), "{d:?}");
}

#[test]
fn original_not_present_in_file_leaves_audio_untouched() {
    let d = run(&sample(), &original_only(), OriginalLanguage::Known("Korean".into()));
    assert!(matches!(d, Decision::Skip { transient: false, .. }), "{d:?}");
}

#[test]
fn gate_failure_suppresses_drop_list_too() {
    let p = profile(serde_json::json!({ "audio": { "keep": ["original"], "drop": ["eng"] } }));
    let d = run(&sample(), &p, OriginalLanguage::Unknown);
    assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
}

#[test]
fn arr_unavailable_is_transient() {
    let d = run(&sample(), &original_only(), OriginalLanguage::Unavailable("timeout".into()));
    assert!(matches!(d, Decision::Skip { transient: true, .. }), "{d:?}");
}

#[test]
fn never_removes_every_audio_track() {
    let p = profile(serde_json::json!({ "audio": { "keep": ["kor"], "keep_untagged": false } }));
    let d = run(&sample(), &p, OriginalLanguage::Unknown);
    assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
}

#[test]
fn subtitles_keep_list_and_forced() {
    let p = profile(serde_json::json!({ "subtitles": { "keep": ["eng"] } }));
    let j = job(run(&sample(), &p, OriginalLanguage::Unknown));
    assert_eq!(j.keep, vec![0, 1, 2, 3, 4, 5]);
    let p = profile(serde_json::json!({ "subtitles": { "keep": [], "keep_forced": false } }));
    let j = job(run(&sample(), &p, OriginalLanguage::Unknown));
    assert_eq!(j.expected.subtitle, 0);
}

#[test]
fn default_profile_changes_nothing() {
    let d = run(&sample(), &Profile::default(), OriginalLanguage::Unknown);
    assert!(matches!(d, Decision::Skip { transient: false, .. }), "{d:?}");
}

#[test]
fn video_encodes_when_threshold_exceeded() {
    let p = profile(serde_json::json!({ "video": { "enabled": true, "min_bitrate_kbps": 10000 } }));
    let j = job(run(&sample(), &p, OriginalLanguage::Unknown));
    assert_eq!(j.kind, JobKind::Encode);
    assert_eq!(j.tag, Some(("AURARR".into(), TAG_ENCODED.into())));
    let p = profile(serde_json::json!({ "video": { "enabled": true, "min_bitrate_kbps": 20000 } }));
    assert!(matches!(run(&sample(), &p, OriginalLanguage::Unknown), Decision::Skip { .. }));
}

#[test]
fn video_skips_target_codec_tagged_hdr_and_dv() {
    let p = profile(serde_json::json!({ "video": { "enabled": true, "skip_codecs": [] } }));
    let mut info = sample();
    info.streams[0].codec = "hevc".into();
    assert!(matches!(run(&info, &p, OriginalLanguage::Unknown), Decision::Skip { .. }));

    let mut info = sample();
    info.tags.push(("aurarr".into(), "skip-encode".into()));
    assert!(matches!(run(&info, &p, OriginalLanguage::Unknown), Decision::Skip { .. }));

    let mut info = sample();
    info.streams[0].color_transfer = Some("smpte2084".into());
    assert!(matches!(run(&info, &p, OriginalLanguage::Unknown), Decision::Skip { .. }));

    let mut info = sample();
    info.streams[0].dolby_vision = true;
    let p = profile(serde_json::json!({ "video": { "enabled": true }, "audio": { "keep": ["eng"] }, "dolby_vision": "remux_only" }));
    let j = job(run(&info, &p, OriginalLanguage::Known("English".into())));
    assert_eq!(j.kind, JobKind::Remux);
    let p = profile(serde_json::json!({ "audio": { "keep": ["eng"] } }));
    assert!(matches!(run(&info, &p, OriginalLanguage::Unknown), Decision::Skip { .. }));
}

#[test]
fn mp4_output_rejects_non_mov_text_subtitles() {
    let p = profile(serde_json::json!({ "audio": { "keep": ["eng"] }, "output_extension": "mp4" }));
    assert!(matches!(run(&sample(), &p, OriginalLanguage::Unknown), Decision::Skip { .. }));
}

#[test]
fn dvd_subtitles_stay_in_mp4_and_mov_but_not_m4v() {
    let info = media(vec![
        stream(0, StreamKind::Video, "h264", None),
        stream(1, StreamKind::Audio, "ac3", Some("eng")),
        stream(2, StreamKind::Audio, "ac3", Some("zho")),
        stream(3, StreamKind::Subtitle, "dvd_subtitle", Some("eng")),
    ]);
    let langs = LanguageTable::new(&HashMap::new());
    let orig = OriginalLanguage::Known("Chinese".into());
    let p = profile(serde_json::json!({ "audio": { "keep": ["original"] } }));
    let input = PlanInput { info: &info, profile: &p, original: &orig, langs: &langs, processed_tag: "T", source_ext: "mp4" };
    assert_eq!(job(plan(&input)).keep, vec![0, 2, 3]);
    assert_eq!(job(plan(&PlanInput { source_ext: "mov", ..input })).keep, vec![0, 2, 3]);
    assert!(matches!(plan(&PlanInput { source_ext: "m4v", ..input }), Decision::Skip { .. }));
}

#[test]
fn unsupported_source_container_needs_output_extension() {
    let info = sample();
    let p = profile(serde_json::json!({ "audio": { "keep": ["eng"] } }));
    let langs = LanguageTable::new(&HashMap::new());
    let input = PlanInput {
        info: &info,
        profile: &p,
        original: &OriginalLanguage::Unknown,
        langs: &langs,
        processed_tag: "AURARR",
        source_ext: "avi",
    };
    assert!(matches!(plan(&input), Decision::Skip { .. }));
}

#[test]
fn drop_never_removes_the_original_track() {
    let p = profile(serde_json::json!({ "audio": { "keep": ["original", "eng"], "drop": ["jpn"], "keep_untagged": false } }));
    let j = job(run(&sample(), &p, OriginalLanguage::Known("Japanese".into())));
    assert_eq!(j.keep, vec![0, 1, 2, 4, 5, 6]);
}

#[test]
fn padded_original_token_still_gates() {
    let p = profile(serde_json::json!({ "audio": { "keep": [" Original "], "keep_untagged": false } }));
    let d = run(&sample(), &p, OriginalLanguage::Unknown);
    assert!(matches!(d, Decision::Skip { .. }), "audio must stay untouched: {d:?}");
}

#[test]
fn subtitles_untouched_when_original_unknown() {
    let p = profile(serde_json::json!({ "subtitles": { "keep": ["original"], "keep_forced": false } }));
    assert!(matches!(run(&sample(), &p, OriginalLanguage::Unknown), Decision::Skip { .. }));
    let j = job(run(&sample(), &p, OriginalLanguage::Known("German".into())));
    assert_eq!(j.keep, vec![0, 1, 2, 3, 6]);
}

#[test]
fn data_streams_kept_or_file_skipped() {
    let gpmd = StreamInfo { codec_tag: Some("gpmd".into()), ..stream(3, StreamKind::Data, "bin_data", None) };
    let info = media(vec![
        stream(0, StreamKind::Video, "h264", None),
        stream(1, StreamKind::Audio, "aac", Some("eng")),
        stream(2, StreamKind::Subtitle, "mov_text", Some("eng")),
        gpmd,
    ]);
    let langs = LanguageTable::new(&HashMap::new());
    let orig = OriginalLanguage::Unknown;
    let p = profile(serde_json::json!({}));
    let input = PlanInput { info: &info, profile: &p, original: &orig, langs: &langs, processed_tag: "T", source_ext: "mp4" };
    assert!(matches!(plan(&input), Decision::Skip { .. }), "an empty profile must not strip telemetry");
    let p = profile(serde_json::json!({ "output_extension": "mkv", "keep_data_streams": false }));
    let j = job(plan(&PlanInput { profile: &p, ..input }));
    assert_eq!(j.keep, vec![0, 1, 2]);
    assert_eq!(j.to_srt, vec![2]);
}

#[test]
fn derived_tracks_are_ignored() {
    let tagged = |index, tag: &str| StreamInfo { codec_tag: Some(tag.into()), ..stream(index, StreamKind::Data, "bin_data", None) };
    let info = media(vec![
        stream(0, StreamKind::Video, "h264", None),
        stream(1, StreamKind::Audio, "aac", Some("eng")),
        tagged(2, "text"),
        tagged(3, "tmcd"),
    ]);
    let langs = LanguageTable::new(&HashMap::new());
    let orig = OriginalLanguage::Unknown;
    let p = profile(serde_json::json!({}));
    let input = PlanInput { info: &info, profile: &p, original: &orig, langs: &langs, processed_tag: "T", source_ext: "mp4" };
    assert!(matches!(plan(&input), Decision::Skip { .. }), "chapter/timecode tracks must not trigger a job");
    let p = profile(serde_json::json!({ "output_extension": "mkv" }));
    let input = PlanInput { profile: &p, ..input };
    assert!(matches!(plan(&input), Decision::Skip { .. }));
}

#[test]
fn require_original_gates_lists_without_original() {
    let p = profile(serde_json::json!({ "audio": { "keep": ["eng"] } }));
    assert!(matches!(run(&sample(), &p, OriginalLanguage::Unknown), Decision::Skip { .. }));
    let p = profile(serde_json::json!({ "audio": { "keep": ["eng"], "require_original": false } }));
    assert!(matches!(run(&sample(), &p, OriginalLanguage::Unknown), Decision::Job(_)));
}

#[test]
fn skip_when_only_skips_minor_track_drops() {
    let subs_only = serde_json::json!({ "subtitles": { "keep": ["eng"] } });
    assert!(matches!(run(&sample(), &profile(subs_only.clone()), OriginalLanguage::Unknown), Decision::Job(_)));
    let mut p = subs_only;
    p["skip_when_only"] = serde_json::json!(["subtitles"]);
    match run(&sample(), &profile(p), OriginalLanguage::Unknown) {
        Decision::Skip { reason, transient: false } => assert!(reason.starts_with("only subtitles would change"), "{reason}"),
        other => panic!("expected skip, got {other:?}"),
    }
}

#[test]
fn skip_when_only_runs_jobs_with_other_changes() {
    let japanese = || OriginalLanguage::Known("Japanese".into());
    let mut p = serde_json::json!({
        "audio": { "keep": ["original"], "keep_untagged": false },
        "subtitles": { "keep": ["eng"] },
        "skip_when_only": ["subtitles"]
    });
    assert_eq!(job(run(&sample(), &profile(p.clone()), japanese())).keep, vec![0, 2, 4, 5]);
    p["skip_when_only"] = serde_json::json!(["subtitles", "audio"]);
    assert!(matches!(run(&sample(), &profile(p.clone()), japanese()), Decision::Skip { .. }));
    p["video"] = serde_json::json!({ "enabled": true, "min_gb_per_hour": 1.0 });
    assert_eq!(job(run(&sample(), &profile(p), japanese())).kind, JobKind::Encode);
}
