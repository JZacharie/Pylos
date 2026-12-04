use axum::{
    body::{to_bytes, Body},
    extract::{Path as AxPath, Query, State as AxState},
    http::{header, HeaderMap, Request, StatusCode},
    routing::{get, post},
    Json, Router,
};
use pylos_server::interfaces::http::pipeline::MnemosyneClient;
use pylos_server::routes::create_router_with_mnemosyne;
use pylos_server::state::{hash_admin_secret, AppState};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tower::ServiceExt;

const ADMIN_KEY: &str = "test-admin-key";
const MNEMOSYNE_KEY: &str = "mnemosyne-secret-token";

async fn test_state(dir: &std::path::Path) -> AppState {
    let mut state = AppState::from_config_with_dir(None, Some(dir.to_path_buf()))
        .await
        .unwrap();
    state.admin_key_hash = Arc::new(tokio::sync::RwLock::new(Some(hash_admin_secret(ADMIN_KEY))));
    state.setup_required = Arc::new(tokio::sync::RwLock::new(false));
    state
}

async fn body_json(body: Body) -> Value {
    let bytes = to_bytes(body, usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[derive(Clone)]
struct MockMnemosyneState {
    expected_token: String,
    retry_calls: Arc<AtomicUsize>,
    last_status_filter: Arc<tokio::sync::RwLock<Option<String>>>,
}

async fn mock_runs(
    AxState(st): AxState<MockMnemosyneState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if auth != Some(&format!("Bearer {}", st.expected_token)) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "bad token"})),
        );
    }
    *st.last_status_filter.write().await = q.get("status").cloned();
    (
        StatusCode::OK,
        Json(json!({
            "runs": [
                {
                    "id": "run-42",
                    "pipeline": "rust-ingest",
                    "status": "failed",
                    "file": "crates/core/src/parser.rs",
                    "duration_ms": 1420,
                    "created_at": "2026-12-04T17:00:00Z",
                    "error": {
                        "step": "ast_parse",
                        "message": "unexpected token at line 88",
                        "file": "crates/core/src/parser.rs"
                    },
                    "steps": [
                        {"name": "ingest", "status": "completed", "duration_ms": 120},
                        {"name": "ast_parse", "status": "failed", "duration_ms": 1300, "error_message": "unexpected token at line 88", "file": "crates/core/src/parser.rs"}
                    ]
                }
            ],
            "total": 1
        })),
    )
}

async fn mock_run_detail(
    AxState(st): AxState<MockMnemosyneState>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if auth != Some(&format!("Bearer {}", st.expected_token)) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "bad token"})),
        );
    }
    if id == "missing" {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"})));
    }
    (
        StatusCode::OK,
        Json(json!({
            "id": id,
            "pipeline": "rust-ingest",
            "status": "failed",
            "file": "crates/core/src/parser.rs",
            "duration_ms": 1420,
            "error": {
                "step": "ast_parse",
                "message": "unexpected token at line 88",
                "file": "crates/core/src/parser.rs"
            },
            "steps": [
                {"name": "ingest", "status": "completed", "duration_ms": 120, "input": {"path": "crates/core/src/parser.rs"}, "output": {"bytes": 4096}},
                {"name": "ast_parse", "status": "failed", "duration_ms": 1300, "error_message": "unexpected token at line 88", "file": "crates/core/src/parser.rs", "retryable": true}
            ]
        })),
    )
}

async fn mock_stats(
    AxState(st): AxState<MockMnemosyneState>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if auth != Some(&format!("Bearer {}", st.expected_token)) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "bad token"})),
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "total_runs": 120,
            "completed_runs": 112,
            "failed_runs": 5,
            "running_runs": 3,
            "success_rate": 0.933,
            "avg_duration_ms": 845.0
        })),
    )
}

async fn mock_retry(
    AxState(st): AxState<MockMnemosyneState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if auth != Some(&format!("Bearer {}", st.expected_token)) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "bad token"})),
        );
    }
    let count = st.retry_calls.fetch_add(1, Ordering::SeqCst) + 1;
    (
        StatusCode::OK,
        Json(json!({
            "status": "queued",
            "run_id": payload["run_id"],
            "step": payload.get("step"),
            "attempt": count
        })),
    )
}

async fn start_mock_mnemosyne() -> (String, MockMnemosyneState) {
    let st = MockMnemosyneState {
        expected_token: MNEMOSYNE_KEY.to_string(),
        retry_calls: Arc::new(AtomicUsize::new(0)),
        last_status_filter: Arc::new(tokio::sync::RwLock::new(None)),
    };
    let app = Router::new()
        .route("/api/pipeline/runs", get(mock_runs))
        .route("/api/pipeline/runs/{id}", get(mock_run_detail))
        .route("/api/pipeline/stats", get(mock_stats))
        .route("/api/pipeline/retry", post(mock_retry))
        .with_state(st.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), st)
}

