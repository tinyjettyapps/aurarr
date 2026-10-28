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
    let tolerance = cfg.duration_tolerance_secs.max(source.duration_secs * cfg.duration_tolerance_percent / 100.0);
    let diff = (source.duration_secs - output.duration_secs).abs();
    if diff > tolerance {
        return Verdict::Invalid(format!(
            "duration {:.2}s differs from source {:.2}s by more than {tolerance:.2}s",
            output.duration_secs, source.duration_secs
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
