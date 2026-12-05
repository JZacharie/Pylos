use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use pylos_application::CelRoutingRule;
use pylos_core::domain::config::{EnvVar, VirtualKeyConfig, VkProviderConfig};
use pylos_core::domain::logging::{now_ms, LogFilter};
use pylos_core::domain::section9::{AgentKeyAllocation, GpuPilotingPolicy, Section9Repository};
use pylos_core::domain::virtual_key::VirtualKey;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::state::AppState;

static KEY_SEQ: AtomicU64 = AtomicU64::new(1);

/// Constant-time byte comparison to avoid timing side-channels on AMARAKI_API_KEY.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Fail-closed auth check for Section 9 Control Plane endpoints (#251).
/// Returns `false` if `AMARAKI_API_KEY` is unset, empty, or does not match `Bearer <key>`.
fn check_amaraki_auth(headers: &HeaderMap) -> bool {
    let Ok(expected) = std::env::var("AMARAKI_API_KEY") else {
        return false;
    };
    let expected = expected.trim();
    if expected.is_empty() {
        return false;
    }
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .is_some_and(|tok| constant_time_eq(tok.trim().as_bytes(), expected.as_bytes()))
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({ "error": "Invalid or missing AMARAKI_API_KEY" })),
    )
        .into_response()
}

/// Fail-closed Axum middleware protecting all Section 9 Control Plane endpoints (#251).
/// Runs before JSON body extraction so unauthenticated requests always receive 401.
pub async fn amaraki_auth_middleware(req: Request<Body>, next: Next) -> Response {
    if !check_amaraki_auth(req.headers()) {
        return unauthorized_response();
    }
    next.run(req).await
}

#[derive(Debug, Serialize)]
pub struct FleetModelStatus {
    pub name: String,
    pub provider: String,
    pub vram_used_gb: f64,
    pub requests_last_hour: u64,
}

#[derive(Debug, Serialize)]
pub struct FleetStatusResponse {
    pub models: Vec<FleetModelStatus>,
    pub cache_hit_rate: f64,
    pub cloud_tokens_used_today: u64,
    pub cloud_budget_remaining: u64,
}

