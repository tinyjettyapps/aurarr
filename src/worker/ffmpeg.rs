//! Runs ffmpeg, tracking progress and keeping the end of stderr for error reports.
use std::collections::VecDeque;
use std::ffi::OsString;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const STDERR_LINES: usize = 25;

/// Parses an ffmpeg `-progress` line into seconds of output written.
/// `out_time_ms` is microseconds despite its name.
pub fn progress_secs(line: &str) -> Option<f64> {
    let (key, value) = line.split_once('=')?;
    match key {
        "out_time_us" | "out_time_ms" => value.trim().parse::<f64>().ok().map(|us| us / 1_000_000.0),
        _ => None,
    }
}

/// Runs ffmpeg to completion. On cancel the process is killed and waited for, so its files are
/// closed before the caller cleans up (Windows cannot delete open files).
/// `progress` receives the completed fraction as f64 bits.
pub async fn run(
    ffmpeg: &str,
    args: Vec<OsString>,
    duration: f64,
    progress: Arc<AtomicU64>,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut child = Command::new(ffmpeg)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {ffmpeg}"))?;
    let stdout = child.stdout.take().context("no stdout")?;
    let stderr = child.stderr.take().context("no stderr")?;

    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(secs) = progress_secs(&line)
                && duration > 0.0
            {
                progress.store((secs / duration).clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
            }
        }
    });
    let tail = tokio::spawn(async move {
        let mut tail = VecDeque::with_capacity(STDERR_LINES);
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tail.len() == STDERR_LINES {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        Vec::from(tail).join("\n")
    });

    let status = tokio::select! {
        s = child.wait() => s?,
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            bail!("cancelled");
        }
    };
    let _ = reader.await;
    let tail = tail.await.unwrap_or_default();
    if !status.success() {
        bail!("ffmpeg exited with {status}:\n{tail}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_lines() {
        assert_eq!(progress_secs("out_time_us=2500000"), Some(2.5));
        assert_eq!(progress_secs("out_time_ms=1000000"), Some(1.0));
        assert_eq!(progress_secs("out_time_us=N/A"), None);
        assert_eq!(progress_secs("frame=10"), None);
    }

    #[tokio::test]
    async fn cancel_kills_and_waits() {
        if std::process::Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let args = ["-f", "lavfi", "-i", "testsrc2=r=25", "-f", "null", "-"].map(OsString::from).to_vec();
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            c.cancel();
        });
        let started = std::time::Instant::now();
        let r = run("ffmpeg", args, 0.0, Arc::default(), &cancel).await;
        assert!(r.is_err() && started.elapsed().as_secs() < 5);
    }
}
