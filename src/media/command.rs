use std::ffi::OsString;
use std::path::Path;

use super::encoders::ResolvedEncoder;
use super::plan::JobPlan;
use crate::config::profile::Codec;

/// Builds the ffmpeg argument list for a job. Progress is written to stdout as key=value lines.
pub fn build(plan: &JobPlan, encoder: Option<&ResolvedEncoder>, input: &Path, output: &Path) -> Vec<OsString> {
    let s = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
    let mut a = s(&["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats", "-progress", "pipe:1"]);
    if let Some(enc) = encoder {
        a.extend(enc.input_args.iter().map(OsString::from));
    }
    a.push("-i".into());
    a.push(input.into());
    for i in &plan.keep {
        a.push("-map".into());
        a.push(format!("0:{i}").into());
    }
    let mp4_family = plan.output_extension != "mkv";
    a.extend(s(&["-map_chapters", "0", "-map_metadata", "0", "-c", "copy"]));

    if let (Some(video), Some(enc)) = (&plan.video, encoder)
        && let Some(k) = plan.keep.iter().position(|i| *i == video.stream)
    {
        a.extend(s(&[&format!("-c:{k}"), &enc.name]));
        a.extend(enc.args.iter().map(OsString::from));
        let filters: Vec<&str> = [video.filter.as_deref(), enc.video_filter.as_deref()].into_iter().flatten().collect();
        if !filters.is_empty() {
            a.extend(s(&[&format!("-filter:{k}"), &filters.join(",")]));
        }
        for (flag, value) in [
            ("-color_primaries", &video.color_primaries),
            ("-color_trc", &video.color_transfer),
            ("-colorspace", &video.color_space),
        ] {
            if let Some(v) = value {
                a.extend(s(&[&format!("{flag}:{k}"), v]));
            }
        }
        if mp4_family && enc.codec == Codec::Hevc {
            a.extend(s(&[&format!("-tag:{k}"), "hvc1"]));
        }
    }
    for k in plan.keep.iter().enumerate().filter(|(_, i)| plan.to_srt.contains(i)).map(|(k, _)| k) {
        a.extend(s(&[&format!("-c:{k}"), "srt"]));
    }
    a.extend(s(&["-max_muxing_queue_size", "9999"]));
    if plan.set_first_audio_default {
        a.extend(s(&["-disposition:a:0", "+default"]));
    }
    if let Some((key, value)) = &plan.tag {
        a.extend(s(&["-metadata", &format!("{key}={value}")]));
        if mp4_family {
            a.extend(s(&["-movflags", "+use_metadata_tags"]));
        }
    }
    a.push(output.into());
    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::worker::JobKind;
    use crate::media::plan::{StreamCounts, VideoPlan};

    fn plan(video: bool, ext: &str) -> JobPlan {
        JobPlan {
            kind: if video { JobKind::Encode } else { JobKind::Remux },
            keep: vec![0, 2, 4],
            video: video.then(|| VideoPlan {
                stream: 2,
                source_codec: "h264".into(),
                targets: vec![Codec::Hevc],
                ten_bit: false,
                allow_software: false,
                filter: Some("scale=-2:720".into()),
                color_primaries: Some("bt709".into()),
                color_transfer: None,
                color_space: None,
            }),
            set_first_audio_default: true,
            output_extension: ext.into(),
            tag: Some(("AURARR".into(), "encoded".into())),
            expected: StreamCounts::default(),
            summary: vec![],
            to_srt: vec![4],
        }
    }

    fn enc() -> ResolvedEncoder {
        ResolvedEncoder {
            name: "hevc_nvenc".into(),
            codec: Codec::Hevc,
            input_args: vec!["-hwaccel".into(), "auto".into()],
            args: vec!["-cq".into(), "26".into()],
            video_filter: Some("hwupload".into()),
        }
    }

    fn joined(v: Vec<OsString>) -> String {
        v.iter().map(|x| x.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn remux_copies_mapped_streams() {
        let out = joined(build(&plan(false, "mkv"), None, Path::new("in.mkv"), Path::new("out.mkv")));
        assert!(out.contains("-map 0:0 -map 0:2 -map 0:4"));
        assert!(out.contains("-c copy"));
        assert!(!out.contains("-c:1"));
        assert!(out.contains("-disposition:a:0 +default"));
        assert!(out.contains("-c:2 srt"));
        assert!(out.ends_with("out.mkv"));
    }

    #[test]
    fn encode_uses_output_index_and_mp4_flags() {
        let out = joined(build(&plan(true, "mp4"), Some(&enc()), Path::new("in.mp4"), Path::new("out.mp4")));
        assert!(out.contains("-hwaccel auto -i in.mp4"));
        assert!(out.contains("-c:1 hevc_nvenc -cq 26"));
        assert!(out.contains("-filter:1 scale=-2:720,hwupload"));
        assert!(out.contains("-color_primaries:1 bt709"));
        assert!(out.contains("-tag:1 hvc1"));
        assert!(out.contains("-metadata AURARR=encoded -movflags +use_metadata_tags"));
    }
}
