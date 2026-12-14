//! Runs ffmpeg, tracking progress and keeping the end of stderr for error reports.
use std::collections::VecDeque;
use std::ffi::OsString;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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
/// `progress` receives the completed fraction as f64 bits. A run whose output position does not
/// advance for `stall` (zero disables the check) is killed, so a hung encoder frees its slot.
pub async fn run(
    ffmpeg: &str,
    args: Vec<OsString>,
    duration: f64,
    progress: Arc<AtomicU64>,
    stall: Duration,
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

    let started = Instant::now();
    let advanced = Arc::new(AtomicU64::new(0)); // ms after start of the last forward step
    let seen = advanced.clone();
    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut furthest = 0.0f64;
        while let Ok(Some(line)) = lines.next_line().await {
            let Some(secs) = progress_secs(&line) else { continue };
            if secs > furthest {
                furthest = secs;
                seen.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            if duration > 0.0 {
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

    let stalled = async {
        if stall.is_zero() {
            return std::future::pending().await;
        }
        loop {
            tokio::time::sleep(Duration::from_secs(10).min(stall)).await;
            let quiet = (started.elapsed().as_millis() as u64).saturating_sub(advanced.load(Ordering::Relaxed));
            if quiet >= stall.as_millis() as u64 {
                return;
            }
        }
    };
    let status = tokio::select! {
        s = child.wait() => s?,
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            bail!("cancelled");
        }
        _ = stalled => {
            let _ = child.kill().await;
            let tail = tail.await.unwrap_or_default();
            bail!("ffmpeg stalled: no progress for {}s; killed:\n{tail}", stall.as_secs());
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
        let r = run("ffmpeg", args, 0.0, Arc::default(), Duration::ZERO, &cancel).await;
        assert!(r.is_err() && started.elapsed().as_secs() < 5);
    }

    #[tokio::test]
    async fn kills_a_run_that_stops_advancing() {
        if std::process::Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        // Without `-progress pipe:1` ffmpeg reports no out_time, so the run looks stalled.
        let args = ["-nostats", "-re", "-f", "lavfi", "-i", "testsrc2=r=25", "-f", "null", "-"].map(OsString::from).to_vec();
        let started = std::time::Instant::now();
        let r = run("ffmpeg", args, 0.0, Arc::default(), Duration::from_secs(1), &CancellationToken::new()).await;
        assert!(r.unwrap_err().to_string().contains("stalled") && started.elapsed().as_secs() < 5);
    }
}
