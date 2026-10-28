use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::profile::Codec;
use crate::config::server::EncoderOverride;

/// A fully specified ffmpeg video encoder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EncoderDef {
    pub name: String,
    pub codec: Codec,
    pub hardware: bool,
    pub input_args: Vec<String>,
    pub args: Vec<String>,
    /// None when the encoder cannot produce 10-bit output.
    pub args_10bit: Option<Vec<String>>,
    pub video_filter: Option<String>,
}

/// An encoder a worker has verified with a test encode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerEncoder {
    pub name: String,
    pub ten_bit: bool,
}

/// What the server tells a worker to run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedEncoder {
    pub name: String,
    pub codec: Codec,
    pub input_args: Vec<String>,
    pub args: Vec<String>,
    pub video_filter: Option<String>,
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn def(name: &str, codec: Codec, hw: bool, args: &[&str], ten: Option<&[&str]>) -> EncoderDef {
    EncoderDef {
        name: name.into(),
        codec,
        hardware: hw,
        input_args: vec![],
        args: s(args),
        args_10bit: ten.map(s),
        video_filter: None,
    }
}

/// Built-in encoders in default preference order: hardware first, software last.
pub fn builtin() -> Vec<EncoderDef> {
    use Codec::*;
    const MAIN10_P010: &[&str] = &["-profile:v", "main10", "-pix_fmt", "p010le"];
    const P010: &[&str] = &["-pix_fmt", "p010le"];
    const YUV10: &[&str] = &["-pix_fmt", "yuv420p10le"];
    let mut vaapi_hevc = def("hevc_vaapi", Hevc, true, &["-qp", "24"], None);
    vaapi_hevc.input_args = s(&["-vaapi_device", "/dev/dri/renderD128"]);
    vaapi_hevc.video_filter = Some("format=nv12,hwupload".into());
    let mut vaapi_av1 = def("av1_vaapi", Av1, true, &["-qp", "28"], None);
    vaapi_av1.input_args = vaapi_hevc.input_args.clone();
    vaapi_av1.video_filter = vaapi_hevc.video_filter.clone();
    vec![
        def("hevc_nvenc", Hevc, true, &["-preset", "p5", "-tune", "hq", "-rc", "vbr", "-cq", "26", "-b:v", "0"], Some(MAIN10_P010)),
        def("hevc_videotoolbox", Hevc, true, &["-q:v", "60"], Some(MAIN10_P010)),
        def("hevc_qsv", Hevc, true, &["-preset", "medium", "-global_quality", "24"], Some(MAIN10_P010)),
        def("hevc_amf", Hevc, true, &["-quality", "quality", "-rc", "cqp", "-qp_i", "24", "-qp_p", "24"], Some(MAIN10_P010)),
        vaapi_hevc,
        def("libx265", Hevc, false, &["-preset", "medium", "-crf", "24", "-x265-params", "log-level=error"], Some(YUV10)),
        def("av1_nvenc", Av1, true, &["-preset", "p5", "-rc", "vbr", "-cq", "32", "-b:v", "0"], Some(P010)),
        def("av1_qsv", Av1, true, &["-preset", "medium", "-global_quality", "28"], Some(P010)),
        def("av1_amf", Av1, true, &["-quality", "quality", "-rc", "cqp", "-qp_i", "28", "-qp_p", "28"], Some(P010)),
        vaapi_av1,
        def("libsvtav1", Av1, false, &["-preset", "8", "-crf", "32"], Some(YUV10)),
        def("h264_nvenc", H264, true, &["-preset", "p5", "-rc", "vbr", "-cq", "23", "-b:v", "0"], None),
        def("h264_videotoolbox", H264, true, &["-q:v", "60"], None),
        def("h264_qsv", H264, true, &["-preset", "medium", "-global_quality", "23"], None),
        def("h264_amf", H264, true, &["-quality", "quality", "-rc", "cqp", "-qp_i", "22", "-qp_p", "22"], None),
        def("libx264", H264, false, &["-preset", "medium", "-crf", "21"], None),
    ]
}

/// Built-in encoders with config overrides applied. Order is the default preference.
#[derive(Debug, Clone)]
pub struct EncoderTable {
    defs: Vec<EncoderDef>,
}

