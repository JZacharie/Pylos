//! Wave 4 — Section 9 SIT Campaign (Issue #240)
//! Covers non-exfiltration, GPU failover, virtual-key budget, and structured output non-regression.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use pylos_application::guardrails::SemanticPiiClassifier;
use pylos_application::structured_output::ValidationMetrics;
use pylos_application::{CelRouter, CelRoutingContext};
use pylos_server::routes::create_router;
use pylos_server::state::AppState;
use tower::ServiceExt;

#[test]
fn sit_non_exfiltration_semantic_pii_never_leaks_secrets_or_ips() {
    let sensitive_prompt =
        "Deployer M. Dupont (joseph@zacharie.org) sur 192.168.0.170 avec sk-test1234567890abcdef1234567890abcdef pour Zacharie SAS";
    let (masked, vault) = SemanticPiiClassifier::anonymize(sensitive_prompt);

    assert!(!masked.contains("192.168.0.170"), "IP leaked in masked prompt");
    assert!(!masked.contains("joseph@zacharie.org"), "Email leaked in masked prompt");
    assert!(!masked.contains("M. Dupont"), "Person leaked in masked prompt");
    assert!(!masked.contains("Zacharie SAS"), "Org leaked in masked prompt");
    assert!(!masked.contains("sk-test1234567890"), "API token leaked in masked prompt");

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
async fn sit_fleet_status_and_agent_key_provisioning_e2e() {
    let state = AppState::from_config(None)
        .await
        .expect("AppState init for SIT");
    let app = create_router(state);

    // 1. Fleet status endpoint
    let fleet_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/fleet/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fleet_resp.status(), StatusCode::OK);

    // 2. Provision Virtual Key for Amaraki agent
    let prov_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/keys/provision")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"agent_id":"sit-batou","sensitivity_level":"high","monthly_token_budget":250000,"allowed_models":["llama3.1:8b"]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);

    // 3. Query usage vs budget
    let usage_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/keys/sit-batou/usage")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(usage_resp.status(), StatusCode::OK);
}
