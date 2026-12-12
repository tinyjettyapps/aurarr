//! HTTP client for the server API, used by workers and the CLI.
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::protocol::{Assignment, ClaimRequest, Complete, Fail, Heartbeat, HeartbeatReply, JobView, ScanEntry, ScanRequest, StatsView};

#[derive(Debug, Clone)]
pub struct ServerClient {
    base: String,
    token: String,
    http: reqwest::Client,
}

async fn ok(resp: Response) -> Result<Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    bail!("server returned {status}: {body}")
}

impl ServerClient {
    pub fn new(base: &str, token: &str) -> Result<Self> {
        // Keepalive probes turn a silently dropped connection into an error instead of a hang.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .tcp_keepalive(Duration::from_secs(30))
            .build()?;
        Ok(Self { base: base.trim_end_matches('/').to_string(), token: token.to_string(), http })
    }

    fn req(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        self.http.request(method, format!("{}/api/{path}", self.base)).bearer_auth(&self.token)
    }

    async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B, timeout: Duration) -> Result<T> {
        let resp = self.req(reqwest::Method::POST, path).timeout(timeout).json(body).send().await?;
        Ok(ok(resp).await?.json().await?)
    }

    async fn post_no_reply<B: Serialize>(&self, path: &str, body: &B) -> Result<()> {
        let resp = self.req(reqwest::Method::POST, path).timeout(Duration::from_secs(60)).json(body).send().await?;
        ok(resp).await.map(|_| ())
    }

    pub async fn claim(&self, req: &ClaimRequest) -> Result<Option<Assignment>> {
        let resp = self.req(reqwest::Method::POST, "claim").timeout(Duration::from_secs(60)).json(req).send().await?;
        match resp.status() {
            StatusCode::NO_CONTENT => Ok(None),
            _ => Ok(Some(ok(resp).await?.json().await?)),
        }
    }

    pub async fn heartbeat(&self, id: i64, hb: &Heartbeat) -> Result<HeartbeatReply> {
        self.post(&format!("jobs/{id}/heartbeat"), hb, Duration::from_secs(30)).await
    }

    /// Hands a finished job back. Retried on network errors (the server accepts repeats);
    /// a rejection by the server is returned at once.
    pub async fn complete(&self, id: i64, c: &Complete) -> Result<()> {
        let mut wait = Duration::from_secs(2);
        for attempt in 1.. {
            let sent = self.req(reqwest::Method::POST, &format!("jobs/{id}/complete")).timeout(Duration::from_secs(600)).json(c).send().await;
            match sent {
                Ok(resp) => return ok(resp).await.map(|_| ()),
                Err(e) if attempt >= 6 => return Err(e).context("handing back the result"),
                Err(e) => tracing::warn!(id, "handing back the result failed, retrying in {}s: {e}", wait.as_secs()),
            }
            tokio::time::sleep(wait).await;
            wait *= 2;
        }
        unreachable!()
    }

    pub async fn fail(&self, id: i64, f: &Fail) -> Result<()> {
        self.post_no_reply(&format!("jobs/{id}/fail"), f).await
    }

    /// Streams the job's source file to `to`. Fails if no data arrives for `idle`.
    pub async fn download(&self, id: i64, lease: &str, to: &Path, idle: Duration) -> Result<()> {
        let req = self.req(reqwest::Method::GET, &format!("jobs/{id}/source")).query(&[("lease", lease)]).send();
        let resp = tokio::time::timeout(idle, req).await.context("download did not start")??;
        let mut stream = ok(resp).await?.bytes_stream();
        let mut file = tokio::fs::File::create(to).await.with_context(|| format!("creating {}", to.display()))?;
        loop {
            let next = tokio::time::timeout(idle, stream.next()).await;
            let chunk = match next {
                Err(_) => bail!("download stalled: no data for {}s", idle.as_secs()),
                Ok(None) => break,
                Ok(Some(chunk)) => chunk.context("download interrupted")?,
            };
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(())
    }

    /// Streams `from` to the job's staging area on the server. Fails if the server stops
    /// taking data for `idle` before the whole file is sent.
    pub async fn upload(&self, id: i64, lease: &str, from: &Path, idle: Duration) -> Result<()> {
        let file = tokio::fs::File::open(from).await.with_context(|| format!("opening {}", from.display()))?;
        let len = file.metadata().await?.len();
        let start = Instant::now();
        let progress = Arc::new((AtomicU64::new(0), AtomicU64::new(0))); // (bytes sent, ms of last chunk)
        let tick = progress.clone();
        let body = ReaderStream::new(file).inspect(move |chunk| {
            if let Ok(c) = chunk {
                tick.0.fetch_add(c.len() as u64, Ordering::Relaxed);
                tick.1.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
        });
        let send = self
            .req(reqwest::Method::PUT, &format!("jobs/{id}/result"))
            .query(&[("lease", lease)])
            .header(reqwest::header::CONTENT_LENGTH, len)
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
            resp = send => ok(resp?).await.map(|_| ()),
            _ = stalled => bail!("upload stalled: no data sent for {}s", idle.as_secs()),
        }
    }

    pub async fn scan(&self, req: &ScanRequest) -> Result<Vec<ScanEntry>> {
        self.post("scan", req, Duration::from_secs(24 * 3600)).await
    }

    pub async fn jobs(&self, status: Option<&str>, limit: u32) -> Result<Vec<JobView>> {
        let mut q = vec![("limit", limit.to_string())];
        if let Some(s) = status {
            q.push(("status", s.to_string()));
        }
        let resp = self.req(reqwest::Method::GET, "jobs").query(&q).timeout(Duration::from_secs(30)).send().await?;
        Ok(ok(resp).await?.json().await?)
    }

    pub async fn stats(&self, recent: u32) -> Result<StatsView> {
        let resp = self.req(reqwest::Method::GET, "stats").query(&[("recent", recent)]).timeout(Duration::from_secs(30)).send().await?;
        Ok(ok(resp).await?.json().await?)
    }
}