impl EncoderTable {
    pub fn new(overrides: &BTreeMap<String, EncoderOverride>) -> Result<Self> {
        let mut defs = builtin();
        for (name, o) in overrides {
            let existing = defs.iter_mut().find(|d| &d.name == name);
            let d = match existing {
                Some(d) => d,
                None => {
                    let Some(codec) = o.codec else {
                        bail!("encoder '{name}' is not built in; set its `codec`");
                    };
                    defs.push(def(name, codec, o.hardware.unwrap_or(true), &[], None));
                    defs.last_mut().expect("just pushed")
                }
            };
            apply(d, o);
        }
        Ok(Self { defs })
    }

    pub fn get(&self, name: &str) -> Option<&EncoderDef> {
        self.defs.iter().find(|d| d.name == name)
    }

    /// Picks the first worker encoder that satisfies the job, trying target codecs in order.
    pub fn select(
        &self,
        targets: &[Codec],
        ten_bit: bool,
        allow_software: bool,
        worker: &[WorkerEncoder],
    ) -> Option<ResolvedEncoder> {
        targets.iter().find_map(|codec| {
            worker.iter().find_map(|we| {
                let d = self.get(&we.name)?;
                let ok = d.codec == *codec
                    && (d.hardware || allow_software)
                    && (!ten_bit || (we.ten_bit && d.args_10bit.is_some()));
                ok.then(|| resolve(d, ten_bit))
            })
        })
    }
}

fn apply(d: &mut EncoderDef, o: &EncoderOverride) {
    if let Some(c) = o.codec {
        d.codec = c;
    }
    if let Some(h) = o.hardware {
        d.hardware = h;
    }
    if let Some(a) = &o.input_args {
        d.input_args = a.clone();
    }
    if let Some(a) = &o.args {
        d.args = a.clone();
    }
    if let Some(a) = &o.args_10bit {
        d.args_10bit = (!a.is_empty()).then(|| a.clone());
    }
    if let Some(f) = &o.video_filter {
        d.video_filter = (!f.is_empty()).then(|| f.clone());
    }
}

fn resolve(d: &EncoderDef, ten_bit: bool) -> ResolvedEncoder {
    let mut args = d.args.clone();
    if ten_bit {
        args.extend(d.args_10bit.clone().unwrap_or_default());
    }
    ResolvedEncoder {
        name: d.name.clone(),
        codec: d.codec,
        input_args: d.input_args.clone(),
        args,
        video_filter: d.video_filter.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn we(name: &str, ten_bit: bool) -> WorkerEncoder {
        WorkerEncoder { name: name.into(), ten_bit }
    }

    #[test]
    fn selects_by_target_order_then_worker_order() {
        let t = EncoderTable::new(&BTreeMap::new()).unwrap();
        let w = [we("libx265", true), we("hevc_videotoolbox", true), we("av1_nvenc", true)];
        let r = t.select(&[Codec::Av1, Codec::Hevc], false, false, &w).unwrap();
        assert_eq!(r.name, "av1_nvenc");
        let r = t.select(&[Codec::Hevc], false, false, &w).unwrap();
        assert_eq!(r.name, "hevc_videotoolbox");
        let r = t.select(&[Codec::Hevc], false, true, &w).unwrap();
        assert_eq!(r.name, "libx265");
    }

    #[test]
    fn ten_bit_requires_support() {
        let t = EncoderTable::new(&BTreeMap::new()).unwrap();
        assert!(t.select(&[Codec::H264], true, true, &[we("h264_nvenc", true)]).is_none());
        let r = t.select(&[Codec::Hevc], true, false, &[we("hevc_nvenc", true)]).unwrap();
        assert!(r.args.contains(&"p010le".to_string()));
        assert!(t.select(&[Codec::Hevc], true, false, &[we("hevc_nvenc", false)]).is_none());
    }

    #[test]
    fn overrides_apply_and_custom_needs_codec() {
        let o = BTreeMap::from([("hevc_nvenc".to_string(), EncoderOverride { args: Some(s(&["-cq", "20"])), ..Default::default() })]);
        let t = EncoderTable::new(&o).unwrap();
        assert_eq!(t.get("hevc_nvenc").unwrap().args, s(&["-cq", "20"]));
        let bad = BTreeMap::from([("my_enc".to_string(), EncoderOverride::default())]);
        assert!(EncoderTable::new(&bad).is_err());
    }
}