#[tokio::test]
async fn test_pipeline_requires_admin_auth() {
    let dir = tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let app = create_router_with_mnemosyne(state, MnemosyneClient::new(None, None, 5));

    // Unauthenticated -> 401
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/runs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Wrong key -> 403
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/runs")
                .header(header::AUTHORIZATION, "Bearer sk-pylos-not-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_pipeline_graceful_degradation_when_unconfigured() {
    let dir = tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let app = create_router_with_mnemosyne(state, MnemosyneClient::new(None, None, 5));

    let health_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/health")
                .header("x-admin-key", ADMIN_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health = body_json(health_resp.into_body()).await;
    assert_eq!(health["configured"], false);
    assert_eq!(health["reachable"], false);
    assert_eq!(health["status"], "unconfigured");

    let runs_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/runs")
                .header("x-admin-key", ADMIN_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(runs_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err_json = body_json(runs_resp.into_body()).await;
    assert_eq!(err_json["error"], "MNEMOSYNE_UNCONFIGURED");
}

#[tokio::test]
async fn test_pipeline_graceful_degradation_when_unreachable() {
    let dir = tempdir().unwrap();
    let state = test_state(dir.path()).await;
    // Bind and immediately drop a port so connection is refused
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = listener.local_addr().unwrap();
    drop(listener);

    let client = MnemosyneClient::new(Some(format!("http://{dead_addr}")), None, 2);
    let app = create_router_with_mnemosyne(state, client);

    let health_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/health")
                .header("x-admin-key", ADMIN_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health = body_json(health_resp.into_body()).await;
    assert_eq!(health["configured"], true);
    assert_eq!(health["reachable"], false);
    assert_eq!(health["status"], "unreachable");

    let runs_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/runs")
                .header("x-admin-key", ADMIN_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(runs_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let err_json = body_json(runs_resp.into_body()).await;
    assert_eq!(err_json["error"], "MNEMOSYNE_UNAVAILABLE");
}

#[tokio::test]
async fn test_pipeline_end_to_end_with_mock_mnemosyne() {
    let (mock_url, mock_state) = start_mock_mnemosyne().await;
    let dir = tempdir().unwrap();
    let state = test_state(dir.path()).await;
    let client = MnemosyneClient::new(Some(mock_url), Some(MNEMOSYNE_KEY.to_string()), 5);
    let app = create_router_with_mnemosyne(state, client);

    // 1. Health
    let health_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/health")
                .header("x-admin-key", ADMIN_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health = body_json(health_resp.into_body()).await;
    assert_eq!(health["configured"], true);
    assert_eq!(health["reachable"], true);
    assert_eq!(health["status"], "ok");

    // 2. List runs with filter
    let runs_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/runs?status=failed&limit=10")
                .header("x-admin-key", ADMIN_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(runs_resp.status(), StatusCode::OK);
    let runs = body_json(runs_resp.into_body()).await;
    assert_eq!(runs["runs"][0]["id"], "run-42");
    assert_eq!(runs["runs"][0]["error"]["step"], "ast_parse");
    assert_eq!(
        *mock_state.last_status_filter.read().await,
        Some("failed".to_string())
    );

    // 3. Run detail
    let detail_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/runs/run-42")
                .header("x-admin-key", ADMIN_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail = body_json(detail_resp.into_body()).await;
    assert_eq!(detail["steps"].as_array().unwrap().len(), 2);
    assert_eq!(detail["error"]["file"], "crates/core/src/parser.rs");

    // 4. Invalid run ID rejected
    let bad_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/runs/..%2Fsecret")
                .header("x-admin-key", ADMIN_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

    // 5. Stats
    let stats_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline/stats")
                .header("x-admin-key", ADMIN_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stats_resp.status(), StatusCode::OK);
    let stats = body_json(stats_resp.into_body()).await;
    assert_eq!(stats["total_runs"], 120);

    // 6. Idempotent retry
    let retry_req_1 = Request::builder()
        .method("POST")
        .uri("/api/pipeline/retry")
        .header("x-admin-key", ADMIN_KEY)
        .header("content-type", "application/json")
        .header("idempotency-key", "idem-abc-123")
        .body(Body::from(
            json!({"run_id": "run-42", "step": "ast_parse", "reason": "manual fix"}).to_string(),
        ))
        .unwrap();
    let retry_resp_1 = app.clone().oneshot(retry_req_1).await.unwrap();
    assert_eq!(retry_resp_1.status(), StatusCode::OK);
    assert!(retry_resp_1
        .headers()
        .get("x-idempotency-replayed")
        .is_none());
    let retry_json_1 = body_json(retry_resp_1.into_body()).await;
    assert_eq!(retry_json_1["attempt"], 1);

    // Second retry with same idempotency-key must NOT call upstream again
    let retry_req_2 = Request::builder()
        .method("POST")
        .uri("/api/pipeline/retry")
        .header("x-admin-key", ADMIN_KEY)
        .header("content-type", "application/json")
        .header("idempotency-key", "idem-abc-123")
        .body(Body::from(
            json!({"run_id": "run-42", "step": "ast_parse"}).to_string(),
        ))
        .unwrap();
    let retry_resp_2 = app.clone().oneshot(retry_req_2).await.unwrap();
    assert_eq!(retry_resp_2.status(), StatusCode::OK);
    assert_eq!(
        retry_resp_2
            .headers()
            .get("x-idempotency-replayed")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(mock_state.retry_calls.load(Ordering::SeqCst), 1);

    // 7. RESTful alias POST /api/pipeline/runs/{id}/retry
    let alias_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/pipeline/runs/run-42/retry")
                .header("x-admin-key", ADMIN_KEY)
                .header("content-type", "application/json")
                .body(Body::from(json!({"step": "ast_parse"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alias_resp.status(), StatusCode::OK);
    assert_eq!(mock_state.retry_calls.load(Ordering::SeqCst), 2);

    // 8. Prometheus metrics exposed
    let metrics_resp = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_resp.status(), StatusCode::OK);
    let metrics_bytes = to_bytes(metrics_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let metrics_text = String::from_utf8_lossy(&metrics_bytes);
    assert!(metrics_text.contains("pylos_pipeline_requests_total"));
    assert!(metrics_text.contains("pylos_pipeline_retries_total"));
    assert!(metrics_text.contains("pylos_admin_audit_events_total"));
}