/// `GET /api/v1/fleet/status` — Amaraki piloting API (#235, #251).
pub async fn get_fleet_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return unauthorized_response();
    }

    let now = now_ms();
    let day_filter = LogFilter {
        since_ms: Some(now.saturating_sub(86_400_000)),
        ..Default::default()
    };
    let stats = state.log_store.stats(&day_filter).await;
    let cache_hit_rate = if stats.total_tokens > 0 {
        let saved = stats.total_compression_saved_bytes.max(0) as f64;
        ((saved / (stats.total_tokens.max(1) as f64 * 4.0)).min(1.0) * 100.0).round() / 100.0
    } else {
        0.0
    };

    let daily_budget = std::env::var("PYLOS_CLOUD_DAILY_BUDGET")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1_000_000);
    let cloud_tokens_used_today = stats.total_tokens.max(0) as u64;
    let cloud_budget_remaining = daily_budget.saturating_sub(cloud_tokens_used_today);

    let vram_used_gb = std::env::var("PYLOS_GPU_VRAM_USED_GB")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);

    let cfg = state.config_store.get().await;
    let mut models = Vec::new();
    for prov_name in cfg.providers.keys() {
        let lower = prov_name.to_lowercase();
        if lower.contains("ollama") || lower.contains("vllm") || lower.contains("local") {
            let hour_filter = LogFilter {
                provider: Some(prov_name.clone()),
                since_ms: Some(now.saturating_sub(3_600_000)),
                ..Default::default()
            };
            let prov_stats = state.log_store.stats(&hour_filter).await;
            models.push(FleetModelStatus {
                name: prov_name.clone(),
                provider: prov_name.clone(),
                vram_used_gb,
                requests_last_hour: prov_stats.total_requests,
            });
        }
    }

    (
        StatusCode::OK,
        Json(FleetStatusResponse {
            models,
            cache_hit_rate,
            cloud_tokens_used_today,
            cloud_budget_remaining,
        }),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct ProvisionKeyRequest {
    pub agent_id: String,
    #[serde(default = "default_sensitivity")]
    pub sensitivity_level: String,
    #[serde(default = "default_monthly_budget")]
    pub monthly_token_budget: u64,
    #[serde(default)]
    pub allowed_models: Vec<String>,
}

fn default_sensitivity() -> String {
    "internal".to_string()
}

fn default_monthly_budget() -> u64 {
    500_000
}

/// `POST /api/v1/keys/provision` — Auto-provision a persistent `sk-pylos-*` Virtual Key for an agent (#236, #251).
pub async fn provision_agent_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ProvisionKeyRequest>,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return unauthorized_response();
    }

    if req.agent_id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "agent_id is required" })),
        )
            .into_response();
    }

    let clean_id: String = req
        .agent_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let seq = KEY_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let key_value = format!("sk-pylos-{}-{:x}{:04x}", clean_id, ts, seq);
    let vk_id = format!("section9-{}", clean_id);

    let allowed_models_cfg = if req.allowed_models.is_empty() {
        vec!["*".to_string()]
    } else {
        req.allowed_models.clone()
    };

    let vk_cfg = VirtualKeyConfig {
        id: vk_id.clone(),
        name: req.agent_id.clone(),
        description: Some(format!(
            "Section 9 agent key (sensitivity={}, monthly_token_budget={})",
            req.sensitivity_level, req.monthly_token_budget
        )),
        value: Some(EnvVar::Literal(key_value.clone())),
        is_active: true,
        rate_limit_id: None,
        provider_configs: vec![VkProviderConfig {
            provider: "*".to_string(),
            weight: 1.0,
            allowed_models: allowed_models_cfg,
            key_names: vec!["*".to_string()],
        }],
        allowed_tools: None,
        denied_tools: None,
        team_alias: None,
        team_id: None,
        organization_id: None,
        access_group_id: None,
        user_email: None,
        user_id: None,
        created_at: Some(now_ms()),
        created_by: Some("section9-control-plane".to_string()),
        updated_at: Some(now_ms()),
        last_active: None,
        expires_at: None,
    };

    if let Err(e) = state.vk_store.upsert_key(&vk_cfg).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Failed to persist virtual key: {e}") })),
        )
            .into_response();
    }

    let vk = VirtualKey::new(key_value.clone(), vk_id.clone());
    state.vk_registry.register(vk).await;

    let allocation = AgentKeyAllocation {
        agent_id: req.agent_id.clone(),
        virtual_key_id: vk_id,
        virtual_key: key_value,
        sensitivity_level: req.sensitivity_level,
        monthly_token_budget: req.monthly_token_budget,
        tokens_used: 0,
        allowed_models: req.allowed_models,
    };

    if let Err(e) = state.section9_store.upsert_agent_key(&allocation).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(
                serde_json::json!({ "error": format!("Failed to persist agent allocation: {e}") }),
            ),
        )
            .into_response();
    }

    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "status": "ok",
            "allocation": allocation
        })),
    )
        .into_response()
}

/// `GET /api/v1/keys/{agent_id}/usage` — Get real persistent consumption vs monthly budget (#236, #251).
pub async fn get_agent_key_usage(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return unauthorized_response();
    }

    match state.section9_store.get_agent_key(&agent_id).await {
        Ok(Some(alloc)) => {
            let remaining = alloc.monthly_token_budget.saturating_sub(alloc.tokens_used);
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "agent_id": alloc.agent_id,
                    "sensitivity_level": alloc.sensitivity_level,
                    "monthly_token_budget": alloc.monthly_token_budget,
                    "tokens_used": alloc.tokens_used,
                    "tokens_remaining": remaining,
                    "quota_exceeded": alloc.tokens_used >= alloc.monthly_token_budget,
                    "allowed_models": alloc.allowed_models,
                })),
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Agent key not provisioned", "agent_id": agent_id })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Failed to query agent usage: {e}") })),
        )
            .into_response(),
    }
}

/// `GET /api/v1/routing/cel` — List active CEL routing rules (#238, #251).
pub async fn list_cel_rules(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return unauthorized_response();
    }
    let rules = state.cel_router.list_rules().await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "rules": rules
        })),
    )
        .into_response()
}

