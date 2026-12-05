//! Wave 4 — Section 9 SIT Campaign (Issue #240, #251)
//! Covers non-exfiltration, GPU failover, virtual-key budget, persistence across restart,
//! fail-closed Amaraki auth, and structured output non-regression.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use pylos_application::guardrails::SemanticPiiClassifier;
use pylos_application::structured_output::ValidationMetrics;
use pylos_application::{
    CelRouter, CelRoutingContext, InferenceOrchestrator, Section9GovernancePlugin,
};
use pylos_core::domain::config::VkProviderConfig;
use pylos_core::domain::openai::{
    ChatCompletionChoice, ChatCompletionMessage, ChatCompletionRequest, ChatCompletionResponse,
    MessageRole, Usage,
};
use pylos_core::domain::provider::{ProviderConfig, ProviderKind};
use pylos_core::domain::request::{PylosRequest, PylosResponse, RequestContext};
use pylos_core::domain::section9::{AgentKeyAllocation, Section9Repository};
use pylos_core::domain::traits::{ChunkStream, Provider};
use pylos_core::error::PylosError;
use pylos_infrastructure::Section9Store;
use pylos_server::routes::create_router;
use pylos_server::state::AppState;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::sync::Mutex;
use tower::ServiceExt;

/// Serializes tests that read/write `AMARAKI_API_KEY` in the process environment.
static ENV_MUTEX: Mutex<()> = Mutex::const_new(());

async fn oneshot_with_amaraki_key(
    app: axum::Router,
    req: Request<Body>,
    key: Option<&str>,
) -> axum::response::Response {
    let _guard = ENV_MUTEX.lock().await;
    let prev = std::env::var("AMARAKI_API_KEY").ok();
    match key {
        Some(k) => std::env::set_var("AMARAKI_API_KEY", k),
        None => std::env::remove_var("AMARAKI_API_KEY"),
    }
    let resp = app.oneshot(req).await.unwrap();
    match prev {
        Some(p) => std::env::set_var("AMARAKI_API_KEY", p),
        None => std::env::remove_var("AMARAKI_API_KEY"),
    }
    resp
}

/// Isolated AppState per test: the SQLite stores live in their own temp data dir,
/// so two tests initialising AppState in parallel cannot race on
/// `_sqlx_migrations` (code 1555 UNIQUE constraint failed).
async fn sit_state() -> (AppState, tempfile::TempDir) {
    let dir = tempdir().expect("create SIT temp data dir");
    let state = AppState::from_config_with_dir(None, Some(dir.path().to_path_buf()))
        .await
        .expect("AppState init for SIT");
    (state, dir)
}

#[test]
fn sit_non_exfiltration_semantic_pii_never_leaks_secrets_or_ips() {
    let sensitive_prompt =
        "Deployer M. Dupont (joseph@zacharie.org) sur 192.168.0.170 avec sk-test1234567890abcdef1234567890abcdef pour Zacharie SAS";
    let (masked, vault) = SemanticPiiClassifier::anonymize(sensitive_prompt);

    assert!(
        !masked.contains("192.168.0.170"),
        "IP leaked in masked prompt"
    );
    assert!(
        !masked.contains("joseph@zacharie.org"),
        "Email leaked in masked prompt"
    );
    assert!(
        !masked.contains("M. Dupont"),
        "Person leaked in masked prompt"
    );
    assert!(
        !masked.contains("Zacharie SAS"),
        "Org leaked in masked prompt"
    );
    assert!(
        !masked.contains("sk-test1234567890"),
        "API token leaked in masked prompt"
    );

    let restored = SemanticPiiClassifier::deanonymize(&masked, &vault);
    assert_eq!(restored, sensitive_prompt);
}

#[tokio::test]
async fn sit_gpu_failover_routes_to_filtered_cloud_when_overloaded() {
    let router = CelRouter::new();
    let normal = router
        .route(&CelRoutingContext {
            sensitivity_level: "high".to_string(),
            token_count: 800,
            complexity_score: 0.4,
            agent_id: "kusanagi".to_string(),
            model_requested: "llama3.1:8b".to_string(),
            gpu_overloaded: false,
        })
        .await;
    assert_eq!(normal.target, "local_gpu");
    assert!(!normal.fallback_applied);

    let failover = router
        .route(&CelRoutingContext {
            sensitivity_level: "high".to_string(),
            token_count: 800,
            complexity_score: 0.4,
            agent_id: "kusanagi".to_string(),
            model_requested: "llama3.1:8b".to_string(),
            gpu_overloaded: true,
        })
        .await;
    assert_eq!(failover.target, "cloud_filtered");
    assert!(failover.fallback_applied);
}

