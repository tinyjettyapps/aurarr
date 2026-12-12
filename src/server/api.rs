//! HTTP routes, auth and the CLI-facing endpoints.
use axum::extract::{Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;

use super::{Shared, scanner, webhook, worker_api};
use crate::protocol::{JobView, ScanEntry, ScanRequest, StatsView};

/// An error with an HTTP status. Internal errors become 500.
pub struct ApiError(pub StatusCode, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!("{e:#}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

pub fn router(state: Shared) -> Router {
    let api = Router::new()
        .route("/claim", post(worker_api::claim))
        .route("/jobs", get(jobs))
        .route("/jobs/{id}/heartbeat", post(worker_api::heartbeat))
        .route("/jobs/{id}/source", get(worker_api::source))
        .route("/jobs/{id}/result", put(worker_api::result))
        .route("/jobs/{id}/complete", post(worker_api::complete))
        .route("/jobs/{id}/fail", post(worker_api::fail))
        .route("/scan", post(scan))
        .route("/stats", get(stats))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth));
    Router::new()
        .nest("/api", api)
        .route("/webhook/{arr}", post(webhook::handle))
        .route("/health", get(|| async { "ok" }))
        .with_state(state)
}

/// Equal-time comparison so the token cannot be guessed byte by byte.
pub fn token_matches(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn auth(State(state): State<Shared>, req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match given {
        Some(t) if token_matches(t, &state.rt.cfg.token) => next.run(req).await,
        _ => (StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response(),
    }
}

async fn scan(State(state): State<Shared>, Json(req): Json<ScanRequest>) -> ApiResult<Json<Vec<ScanEntry>>> {
    let entries = scanner::scan(&state, &req)
        .await
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    Ok(Json(entries))
}

#[derive(Deserialize)]
struct JobsQuery {
    status: Option<String>,
    limit: Option<u32>,
}

async fn jobs(State(state): State<Shared>, Query(q): Query<JobsQuery>) -> ApiResult<Json<Vec<JobView>>> {
    Ok(Json(state.db.list_jobs(q.status.as_deref(), q.limit.unwrap_or(50))?))
}

#[derive(Deserialize)]
struct StatsQuery {
    /// How many recently finished jobs to list.
    recent: Option<u32>,
}

async fn stats(State(state): State<Shared>, Query(q): Query<StatsQuery>) -> ApiResult<Json<StatsView>> {
    Ok(Json(state.db.stats(q.recent.unwrap_or(0))?))
}
