//! Source downloads (resumed with Range requests) and result uploads (retried once).
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use reqwest::{Method, Response, StatusCode};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

use super::client::{ServerClient, ok};

const DOWNLOAD_TRIES: u32 = 5;
const RETRY_WAIT: Duration = Duration::from_secs(5);
/// Read size for uploads; the 4 KiB default costs a syscall and a body frame per small chunk.
const UPLOAD_CHUNK: usize = 1 << 20;

/// Why a transfer stopped: `Dropped` (connection lost, stall) is worth retrying,
/// `Rejected` (lost lease, local disk error) is not.
enum Stop {
    Dropped(anyhow::Error),
    Rejected(anyhow::Error),
}

impl Stop {
    fn into_error(self) -> anyhow::Error {
        match self {
            Stop::Dropped(e) | Stop::Rejected(e) => e,
        }
    }
}

/// The first byte of a `Content-Range: bytes <start>-<end>/<len>` header.
fn range_start(resp: &Response) -> Option<u64> {
    let v = resp.headers().get(CONTENT_RANGE)?.to_str().ok()?;
    v.strip_prefix("bytes ")?.split('-').next()?.trim().parse().ok()
}

/// A server reply that ends the transfer: 408 (the server saw us stall) and 5xx are retried.
async fn refused(resp: Response) -> Stop {
    let status = resp.status();
    let err = ok(resp).await.err().unwrap_or_else(|| anyhow!("unexpected status {status}"));
    match status == StatusCode::REQUEST_TIMEOUT || status.is_server_error() {
        true => Stop::Dropped(err),
        false => Stop::Rejected(err),
    }
}

impl ServerClient {
    /// Streams the job's `size`-byte source file to `to`. A dropped or stalled connection
    /// (no data for `idle`) resumes where it stopped.
    pub async fn download(&self, id: i64, lease: &str, to: &Path, size: u64, idle: Duration) -> Result<()> {
        let mut file = tokio::fs::File::create(to).await.with_context(|| format!("creating {}", to.display()))?;
        let mut have = 0u64;
        for attempt in 1..=DOWNLOAD_TRIES {
            match self.download_from(id, lease, &mut file, &mut have, idle).await {
                Ok(()) if have == size => return Ok(()),
                Ok(()) => return Err(anyhow!("download ended at {have} of {size} bytes")),
                Err(Stop::Dropped(e)) if attempt < DOWNLOAD_TRIES => {
                    tracing::warn!(id, have, "download interrupted, resuming in {}s: {e:#}", RETRY_WAIT.as_secs());
                    tokio::time::sleep(RETRY_WAIT).await;
                }
                Err(e) => return Err(e.into_error()),
            }
        }
        unreachable!()
    }

    /// One request for the bytes from `have` on. A server that ignores the range sends the
    /// whole file, so the copy starts over.
    async fn download_from(&self, id: i64, lease: &str, file: &mut tokio::fs::File, have: &mut u64, idle: Duration) -> Result<(), Stop> {
        let mut req = self.req(Method::GET, &format!("jobs/{id}/source")).query(&[("lease", lease)]);
        if *have > 0 {
            req = req.header(RANGE, format!("bytes={have}-"));
        }
        let resp = match tokio::time::timeout(idle, req.send()).await {
            Err(_) => return Err(Stop::Dropped(anyhow!("download did not start within {}s", idle.as_secs()))),
            Ok(Err(e)) => return Err(Stop::Dropped(e.into())),
            Ok(Ok(r)) => r,
        };
        let disk = |e: std::io::Error| Stop::Rejected(anyhow::Error::new(e).context("writing the download"));
        match resp.status() {
            StatusCode::PARTIAL_CONTENT if range_start(&resp) == Some(*have) => {}
            StatusCode::PARTIAL_CONTENT => return Err(Stop::Rejected(anyhow!("server resumed at the wrong offset"))),
            s if s.is_success() => {
                file.set_len(0).await.map_err(disk)?;
                file.seek(std::io::SeekFrom::Start(0)).await.map_err(disk)?;
                *have = 0;
            }
            _ => return Err(refused(resp).await),
        }
        let mut stream = resp.bytes_stream();
        loop {
            let chunk = match tokio::time::timeout(idle, stream.next()).await {
                Err(_) => return Err(Stop::Dropped(anyhow!("download stalled: no data for {}s", idle.as_secs()))),
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(Stop::Dropped(anyhow::Error::new(e).context("download interrupted"))),
                Ok(Some(Ok(c))) => c,
            };
            file.write_all(&chunk).await.map_err(disk)?;
            *have += chunk.len() as u64;
        }
        file.flush().await.map_err(disk)
    }

    /// Streams `from` to the job's staging area on the server, retrying once after a dropped
    /// connection or a stall (the server takes no data for `idle`).
    pub async fn upload(&self, id: i64, lease: &str, from: &Path, idle: Duration) -> Result<()> {
        match self.upload_once(id, lease, from, idle).await {
            Err(Stop::Dropped(e)) => {
                tracing::warn!(id, "upload interrupted, restarting in {}s: {e:#}", RETRY_WAIT.as_secs());
                tokio::time::sleep(RETRY_WAIT).await;
                self.upload_once(id, lease, from, idle).await.map_err(Stop::into_error)
            }
            r => r.map_err(Stop::into_error),
        }
    }

    async fn upload_once(&self, id: i64, lease: &str, from: &Path, idle: Duration) -> Result<(), Stop> {
        let opened = async {
            let file = tokio::fs::File::open(from).await?;
            let len = file.metadata().await?.len();
            Ok::<_, std::io::Error>((file, len))
        };
        let (file, len) = opened.await.map_err(|e| Stop::Rejected(anyhow::Error::new(e).context(format!("opening {}", from.display()))))?;
        let start = Instant::now();
        let progress = Arc::new((AtomicU64::new(0), AtomicU64::new(0))); // (bytes sent, ms of last chunk)
        let tick = progress.clone();
        let body = ReaderStream::with_capacity(file, UPLOAD_CHUNK).inspect(move |chunk| {
            if let Ok(c) = chunk {
                tick.0.fetch_add(c.len() as u64, Ordering::Relaxed);
                tick.1.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
        });
        let send = self
            .req(Method::PUT, &format!("jobs/{id}/result"))
            .query(&[("lease", lease)])
            .header(CONTENT_LENGTH, len)
            .body(reqwest::Body::wrap_stream(body))
            .send();
        let stalled = async {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let quiet = (start.elapsed().as_millis() as u64).saturating_sub(progress.1.load(Ordering::Relaxed));
                if progress.0.load(Ordering::Relaxed) < len && quiet > idle.as_millis() as u64 {
                    return;
                }
            }
        };
        tokio::select! {
            resp = send => match resp {
                Err(e) => Err(Stop::Dropped(e.into())),
                Ok(r) if r.status().is_success() => Ok(()),
                Ok(r) => Err(refused(r).await),
            },
            _ = stalled => Err(Stop::Dropped(anyhow!("upload stalled: no data sent for {}s", idle.as_secs()))),
        }
    }
}
