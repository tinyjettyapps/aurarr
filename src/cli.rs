//! One-shot CLI commands: plan, encoders, scan, jobs, stats.
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::arr::{ArrClient, find_item};
use crate::config::{Config, ServerRuntime};
use crate::lang::LanguageTable;
use crate::media::detect::detect;
use crate::media::plan::{Decision, OriginalLanguage, PlanInput, plan};
use crate::media::probe::{StreamKind, probe};
use crate::protocol::ScanRequest;
use crate::worker::ServerClient;

/// Shows what the server would do to one file, without changing anything.
pub async fn plan_file(config: &Path, file: &Path, profile: Option<String>, original: Option<String>) -> Result<()> {
    let cfg = Config::load(config)?;
    let rt = ServerRuntime::new(cfg.server.context("`plan` needs a server section in the config")?)?;
    let path = file.to_string_lossy();
    let lib = rt.cfg.library_for(&path);
    let profile_name = profile.or_else(|| lib.map(|l| l.profile.clone())).unwrap_or_else(|| "default".into());
    let profile = rt.profiles.get(&profile_name).with_context(|| format!("unknown profile '{profile_name}'"))?;
    let original = match (original, lib.and_then(|l| l.arr.as_ref())) {
        (Some(lang), _) => OriginalLanguage::Known(lang),
        (None, Some(arr)) => {
            let client = ArrClient::new(rt.cfg.arrs[arr].clone(), reqwest::Client::new());
            match client.items().await {
                Ok(items) => find_item(&items, &path).map(|i| i.original.clone()).unwrap_or(OriginalLanguage::Unknown),
                Err(e) => OriginalLanguage::Unavailable(format!("{e:#}")),
            }
        }
        (None, None) => OriginalLanguage::Unknown,
    };
    let info = probe(&rt.cfg.ffprobe_path, file).await?;
    println!("file:     {}", file.display());
    println!("library:  {}", lib.map(|l| l.name.as_str()).unwrap_or("(none)"));
    println!("profile:  {profile_name}");
    println!("original: {original:?}");
    let kbps = info.bitrate_kbps.map(|b| format!("{b} kb/s")).unwrap_or_else(|| "? kb/s".into());
    println!("size:     {:.1} MB, {kbps}, {:.0}s", info.size_bytes as f64 / 1e6, info.duration_secs);
    for s in &info.streams {
        let mut flags = Vec::new();
        if s.default {
            flags.push("default");
        }
        if s.forced {
            flags.push("forced");
        }
        if s.kind == StreamKind::Video && s.is_hdr() {
            flags.push("hdr");
        }
        if s.dolby_vision {
            flags.push("dolby-vision");
        }
        let lang = s.language.as_deref().unwrap_or("-");
        println!("  #{:<2} {:<9} {:<12} {:<5} {}", s.index, format!("{:?}", s.kind).to_lowercase(), s.codec, lang, flags.join(","));
    }
    let langs = LanguageTable::new(&rt.cfg.languages);
    let ext = file.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let input = PlanInput {
        info: &info,
        profile,
        original: &original,
        langs: &langs,
        processed_tag: &rt.cfg.processed_tag,
        source_ext: &ext,
    };
    match plan(&input) {
        Decision::Skip { reason, transient } => {
            println!("decision: skip{} - {reason}", if transient { " (retry later)" } else { "" });
        }
        Decision::Job(job) => {
            println!("decision: {:?} -> .{}", job.kind, job.output_extension);
            println!("  keep streams: {:?}", job.keep);
            job.summary.iter().for_each(|s| println!("  - {s}"));
        }
    }
    Ok(())
}

/// Lists encoders that pass a test encode on this machine.
pub async fn encoders(config: Option<&Path>, ffmpeg: Option<String>) -> Result<()> {
    let worker = match config {
        Some(c) => Config::load(c)?.worker,
        None => None,
    };
    let ffmpeg = ffmpeg.or_else(|| worker.as_ref().map(|w| w.ffmpeg_path.clone())).unwrap_or_else(|| "ffmpeg".into());
    let wanted = worker.and_then(|w| w.encoders);
    let found = detect(&ffmpeg, wanted.as_deref()).await?;
    if found.is_empty() {
        println!("no working encoders found");
    }
    for e in found {
        println!("{:<20} 10-bit: {}", e.name, if e.ten_bit { "yes" } else { "no" });
    }
    Ok(())
}

