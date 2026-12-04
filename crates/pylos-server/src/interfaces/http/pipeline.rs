use axum::{
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    Json,
};
use pylos_core::domain::organization::InternalUser;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use crate::state::AppState;

const DEFAULT_TIMEOUT_SECS: u64 = 15;
const IDEMPOTENCY_TTL: Duration = Duration::from_secs(300);
const IDEMPOTENCY_MAX_ENTRIES: usize = 512;

#[derive(Clone, Debug)]
struct CachedRetry {
    status: StatusCode,
    body: Value,
    created_at: Instant,
}

/// HTTP client & idempotency cache for the Mnemosyne pipeline observability API (#47).
#[derive(Clone)]
pub struct MnemosyneClient {
    base_url: Option<String>,
    api_key: Option<String>,
    http: reqwest::Client,
    idempotency_cache: Arc<RwLock<HashMap<String, CachedRetry>>>,
}

impl MnemosyneClient {
    /// Builds a client from `MNEMOSYNE_URL`, `MNEMOSYNE_API_KEY`, and `MNEMOSYNE_TIMEOUT_SECS`.
    pub fn from_env() -> Self {
        let base_url = std::env::var("MNEMOSYNE_URL").ok();
        let api_key = std::env::var("MNEMOSYNE_API_KEY").ok();
        let timeout_secs = std::env::var("MNEMOSYNE_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_TIMEOUT_SECS);
        Self::new(base_url, api_key, timeout_secs)
    }

    /// Creates a new `MnemosyneClient` with explicit configuration.
    pub fn new(base_url: Option<String>, api_key: Option<String>, timeout_secs: u64) -> Self {
        let normalized_url = base_url
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());
        let normalized_key = api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs.max(1)))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            base_url: normalized_url,
            api_key: normalized_key,
            http,
            idempotency_cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Returns `true` when `MNEMOSYNE_URL` is configured.
    pub fn is_configured(&self) -> bool {
        self.base_url.is_some()
    }

    /// Returns the configured Mnemosyne base URL, if any.
    pub fn base_url(&self) -> Option<&str> {
        self.base_url.as_deref()
    }

    fn apply_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => builder.bearer_auth(key),
            None => builder,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct PipelineRunsQuery {
    pub status: Option<String>,
    pub pipeline: Option<String>,
    pub search: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RetryPipelineRequest {
    pub run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_params: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct RetryByIdRequest {
    pub step: Option<String>,
    pub reason: Option<String>,
    pub override_params: Option<Value>,
}

fn validate_run_id(id: &str) -> Result<(), (StatusCode, Json<Value>)> {
    if id.is_empty()
        || id.len() > 128
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains('?')
        || id.contains('#')
        || id.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "INVALID_RUN_ID",
                "message": "Invalid pipeline run ID."
            })),
        ));
    }
    Ok(())
}

fn unconfigured_response(state: &AppState, endpoint: &str) -> (StatusCode, Json<Value>) {
    state
        .metrics
        .pipeline_requests_total
        .with_label_values(&[endpoint, "unconfigured"])
        .inc();
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": "MNEMOSYNE_UNCONFIGURED",
            "message": "Mnemosyne pipeline integration is not configured (set MNEMOSYNE_URL).",
            "configured": false
        })),
    )
}