/// `PUT /api/v1/routing/cel` — Dynamically reload and persist CEL routing rules (#238, #251).
pub async fn reload_cel_rules(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(rules): Json<Vec<CelRoutingRule>>,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return unauthorized_response();
    }
    if let Err(e) = state.section9_store.replace_cel_rules(&rules).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Failed to persist CEL rules: {e}") })),
        )
            .into_response();
    }
    let count = rules.len();
    state.cel_router.reload_rules(rules).await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "reloaded": count
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// P2 #244 — 2-GPU Local Model Piloting Policy & Recommendation Evaluator
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct GpuEvaluateRequest {
    pub free_vram_gb: f64,
    pub cloud_escalation_rate: f64,
    pub avg_local_latency_ms: u64,
    #[serde(default)]
    pub active_models: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct GpuModelDecision {
    pub action: String,
    pub recommended_model: Option<String>,
    pub estimated_cloud_token_savings_pct: f64,
    pub gitops_pr_required: bool,
    pub reason: String,
    pub policy: GpuPilotingPolicy,
}

/// `GET /api/v1/fleet/models/policy` — Read current 2-GPU piloting thresholds (#244, #251).
pub async fn get_gpu_model_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return unauthorized_response();
    }
    let policy = state
        .section9_store
        .get_gpu_policy()
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "policy": policy
        })),
    )
        .into_response()
}

/// `PUT /api/v1/fleet/models/policy` — Hot-reload and persist 2-GPU piloting thresholds (#244, #251).
pub async fn update_gpu_model_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(policy): Json<GpuPilotingPolicy>,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return unauthorized_response();
    }
    if let Err(e) = state.section9_store.save_gpu_policy(&policy).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Failed to persist GPU policy: {e}") })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "policy": policy
        })),
    )
        .into_response()
}

/// `POST /api/v1/fleet/models/evaluate` — Evaluate Kusanagi GPU telemetry & cloud escalation (#244, #251).
pub async fn evaluate_gpu_models(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<GpuEvaluateRequest>,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return unauthorized_response();
    }

    let policy = state
        .section9_store
        .get_gpu_policy()
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let (action, recommended_model, savings_pct, gitops_pr, reason) = if req.free_vram_gb < 1.5
        || req.avg_local_latency_ms > policy.max_local_latency_ms
    {
        (
                "DOWNGRADE_OR_UNLOAD".to_string(),
                Some(policy.fallback_compact_model.clone()),
                0.0,
                policy.auto_gitops_pr,
                format!(
                    "Pressure GPU détectée (VRAM libre={:.2} Go, latence={} ms > {} ms) -> bascule vers modèle compact",
                    req.free_vram_gb, req.avg_local_latency_ms, policy.max_local_latency_ms
                ),
            )
    } else if req.free_vram_gb >= policy.min_free_vram_gb
        && req.cloud_escalation_rate > policy.max_cloud_escalation_rate
    {
        let savings = ((req.cloud_escalation_rate - policy.max_cloud_escalation_rate) * 100.0)
            .clamp(5.0, 65.0);
        (
                "UPGRADE_MODEL".to_string(),
                Some(policy.candidate_upgrade_model.clone()),
                (savings * 10.0).round() / 10.0,
                policy.auto_gitops_pr,
                format!(
                    "Escalade cloud élevée ({:.0}% > {:.0}%) avec {:.2} Go VRAM libre -> charger {} sur les 2 GPUs",
                    req.cloud_escalation_rate * 100.0,
                    policy.max_cloud_escalation_rate * 100.0,
                    req.free_vram_gb,
                    policy.candidate_upgrade_model
                ),
            )
    } else if req.free_vram_gb >= policy.min_free_vram_gb && req.active_models.is_empty() {
        (
            "LOAD_MODEL".to_string(),
            Some(policy.candidate_upgrade_model.clone()),
            35.0,
            policy.auto_gitops_pr,
            format!(
                "Aucun modèle local actif avec {:.2} Go VRAM libre -> charger {}",
                req.free_vram_gb, policy.candidate_upgrade_model
            ),
        )
    } else {
        (
                "KEEP".to_string(),
                None,
                0.0,
                false,
                format!(
                    "Flotte 2 GPUs optimale (VRAM libre={:.2} Go, escalade cloud={:.0}%, latence={} ms)",
                    req.free_vram_gb,
                    req.cloud_escalation_rate * 100.0,
                    req.avg_local_latency_ms
                ),
            )
    };

    (
        StatusCode::OK,
        Json(GpuModelDecision {
            action,
            recommended_model,
            estimated_cloud_token_savings_pct: savings_pct,
            gitops_pr_required: gitops_pr,
            reason,
            policy,
        }),
    )
        .into_response()
}