/// A client for the server named by the config: the local server, else the worker's server_url.
fn client(config: &Path) -> Result<ServerClient> {
    let cfg = Config::load(config)?;
    match (&cfg.server, &cfg.worker) {
        (Some(s), _) => {
            let port = s.listen.rsplit(':').next().unwrap_or("8790");
            ServerClient::new(&format!("http://127.0.0.1:{port}"), &s.token)
        }
        (None, Some(w)) => ServerClient::new(&w.server_url, &w.token),
        (None, None) => bail!("config has neither server nor worker"),
    }
}

pub async fn scan(config: &Path, req: ScanRequest) -> Result<()> {
    let entries = client(config)?.scan(&req).await?;
    if entries.is_empty() {
        println!("nothing new to evaluate");
    }
    for e in entries {
        println!("{:<12} {}", e.outcome, e.path);
        e.details.iter().for_each(|d| println!("{:<12}   {d}", ""));
    }
    Ok(())
}

fn gb(bytes: u64) -> String {
    format!("{:.2} GB", bytes as f64 / 1e9)
}

/// Saved bytes and percent; negative when the output grew.
fn saved(source: u64, output: u64) -> String {
    let diff = source as i64 - output as i64;
    let pct = if source == 0 { 0.0 } else { diff as f64 * 100.0 / source as f64 };
    format!("{:>10} {pct:>5.1}%", format!("{:.2} GB", diff as f64 / 1e9))
}

/// Space saved by finished jobs, per library and kind, plus the `recent` newest jobs.
pub async fn stats(config: &Path, recent: u32) -> Result<()> {
    let view = client(config)?.stats(recent).await?;
    if view.groups.is_empty() {
        println!("no finished jobs yet");
        return Ok(());
    }
    println!("{:<14} {:<7} {:>5} {:>11} {:>11} {:>17}", "library", "kind", "jobs", "before", "after", "saved");
    let (mut jobs, mut src, mut out) = (0, 0, 0);
    for g in &view.groups {
        let kind = format!("{:?}", g.kind).to_lowercase();
        println!("{:<14} {:<7} {:>5} {:>11} {:>11} {}", g.library, kind, g.jobs, gb(g.source_bytes), gb(g.output_bytes), saved(g.source_bytes, g.output_bytes));
        (jobs, src, out) = (jobs + g.jobs, src + g.source_bytes, out + g.output_bytes);
    }
    println!("{:<14} {:<7} {:>5} {:>11} {:>11} {}", "total", "", jobs, gb(src), gb(out), saved(src, out));
    if !view.recent.is_empty() {
        println!();
        println!("{:<6} {:<7} {:>11} {:>11} {:>17}  path", "id", "kind", "before", "after", "saved");
    }
    for j in &view.recent {
        let kind = format!("{:?}", j.kind).to_lowercase();
        println!("{:<6} {:<7} {:>11} {:>11} {}  {}", j.id, kind, gb(j.source_bytes), gb(j.output_bytes), saved(j.source_bytes, j.output_bytes), j.path);
    }
    Ok(())
}

pub async fn jobs(config: &Path, status: Option<String>, limit: u32) -> Result<()> {
    let jobs = client(config)?.jobs(status.as_deref(), limit).await?;
    println!("{:<6} {:<10} {:<7} {:<6} {:<14} {:<16} path", "id", "status", "kind", "done", "worker", "encoder");
    for j in jobs {
        let pct = format!("{:.0}%", j.progress * 100.0);
        let kind = format!("{:?}", j.kind).to_lowercase();
        let worker = j.worker.unwrap_or_default();
        let encoder = j.encoder.unwrap_or_default();
        println!("{:<6} {:<10} {:<7} {:<6} {:<14} {:<16} {}", j.id, j.status, kind, pct, worker, encoder, j.path);
        if let Some(stage) = j.stage.filter(|_| j.status == "running") {
            println!("{:<6} stage: {stage}", "");
        }
        if let Some(err) = j.error {
            println!("{:<6} {}", "", err.lines().next().unwrap_or_default());
        }
    }
    Ok(())
}