async fn forward_get(
    state: &AppState,
    client: &MnemosyneClient,
    endpoint: &str,
    path: &str,
    query: &[(&str, String)],
) -> (StatusCode, Json<Value>) {
    let Some(base_url) = client.base_url() else {
        return unconfigured_response(state, endpoint);
    };

    let url = format!("{base_url}{path}");
    let start = Instant::now();
    let mut req = client.http.get(&url);
    if !query.is_empty() {
        req = req.query(query);
    }
    req = client.apply_auth(req);

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            state
                .metrics
                .pipeline_request_duration_seconds
                .with_label_values(&[endpoint])
                .observe(start.elapsed().as_secs_f64());
            state
                .metrics
                .pipeline_requests_total
                .with_label_values(&[endpoint, "unreachable"])
                .inc();
            tracing::warn!(
                event = "mnemosyne_unreachable",
                endpoint = endpoint,
                error = %err,
                "Mnemosyne upstream request failed"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "MNEMOSYNE_UNAVAILABLE",
                    "message": "Mnemosyne pipeline service is currently unreachable.",
                    "configured": true
                })),
            );
        }
    };

    state
        .metrics
        .pipeline_request_duration_seconds
        .with_label_values(&[endpoint])
        .observe(start.elapsed().as_secs_f64());

    let upstream_status = resp.status();
    let body_text = match resp.text().await {
        Ok(t) => t,
        Err(err) => {
            state
                .metrics
                .pipeline_requests_total
                .with_label_values(&[endpoint, "upstream_error"])
                .inc();
            tracing::warn!(
                event = "mnemosyne_read_error",
                endpoint = endpoint,
                error = %err,
                "Failed to read Mnemosyne response body"
            );
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": "MNEMOSYNE_UPSTREAM_ERROR",
                    "message": "Failed to read response from Mnemosyne."
                })),
            );
        }
    };

    if upstream_status.is_server_error() {
        state
            .metrics
            .pipeline_requests_total
            .with_label_values(&[endpoint, "upstream_error"])
            .inc();
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": "MNEMOSYNE_UPSTREAM_ERROR",
                "upstream_status": upstream_status.as_u16(),
                "message": "Mnemosyne returned an upstream server error."
            })),
        );
    }

    let parsed: Value = match serde_json::from_str(&body_text) {
        Ok(v) => v,
        Err(_) => {
            state
                .metrics
                .pipeline_requests_total
                .with_label_values(&[endpoint, "upstream_error"])
                .inc();
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": "MNEMOSYNE_INVALID_RESPONSE",
                    "message": "Mnemosyne returned a non-JSON response."
                })),
            );
        }
    };

    let outcome = if upstream_status.is_success() {
        "success"
    } else {
        "client_error"
    };
    state
        .metrics
        .pipeline_requests_total
        .with_label_values(&[endpoint, outcome])
        .inc();

    let status = StatusCode::from_u16(upstream_status.as_u16()).unwrap_or(StatusCode::OK);
    (status, Json(parsed))
}

/// `GET /api/pipeline/health` — Returns Mnemosyne integration configuration & reachability.
pub async fn get_pipeline_health(
    State(state): State<AppState>,
    Extension(client): Extension<MnemosyneClient>,
) -> impl IntoResponse {
    let Some(base_url) = client.base_url() else {
        state
            .metrics
            .pipeline_requests_total
            .with_label_values(&["health", "unconfigured"])
            .inc();
        return (
            StatusCode::OK,
            Json(json!({
                "configured": false,
                "reachable": false,
                "status": "unconfigured"
            })),
        );
    };

    let url = format!("{base_url}/api/pipeline/stats");
    let start = Instant::now();
    let req = client.apply_auth(client.http.get(&url));

    match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            state
                .metrics
                .pipeline_request_duration_seconds
                .with_label_values(&["health"])
                .observe(start.elapsed().as_secs_f64());
            state
                .metrics
                .pipeline_requests_total
                .with_label_values(&["health", "success"])
                .inc();
            (
                StatusCode::OK,
                Json(json!({
                    "configured": true,
                    "reachable": true,
                    "status": "ok",
                    "upstream_url": base_url
                })),
            )
        }
        Ok(resp) => {
            state
                .metrics
                .pipeline_request_duration_seconds
                .with_label_values(&["health"])
                .observe(start.elapsed().as_secs_f64());
            state
                .metrics
                .pipeline_requests_total
                .with_label_values(&["health", "upstream_error"])
                .inc();
            (
                StatusCode::OK,
                Json(json!({
                    "configured": true,
                    "reachable": false,
                    "status": "degraded",
                    "upstream_url": base_url,
                    "upstream_status": resp.status().as_u16()
                })),
            )
        }
        Err(err) => {
            state
                .metrics
                .pipeline_request_duration_seconds
                .with_label_values(&["health"])
                .observe(start.elapsed().as_secs_f64());
            state
                .metrics
                .pipeline_requests_total
                .with_label_values(&["health", "unreachable"])
                .inc();
            (
                StatusCode::OK,
                Json(json!({
                    "configured": true,
                    "reachable": false,
                    "status": "unreachable",
                    "upstream_url": base_url,
                    "error": err.to_string()
                })),
            )
        }
    }
}