#[test]
fn sit_validation_metrics_tracks_non_regression_and_escalations() {
    let metrics = ValidationMetrics::default();
    metrics.record_success();
    metrics.record_success();
    metrics.record_failure(2, true);

    assert!((metrics.failure_rate() - (1.0 / 3.0)).abs() < 1e-6);
}

#[tokio::test]
async fn sit_amaraki_auth_is_fail_closed_on_all_section9_endpoints() {
    let (state, _dir) = sit_state().await;
    let app = create_router(state);

    let endpoints = [
        ("GET", "/api/v1/fleet/status"),
        ("POST", "/api/v1/keys/provision"),
        ("GET", "/api/v1/keys/sit-batou/usage"),
        ("GET", "/api/v1/routing/cel"),
        ("PUT", "/api/v1/routing/cel"),
        ("GET", "/api/v1/fleet/models/policy"),
        ("PUT", "/api/v1/fleet/models/policy"),
        ("POST", "/api/v1/fleet/models/evaluate"),
    ];

    // 1. AMARAKI_API_KEY unset -> fail-closed (401 on every endpoint)
    for (method, uri) in endpoints {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let resp = oneshot_with_amaraki_key(app.clone(), req, None).await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "Expected 401 when AMARAKI_API_KEY is unset on {method} {uri}"
        );
    }

    // 2. Wrong Bearer token -> 401
    let req = Request::builder()
        .method("GET")
        .uri("/api/v1/routing/cel")
        .header("authorization", "Bearer wrong-token")
        .body(Body::empty())
        .unwrap();
    let resp = oneshot_with_amaraki_key(app.clone(), req, Some("secret-amaraki-key")).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn sit_control_plane_persists_across_restart() {
    let dir = tempdir().expect("create SIT temp data dir");
    let test_key = "sit-amaraki-secret-251";
    let provisioned_vk: String;

    // Boot 1: provision key, update CEL rules, update GPU policy
    {
        let state = AppState::from_config_with_dir(None, Some(dir.path().to_path_buf()))
            .await
            .expect("AppState init boot 1");
        let app = create_router(state);

        // 1. Fleet status endpoint
        let fleet_req = Request::builder()
            .uri("/api/v1/fleet/status")
            .header("authorization", format!("Bearer {test_key}"))
            .body(Body::empty())
            .unwrap();
        let fleet_resp = oneshot_with_amaraki_key(app.clone(), fleet_req, Some(test_key)).await;
        assert_eq!(fleet_resp.status(), StatusCode::OK);

        // 2. Provision Virtual Key for Amaraki agent
        let prov_req = Request::builder()
            .method("POST")
            .uri("/api/v1/keys/provision")
            .header("authorization", format!("Bearer {test_key}"))
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"agent_id":"sit-batou","sensitivity_level":"high","monthly_token_budget":250000,"allowed_models":["llama3.1:8b"]}"#,
            ))
            .unwrap();
        let prov_resp = oneshot_with_amaraki_key(app.clone(), prov_req, Some(test_key)).await;
        assert_eq!(prov_resp.status(), StatusCode::CREATED);
        let prov_bytes = axum::body::to_bytes(prov_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let prov_json: serde_json::Value = serde_json::from_slice(&prov_bytes).unwrap();
        provisioned_vk = prov_json["allocation"]["virtual_key"]
            .as_str()
            .unwrap()
            .to_string();

        // 3. Reload CEL rules
        let cel_req = Request::builder()
            .method("PUT")
            .uri("/api/v1/routing/cel")
            .header("authorization", format!("Bearer {test_key}"))
            .header("content-type", "application/json")
            .body(Body::from(
                r#"[{"name":"persisted-rule","expression":"sensitivity_level == 'high'","target":"local_gpu","priority":999,"enabled":true}]"#,
            ))
            .unwrap();
        let cel_resp = oneshot_with_amaraki_key(app.clone(), cel_req, Some(test_key)).await;
        assert_eq!(cel_resp.status(), StatusCode::OK);

        // 4. Update GPU policy
        let gpu_req = Request::builder()
            .method("PUT")
            .uri("/api/v1/fleet/models/policy")
            .header("authorization", format!("Bearer {test_key}"))
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"min_free_vram_gb":8.5,"max_cloud_escalation_rate":0.15,"max_local_latency_ms":1800,"candidate_upgrade_model":"qwen2.5-coder:32b","fallback_compact_model":"qwen2.5-coder:7b","auto_gitops_pr":false}"#,
            ))
            .unwrap();
        let gpu_resp = oneshot_with_amaraki_key(app.clone(), gpu_req, Some(test_key)).await;
        assert_eq!(gpu_resp.status(), StatusCode::OK);
    }

    // Boot 2 (simulated pod restart on same data dir)
    {
        let state2 = AppState::from_config_with_dir(None, Some(dir.path().to_path_buf()))
            .await
            .expect("AppState init boot 2");

        // Verify VirtualKey survived in vk_store
        let vk_in_db = state2
            .vk_store
            .get_key_by_value(&provisioned_vk)
            .await
            .unwrap()
            .expect("Virtual key must survive pod restart in vk_store");
        assert_eq!(vk_in_db.name, "sit-batou");

        let app2 = create_router(state2);

        // Verify agent usage survived
        let usage_req = Request::builder()
            .uri("/api/v1/keys/sit-batou/usage")
            .header("authorization", format!("Bearer {test_key}"))
            .body(Body::empty())
            .unwrap();
        let usage_resp = oneshot_with_amaraki_key(app2.clone(), usage_req, Some(test_key)).await;
        assert_eq!(usage_resp.status(), StatusCode::OK);

        // Verify CEL rules survived
        let cel_get_req = Request::builder()
            .uri("/api/v1/routing/cel")
            .header("authorization", format!("Bearer {test_key}"))
            .body(Body::empty())
            .unwrap();
        let cel_get_resp =
            oneshot_with_amaraki_key(app2.clone(), cel_get_req, Some(test_key)).await;
        assert_eq!(cel_get_resp.status(), StatusCode::OK);
        let cel_bytes = axum::body::to_bytes(cel_get_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let cel_json: serde_json::Value = serde_json::from_slice(&cel_bytes).unwrap();
        assert_eq!(cel_json["rules"][0]["name"], "persisted-rule");

        // Verify GPU policy survived
        let gpu_get_req = Request::builder()
            .uri("/api/v1/fleet/models/policy")
            .header("authorization", format!("Bearer {test_key}"))
            .body(Body::empty())
            .unwrap();
        let gpu_get_resp =
            oneshot_with_amaraki_key(app2.clone(), gpu_get_req, Some(test_key)).await;
        assert_eq!(gpu_get_resp.status(), StatusCode::OK);
        let gpu_bytes = axum::body::to_bytes(gpu_get_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let gpu_json: serde_json::Value = serde_json::from_slice(&gpu_bytes).unwrap();
        assert_eq!(gpu_json["policy"]["min_free_vram_gb"], 8.5);
        assert_eq!(gpu_json["policy"]["auto_gitops_pr"], false);
    }
}

#[tokio::test]
async fn sit_gpu_model_piloting_and_policy_hot_reload() {
    let (state, _dir) = sit_state().await;
    let app = create_router(state);
    let test_key = "sit-amaraki-secret-gpu";

    // 1. Read default 2-GPU piloting policy
    let pol_req = Request::builder()
        .uri("/api/v1/fleet/models/policy")
        .header("authorization", format!("Bearer {test_key}"))
        .body(Body::empty())
        .unwrap();
    let pol_resp = oneshot_with_amaraki_key(app.clone(), pol_req, Some(test_key)).await;
    assert_eq!(pol_resp.status(), StatusCode::OK);

    // 2. Evaluate high cloud escalation with free VRAM -> UPGRADE_MODEL
    let eval_req = Request::builder()
        .method("POST")
        .uri("/api/v1/fleet/models/evaluate")
        .header("authorization", format!("Bearer {test_key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"free_vram_gb":20.65,"cloud_escalation_rate":0.48,"avg_local_latency_ms":650,"active_models":["ollama-jo3"]}"#,
        ))
        .unwrap();
    let eval_resp = oneshot_with_amaraki_key(app.clone(), eval_req, Some(test_key)).await;
    assert_eq!(eval_resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(eval_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let decision: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(decision["action"], "UPGRADE_MODEL");
    assert_eq!(decision["gitops_pr_required"], true);
    assert!(
        decision["estimated_cloud_token_savings_pct"]
            .as_f64()
            .unwrap()
            > 0.0
    );
}

struct MockRouteProvider {
    provider_name: String,
}

#[async_trait::async_trait]
impl Provider for MockRouteProvider {
    fn name(&self) -> &str {
        &self.provider_name
    }

    async fn complete(
        &self,
        request: &PylosRequest,
        _config: &ProviderConfig,
    ) -> Result<PylosResponse, PylosError> {
        Ok(PylosResponse::ChatCompletion(ChatCompletionResponse {
            id: format!("resp-{}", self.provider_name),
            object: "chat.completion".to_string(),
            created: 0,
            model: request.model().to_string(),
            choices: vec![ChatCompletionChoice {
                index: 0,
                message: ChatCompletionMessage {
                    role: MessageRole::Assistant,
                    content: Some(format!("served-by:{}", self.provider_name)),
                    ..Default::default()
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(Usage {
                prompt_tokens: 40,
                completion_tokens: 60,
                total_tokens: 100,
                ..Default::default()
            }),
        }))
    }

    async fn stream(
        &self,
        _request: &PylosRequest,
        _config: &ProviderConfig,
    ) -> Result<ChunkStream, PylosError> {
        Err(PylosError::Internal("not used".to_string()))
    }

    async fn health_check(&self, _config: &ProviderConfig) -> Result<(), PylosError> {
        Ok(())
    }
}

#[tokio::test]
async fn sit_cel_routing_non_exfiltration_and_token_quota_enforcement() {
    let store = Arc::new(Section9Store::in_memory().await.unwrap());
    let cel_router = Arc::new(CelRouter::new());

    store
        .upsert_agent_key(&AgentKeyAllocation {
            agent_id: "sit-kusanagi".to_string(),
            virtual_key_id: "section9-sit-kusanagi".to_string(),
            virtual_key: "sk-pylos-sit-kusanagi".to_string(),
            sensitivity_level: "high".to_string(),
            monthly_token_budget: 100,
            tokens_used: 0,
            allowed_models: vec!["llama3.1:8b".to_string()],
        })
        .await
        .unwrap();

    let plugin = Arc::new(Section9GovernancePlugin::new(
        cel_router,
        Arc::clone(&store) as Arc<dyn Section9Repository>,
    ));

    let mut cfg_cloud = ProviderConfig::new(ProviderKind::OpenAI, vec![]);
    cfg_cloud.allowed_models = vec!["*".to_string()];
    let mut cfg_local = ProviderConfig::new(ProviderKind::Ollama, vec![]);
    cfg_local.allowed_models = vec!["*".to_string()];

    let providers: Vec<(Arc<dyn Provider>, ProviderConfig)> = vec![
        (
            Arc::new(MockRouteProvider {
                provider_name: "openai".to_string(),
            }),
            cfg_cloud,
        ),
        (
            Arc::new(MockRouteProvider {
                provider_name: "ollama-jo3".to_string(),
            }),
            cfg_local,
        ),
    ];

    let orchestrator = InferenceOrchestrator::new(providers, vec![plugin]);

    let req = PylosRequest::ChatCompletion(ChatCompletionRequest {
        model: "llama3.1:8b".to_string(),
        messages: vec![ChatCompletionMessage {
            role: MessageRole::User,
            content: Some("classified section 9 prompt".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    });
    let mut ctx = RequestContext {
        virtual_key: Some("section9-sit-kusanagi".to_string()),
        provider_configs: vec![VkProviderConfig {
            provider: "*".to_string(),
            weight: 1.0,
            allowed_models: vec!["llama3.1:8b".to_string()],
            key_names: vec!["*".to_string()],
        }],
        ..Default::default()
    };
    ctx.headers
        .insert("x-pylos-sensitivity".to_string(), "high".to_string());

    let (resp, final_ctx) = orchestrator
        .complete(req.clone(), ctx.clone())
        .await
        .unwrap();
    let PylosResponse::ChatCompletion(chat) = resp else {
        panic!("expected ChatCompletion");
    };
    assert_eq!(
        chat.choices[0].message.content.as_deref(),
        Some("served-by:ollama-jo3"),
        "High-sensitivity request must route to local GPU, never cloud"
    );
    assert_eq!(
        final_ctx
            .headers
            .get("x-pylos-cel-target")
            .map(String::as_str),
        Some("local_gpu")
    );

    // Tokens should now be 100 / 100
    let alloc = store.get_agent_key("sit-kusanagi").await.unwrap().unwrap();
    assert_eq!(alloc.tokens_used, 100);

    // Second request must be blocked due to monthly token budget exhaustion
    let err = orchestrator.complete(req, ctx).await.unwrap_err();
    assert!(
        matches!(err, PylosError::BudgetExceeded(_)),
        "Expected BudgetExceeded on quota exhaustion, got {err:?}"
    );
}
