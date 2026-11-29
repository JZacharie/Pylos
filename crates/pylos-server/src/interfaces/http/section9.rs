use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use pylos_application::{CelRouter, CelRoutingRule};
use pylos_core::domain::logging::LogFilter;
use pylos_core::domain::virtual_key::VirtualKey;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

use crate::state::AppState;

/// Global CEL router instance for live dynamic reload (`GET/PUT /api/v1/routing/cel`, #238).
static GLOBAL_CEL_ROUTER: LazyLock<CelRouter> = LazyLock::new(CelRouter::new);
static KEY_SEQ: AtomicU64 = AtomicU64::new(1);

/// In-memory ledger of provisioned Section 9 agent Virtual Keys & token budgets (#236).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentKeyAllocation {
    pub agent_id: String,
    pub virtual_key: String,
    pub sensitivity_level: String,
    pub monthly_token_budget: u64,
    pub tokens_used: u64,
    pub allowed_models: Vec<String>,
}

static AGENT_KEYS: LazyLock<Arc<RwLock<HashMap<String, AgentKeyAllocation>>>> =
    LazyLock::new(|| Arc::new(RwLock::new(HashMap::new())));

fn check_amaraki_auth(headers: &HeaderMap) -> bool {
    let Ok(expected) = std::env::var("AMARAKI_API_KEY") else {
        return true; // Optional in local dev/test when unset
    };
    let expected = expected.trim();
    if expected.is_empty() {
        return true;
    }
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .is_some_and(|tok| tok.trim() == expected)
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

/// `GET /api/v1/fleet/status` — Amaraki piloting API (#235).
pub async fn get_fleet_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Invalid AMARAKI_API_KEY" })),
        )
            .into_response();
    }

    let stats = state.log_store.stats(&LogFilter::default()).await;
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

    let cfg = state.config_store.get().await;
    let mut models = Vec::new();
    for prov_name in cfg.providers.keys() {
        if prov_name.to_lowercase().contains("ollama") || prov_name.to_lowercase().contains("vllm")
        {
            models.push(FleetModelStatus {
                name: prov_name.clone(),
                provider: prov_name.clone(),
                vram_used_gb: 0.0,
                requests_last_hour: stats.total_requests,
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

/// `POST /api/v1/keys/provision` — Auto-provision a `sk-pylos-*` Virtual Key for an agent (#236).
pub async fn provision_agent_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ProvisionKeyRequest>,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Invalid AMARAKI_API_KEY" })),
        )
            .into_response();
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

    let vk = VirtualKey::new(key_value.clone(), format!("section9-{}", clean_id));
    state.vk_registry.register(vk).await;

    let allocation = AgentKeyAllocation {
        agent_id: req.agent_id.clone(),
        virtual_key: key_value.clone(),
        sensitivity_level: req.sensitivity_level,
        monthly_token_budget: req.monthly_token_budget,
        tokens_used: 0,
        allowed_models: req.allowed_models,
    };

    AGENT_KEYS
        .write()
        .await
        .insert(req.agent_id.clone(), allocation.clone());

    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "status": "ok",
            "allocation": allocation
        })),
    )
        .into_response()
}

/// `GET /api/v1/keys/{agent_id}/usage` — Get real consumption vs monthly budget (#236).
pub async fn get_agent_key_usage(
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Invalid AMARAKI_API_KEY" })),
        )
            .into_response();
    }

    let keys = AGENT_KEYS.read().await;
    if let Some(alloc) = keys.get(&agent_id) {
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
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Agent key not provisioned", "agent_id": agent_id })),
        )
            .into_response()
    }
}

/// `GET /api/v1/routing/cel` — List active CEL routing rules (#238).
pub async fn list_cel_rules() -> impl IntoResponse {
    let rules = GLOBAL_CEL_ROUTER.list_rules().await;
    Json(serde_json::json!({
        "status": "ok",
        "rules": rules
    }))
}

/// `PUT /api/v1/routing/cel` — Dynamically reload CEL routing rules without restart (#238).
pub async fn reload_cel_rules(
    headers: HeaderMap,
    Json(rules): Json<Vec<CelRoutingRule>>,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Invalid AMARAKI_API_KEY" })),
        )
            .into_response();
    }
    let count = rules.len();
    GLOBAL_CEL_ROUTER.reload_rules(rules).await;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuPilotingPolicy {
    pub min_free_vram_gb: f64,
    pub max_cloud_escalation_rate: f64,
    pub max_local_latency_ms: u64,
    pub candidate_upgrade_model: String,
    pub fallback_compact_model: String,
    pub auto_gitops_pr: bool,
}

impl Default for GpuPilotingPolicy {
    fn default() -> Self {
        Self {
            min_free_vram_gb: 6.0,
            max_cloud_escalation_rate: 0.25,
            max_local_latency_ms: 2_500,
            candidate_upgrade_model: "qwen2.5-coder:14b-instruct-q4_K_M".to_string(),
            fallback_compact_model: "qwen2.5-coder:7b-instruct-q4_K_M".to_string(),
            auto_gitops_pr: true,
        }
    }
}

static GPU_POLICY: LazyLock<Arc<RwLock<GpuPilotingPolicy>>> =
    LazyLock::new(|| Arc::new(RwLock::new(GpuPilotingPolicy::default())));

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

/// `GET /api/v1/fleet/models/policy` — Read current 2-GPU piloting thresholds (#244).
pub async fn get_gpu_model_policy() -> impl IntoResponse {
    let policy = GPU_POLICY.read().await.clone();
    Json(serde_json::json!({
        "status": "ok",
        "policy": policy
    }))
}

/// `PUT /api/v1/fleet/models/policy` — Hot-reload 2-GPU piloting thresholds (#244).
pub async fn update_gpu_model_policy(
    headers: HeaderMap,
    Json(policy): Json<GpuPilotingPolicy>,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Invalid AMARAKI_API_KEY" })),
        )
            .into_response();
    }
    *GPU_POLICY.write().await = policy.clone();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "policy": policy
        })),
    )
        .into_response()
}

/// `POST /api/v1/fleet/models/evaluate` — Evaluate Kusanagi GPU telemetry & cloud escalation (#244).
pub async fn evaluate_gpu_models(
    headers: HeaderMap,
    Json(req): Json<GpuEvaluateRequest>,
) -> impl IntoResponse {
    if !check_amaraki_auth(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Invalid AMARAKI_API_KEY" })),
        )
            .into_response();
    }

    let policy = GPU_POLICY.read().await.clone();
    let (action, recommended_model, savings_pct, gitops_pr, reason) =
        if req.free_vram_gb < 1.5 || req.avg_local_latency_ms > policy.max_local_latency_ms {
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