/// `GET /api/pipeline/runs` — Lists pipeline runs from Mnemosyne.
pub async fn list_pipeline_runs(
    State(state): State<AppState>,
    Extension(client): Extension<MnemosyneClient>,
    Query(params): Query<PipelineRunsQuery>,
) -> impl IntoResponse {
    let mut query_pairs: Vec<(&str, String)> = Vec::new();
    if let Some(status) = params.status.as_deref().filter(|s| !s.trim().is_empty()) {
        query_pairs.push(("status", status.trim().to_string()));
    }
    if let Some(pipeline) = params.pipeline.as_deref().filter(|s| !s.trim().is_empty()) {
        query_pairs.push(("pipeline", pipeline.trim().to_string()));
    }
    if let Some(search) = params.search.as_deref().filter(|s| !s.trim().is_empty()) {
        query_pairs.push(("search", search.trim().to_string()));
    }
    if let Some(limit) = params.limit {
        query_pairs.push(("limit", limit.clamp(1, 200).to_string()));
    }
    if let Some(offset) = params.offset {
        query_pairs.push(("offset", offset.to_string()));
    }

    forward_get(&state, &client, "runs", "/api/pipeline/runs", &query_pairs).await
}

/// `GET /api/pipeline/runs/{id}` — Retrieves detailed execution steps for a single run.
pub async fn get_pipeline_run(
    State(state): State<AppState>,
    Extension(client): Extension<MnemosyneClient>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(err_resp) = validate_run_id(&id) {
        return err_resp;
    }
    let path = format!("/api/pipeline/runs/{id}");
    forward_get(&state, &client, "run_detail", &path, &[]).await
}

/// `GET /api/pipeline/stats` — Retrieves aggregate pipeline statistics from Mnemosyne.
pub async fn get_pipeline_stats(
    State(state): State<AppState>,
    Extension(client): Extension<MnemosyneClient>,
) -> impl IntoResponse {
    forward_get(&state, &client, "stats", "/api/pipeline/stats", &[]).await
}

