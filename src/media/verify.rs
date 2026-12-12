use super::plan::JobPlan;
use super::probe::{MediaInfo, StreamKind};
use crate::config::profile::Codec;
use crate::config::server::VerifyConfig;

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Ok,
    /// Output is valid but not small enough to be worth keeping.
    NotSmaller { source: u64, output: u64 },
    Invalid(String),
}

/// Checks an output file against its source and plan.
pub fn verify(
    source: &MediaInfo,
    output: &MediaInfo,
    output_size: u64,
    plan: &JobPlan,
    encoded_codec: Option<Codec>,
    min_savings_percent: f64,
    cfg: &VerifyConfig,
) -> Verdict {
    let expected = source.kept_duration(&plan.keep);
    let tolerance = cfg.duration_tolerance_secs.max(expected * cfg.duration_tolerance_percent / 100.0);
    if (expected - output.duration_secs).abs() > tolerance {
        return Verdict::Invalid(format!(
            "duration {:.2}s differs from the kept streams' {expected:.2}s by more than {tolerance:.2}s",
            output.duration_secs
        ));
    }
    let count = |k| output.of_kind(k).count();
    let actual = (count(StreamKind::Video), count(StreamKind::Audio), count(StreamKind::Subtitle));
    let e = &plan.expected;
    if actual != (e.video, e.audio, e.subtitle) {
        return Verdict::Invalid(format!(
            "stream counts (video, audio, subtitle) {actual:?} != expected {:?}",
            (e.video, e.audio, e.subtitle)
        ));
    }
    if let Some(codec) = encoded_codec {
        let main = output.of_kind(StreamKind::Video).find(|s| !s.attached_pic);
        if main.map(|s| s.codec.as_str()) != Some(codec.probe_name()) {
            return Verdict::Invalid(format!("video codec is not {}", codec.probe_name()));
        }
        let limit = source.size_bytes as f64 * (1.0 - min_savings_percent / 100.0);
        if output_size as f64 > limit {
            return Verdict::NotSmaller { source: source.size_bytes, output: output_size };
        }
    }
    Verdict::Ok
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::media::probe::parse;

    fn stream(index: u32, kind: &str, duration: Option<&str>) -> serde_json::Value {
        let mut s = json!({ "index": index, "codec_type": kind, "codec_name": "x" });
        if let Some(d) = duration {
            s["tags"] = json!({ "DURATION": d });
        }
        s
    }

    fn info(duration: f64, streams: Vec<serde_json::Value>) -> MediaInfo {
        parse(&json!({ "format": { "duration": duration.to_string(), "size": "1000" }, "streams": streams })).unwrap()
    }

    fn plan(keep: &[u32]) -> JobPlan {
        serde_json::from_value(json!({
            "kind": "remux", "keep": keep, "video": null, "set_first_audio_default": false,
            "output_extension": "mkv", "tag": null, "expected": { "video": 1, "audio": 1, "subtitle": 0 }, "summary": []
        }))
        .unwrap()
    }

    #[test]
    fn dropping_a_longer_dub_shortens_the_expected_duration() {
        // Regretting You: the Italian dub runs 2:42 past the video and the English audio.
        let source = info(7111.466, vec![
            stream(0, "video", Some("01:55:49.318000000")),
            stream(1, "audio", Some("01:58:31.466000000")),
            stream(2, "audio", Some("01:55:49.354000000")),
        ]);
        let output = info(6949.35, vec![stream(0, "video", None), stream(1, "audio", None)]);
        let cfg = VerifyConfig::default();
        assert_eq!(verify(&source, &output, 1, &plan(&[0, 2]), None, 0.0, &cfg), Verdict::Ok);

        let truncated = info(6000.0, vec![stream(0, "video", None), stream(1, "audio", None)]);
        assert!(matches!(verify(&source, &truncated, 1, &plan(&[0, 2]), None, 0.0, &cfg), Verdict::Invalid(_)));
        assert!(matches!(verify(&source, &output, 1, &plan(&[0, 1]), None, 0.0, &cfg), Verdict::Invalid(_)));
    }

    #[test]
    fn untagged_streams_fall_back_to_the_container_duration() {
        let source = info(3600.0, vec![stream(0, "video", None), stream(1, "audio", None)]);
        assert_eq!(source.kept_duration(&[0, 1]), 3600.0);
        let tagged = info(3600.0, vec![stream(0, "video", Some("02:00:00.000"))]);
        assert_eq!(tagged.kept_duration(&[0]), 3600.0);
    }
}
