use std::process::Stdio;

use anyhow::{Context, Result};
use tokio::process::Command;

use super::encoders::{WorkerEncoder, builtin};

/// Lists encoders compiled into ffmpeg.
async fn compiled(ffmpeg: &str) -> Result<Vec<String>> {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
        .await
        .with_context(|| format!("running {ffmpeg}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let flags = parts.next()?;
            let name = parts.next()?;
            (flags.len() == 6 && flags.starts_with('V')).then(|| name.to_string())
        })
        .collect())
}

/// One-frame test encode. Uses built-in input args and filters when the encoder is built in.
async fn works(ffmpeg: &str, name: &str, ten_bit: bool) -> bool {
    let def = builtin().into_iter().find(|d| d.name == name);
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    if let Some(d) = &def {
        cmd.args(&d.input_args);
    }
    cmd.args(["-f", "lavfi", "-i", "color=c=black:s=640x360:r=25:d=0.2", "-frames:v", "2", "-c:v", name]);
    if let Some(d) = &def {
        cmd.args(&d.args);
    }
    if let Some(f) = def.as_ref().and_then(|d| d.video_filter.as_ref()) {
        cmd.args(["-vf", f]);
    }
    if ten_bit {
        match def.as_ref().and_then(|d| d.args_10bit.as_ref()) {
            Some(args) => {
                cmd.args(args);
            }
            None => return false,
        }
    }
    cmd.args(["-f", "null", "-"]).stdout(Stdio::null()).stderr(Stdio::null());
    matches!(cmd.status().await, Ok(s) if s.success())
}

/// Detects usable encoders. `wanted` = None tests every built-in encoder in built-in order;
/// otherwise tests the given names in the given order.
pub async fn detect(ffmpeg: &str, wanted: Option<&[String]>) -> Result<Vec<WorkerEncoder>> {
    let available = compiled(ffmpeg).await?;
    let candidates: Vec<String> = match wanted {
        Some(list) => list.to_vec(),
        None => builtin().into_iter().map(|d| d.name).collect(),
    };
    let mut found = Vec::new();
    for name in candidates {
        if !available.contains(&name) {
            tracing::debug!(encoder = %name, "not compiled into ffmpeg");
            continue;
        }
        if works(ffmpeg, &name, false).await {
            let ten_bit = works(ffmpeg, &name, true).await;
            tracing::info!(encoder = %name, ten_bit, "encoder available");
            found.push(WorkerEncoder { name, ten_bit });
        } else {
            tracing::debug!(encoder = %name, "test encode failed");
        }
    }
    Ok(found)
}
