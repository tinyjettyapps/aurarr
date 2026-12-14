//! HTTP client for the server API, used by workers and the CLI.
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::protocol::{Assignment, ClaimRequest, Complete, Fail, Heartbeat, HeartbeatReply, JobView, ScanEntry, ScanRequest, StatsView};

#[derive(Debug, Clone)]
pub struct ServerClient {
    base: String,
    token: String,
    http: reqwest::Client,
}

pub(super) async fn ok(resp: Response) -> Result<Response> {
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

    pub(super) fn req(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        self.http.request(method, format!("{}/api/{path}", self.base)).bearer_auth(&self.token)
    }

    async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B, timeout: Duration) -> Result<T> {
        let resp = self.req(reqwest::Method::POST, path).timeout(timeout).json(body).send().await?;
        Ok(ok(resp).await?.json().await?)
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
        self.post_retrying(&format!("jobs/{id}/complete"), c, Duration::from_secs(600)).await.context("handing back the result")
    }

    /// Reports a failed job, retried like `complete`, so the server requeues it now instead of
    /// waiting for the lease to expire.
    pub async fn fail(&self, id: i64, f: &Fail) -> Result<()> {
        self.post_retrying(&format!("jobs/{id}/fail"), f, Duration::from_secs(60)).await.context("reporting the failure")
    }

    async fn post_retrying<B: Serialize>(&self, path: &str, body: &B, timeout: Duration) -> Result<()> {
        let mut wait = Duration::from_secs(2);
        for attempt in 1.. {
            match self.req(reqwest::Method::POST, path).timeout(timeout).json(body).send().await {
                Ok(resp) => return ok(resp).await.map(|_| ()),
                Err(e) if attempt >= 6 => return Err(e.into()),
                Err(e) => tracing::warn!("POST {path} failed, retrying in {}s: {e}", wait.as_secs()),
            }
            tokio::time::sleep(wait).await;
            wait *= 2;
        }
        unreachable!()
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