async fn execute_retry(
    state: &AppState,
    client: &MnemosyneClient,
    actor: &str,
    headers: &HeaderMap,
    payload: RetryPipelineRequest,
) -> axum::response::Response {
    if let Err(err_resp) = validate_run_id(&payload.run_id) {
        state
            .metrics
            .pipeline_retries_total
            .with_label_values(&["rejected"])
            .inc();
        return err_resp.into_response();
    }

    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.len() <= 128);

    if let Some(key) = &idem_key {
        let cache = client.idempotency_cache.read().await;
        if let Some(entry) = cache.get(key) {
            if entry.created_at.elapsed() < IDEMPOTENCY_TTL {
                state
                    .metrics
                    .pipeline_retries_total
                    .with_label_values(&["idempotent_hit"])
                    .inc();
                state
                    .metrics
                    .admin_audit_events_total
                    .with_label_values(&["pipeline_retry", "idempotent_hit"])
                    .inc();
                tracing::info!(
                    event = "pipeline_retry",
                    actor = actor,
                    run_id = %payload.run_id,
                    step = ?payload.step,
                    idempotency_key = %key,
                    outcome = "idempotent_hit",
                    "Returned cached Mnemosyne pipeline retry response"
                );
                let mut resp = (entry.status, Json(entry.body.clone())).into_response();
                resp.headers_mut()
                    .insert("x-idempotency-replayed", HeaderValue::from_static("true"));
                return resp;
            }
        }
    }

    let Some(base_url) = client.base_url() else {
        state
            .metrics
            .pipeline_retries_total
            .with_label_values(&["error"])
            .inc();
        return unconfigured_response(state, "retry").into_response();
    };

    let url = format!("{base_url}/api/pipeline/retry");
    let start = Instant::now();
    let mut req = client.http.post(&url).json(&payload);
    if let Some(key) = &idem_key {
        req = req.header("idempotency-key", key);
    }
    req = client.apply_auth(req);

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            state
                .metrics
                .pipeline_request_duration_seconds
                .with_label_values(&["retry"])
                .observe(start.elapsed().as_secs_f64());
            state
                .metrics
                .pipeline_requests_total
                .with_label_values(&["retry", "unreachable"])
                .inc();
            state
                .metrics
                .pipeline_retries_total
                .with_label_values(&["error"])
                .inc();
            state
                .metrics
                .admin_audit_events_total
                .with_label_values(&["pipeline_retry", "error"])
                .inc();
            tracing::warn!(
                event = "pipeline_retry",
                actor = actor,
                run_id = %payload.run_id,
                step = ?payload.step,
                outcome = "unreachable",
                error = %err,
                "Mnemosyne pipeline retry failed: upstream unreachable"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "MNEMOSYNE_UNAVAILABLE",
                    "message": "Mnemosyne pipeline service is currently unreachable.",
                    "configured": true
                })),
            )
                .into_response();
        }
    };

    state
        .metrics
        .pipeline_request_duration_seconds
        .with_label_values(&["retry"])
        .observe(start.elapsed().as_secs_f64());

    let upstream_status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&body_text).unwrap_or_else(|_| {
        json!({
            "message": if body_text.is_empty() { "Empty response" } else { &body_text }
        })
    });

    if upstream_status.is_success() {
        let status = StatusCode::from_u16(upstream_status.as_u16()).unwrap_or(StatusCode::OK);
        if let Some(key) = idem_key {
            let mut cache = client.idempotency_cache.write().await;
            cache.retain(|_, v| v.created_at.elapsed() < IDEMPOTENCY_TTL);
            if cache.len() >= IDEMPOTENCY_MAX_ENTRIES {
                if let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, v)| v.created_at)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest_key);
                }
            }
            cache.insert(
                key,
                CachedRetry {
                    status,
                    body: parsed.clone(),
                    created_at: Instant::now(),
                },
            );
        }

        state
            .metrics
            .pipeline_requests_total
            .with_label_values(&["retry", "success"])
            .inc();
        state
            .metrics
            .pipeline_retries_total
            .with_label_values(&["success"])
            .inc();
        state
            .metrics
            .admin_audit_events_total
            .with_label_values(&["pipeline_retry", "success"])
            .inc();
        tracing::info!(
            event = "pipeline_retry",
            actor = actor,
            run_id = %payload.run_id,
            step = ?payload.step,
            reason = ?payload.reason,
            outcome = "success",
            "Admin triggered Mnemosyne pipeline retry"
        );
        return (status, Json(parsed)).into_response();
    }

    let mapped_status = if upstream_status.is_server_error() {
        StatusCode::BAD_GATEWAY
    } else {
        StatusCode::from_u16(upstream_status.as_u16()).unwrap_or(StatusCode::BAD_REQUEST)
    };
    state
        .metrics
        .pipeline_requests_total
        .with_label_values(&["retry", "upstream_error"])
        .inc();
    state
        .metrics
        .pipeline_retries_total
        .with_label_values(&["error"])
        .inc();
    state
        .metrics
        .admin_audit_events_total
        .with_label_values(&["pipeline_retry", "error"])
        .inc();
    tracing::warn!(
        event = "pipeline_retry",
        actor = actor,
        run_id = %payload.run_id,
        step = ?payload.step,
        upstream_status = upstream_status.as_u16(),
        outcome = "error",
        "Mnemosyne pipeline retry rejected or failed upstream"
    );
    (mapped_status, Json(parsed)).into_response()
}

/// `POST /api/pipeline/retry` — Idempotent, audited retry of a Mnemosyne pipeline run or step.
pub async fn retry_pipeline_run(
    State(state): State<AppState>,
    Extension(client): Extension<MnemosyneClient>,
    Extension(user): Extension<Option<InternalUser>>,
    headers: HeaderMap,
    Json(payload): Json<RetryPipelineRequest>,
) -> impl IntoResponse {
    let actor = user
        .as_ref()
        .map(|u| u.email.as_str())
        .unwrap_or("admin-key");
    execute_retry(&state, &client, actor, &headers, payload).await
}

/// `POST /api/pipeline/runs/{id}/retry` — RESTful alias for retrying a specific run ID.
pub async fn retry_pipeline_run_by_id(
    State(state): State<AppState>,
    Extension(client): Extension<MnemosyneClient>,
    Extension(user): Extension<Option<InternalUser>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<RetryByIdRequest>>,
) -> impl IntoResponse {
    let actor = user
        .as_ref()
        .map(|u| u.email.as_str())
        .unwrap_or("admin-key");
    let body = body.map(|Json(b)| b);
    let payload = RetryPipelineRequest {
        run_id: id,
        step: body.as_ref().and_then(|b| b.step.clone()),
        reason: body.as_ref().and_then(|b| b.reason.clone()),
        override_params: body.and_then(|b| b.override_params),
    };
    execute_retry(&state, &client, actor, &headers, payload).await
}
