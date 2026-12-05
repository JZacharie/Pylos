use axum::{
    extract::{Extension, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::middleware::virtual_key::VirtualKeyInfo;
use crate::state::AppState;
use pylos_application::{
    emit_mcp_audit_and_span, hash_tool_args, summarize_tool_args, PendingApprovalSummary,
};
use pylos_core::domain::mcp_server::{
    McpServer, McpServerStatus, McpServerType, McpTransportConfig, ToolRiskLevel,
};
use pylos_core::domain::section9::{ApprovalStatus, PendingToolApproval, Section9Repository};

#[derive(Debug, Deserialize)]
pub struct CreateMcpServerRequest {
    pub name: String,
    #[serde(rename = "server_type")]
    pub server_type: String,
    pub target_url: Option<String>,
    pub container_image: Option<String>,
    pub env_vars: Option<Value>,
    pub virtual_key_id: Option<String>,
    pub team_id: Option<String>,
    pub transport_config: Option<McpTransportConfig>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateMcpServerRequest {
    pub name: Option<String>,
    pub server_type: Option<String>,
    pub status: Option<String>,
    pub target_url: Option<String>,
    pub container_image: Option<String>,
    pub env_vars: Option<Value>,
    pub virtual_key_id: Option<String>,
    pub team_id: Option<String>,
    pub transport_config: Option<McpTransportConfig>,
}

#[derive(Debug, Serialize)]
pub struct McpServerResponse {
    pub id: String,
    pub name: String,
    pub server_type: String,
    pub status: String,
    pub target_url: Option<String>,
    pub container_image: Option<String>,
    pub env_vars: Option<Value>,
    pub virtual_key_id: Option<String>,
    pub team_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_config: Option<McpTransportConfig>,
    pub created_at: i64,
    pub updated_at: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn server_to_response(s: McpServer) -> McpServerResponse {
    McpServerResponse {
        id: s.id,
        name: s.name,
        server_type: s.server_type.to_string(),
        status: s.status.to_string(),
        target_url: s.target_url,
        container_image: s.container_image,
        env_vars: s.env_vars,
        virtual_key_id: s.virtual_key_id,
        team_id: s.team_id,
        transport_config: s.transport_config,
        created_at: s.created_at,
        updated_at: s.updated_at,
    }
}

fn generate_id() -> String {
    use std::fmt::Write;
    let mut id = String::with_capacity(36);
    for i in 0..36 {
        if i == 8 || i == 13 || i == 18 || i == 23 {
            id.push('-');
        } else {
            write!(id, "{:x}", fastrand::u8(..)).ok();
        }
    }
    id
}

fn internal_err(msg: String) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": msg})),
    )
}

fn not_found(msg: String) -> (StatusCode, Json<Value>) {
    (StatusCode::NOT_FOUND, Json(json!({"error": msg})))
}

pub async fn list_mcp_servers(State(state): State<AppState>) -> impl IntoResponse {
    match state.mcp_server_store.list().await {
        Ok(servers) => {
            let res: Vec<McpServerResponse> = servers.into_iter().map(server_to_response).collect();
            (StatusCode::OK, Json(json!(res))).into_response()
        }
        Err(e) => internal_err(e.to_string()).into_response(),
    }
}

pub async fn get_mcp_server(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    match state.mcp_server_store.get(&id).await {
        Ok(server) => (StatusCode::OK, Json(json!(server_to_response(server)))).into_response(),
        Err(e) => match &e {
            pylos_core::error::PylosError::NotFound(_) => not_found(e.to_string()).into_response(),
            _ => internal_err(e.to_string()).into_response(),
        },
    }
}

pub async fn create_mcp_server(
    State(state): State<AppState>,
    Json(req): Json<CreateMcpServerRequest>,
) -> impl IntoResponse {
    let now = now_ms();

    let server_type = match req.server_type.as_str() {
        "python" => McpServerType::Python,
        "node" => McpServerType::Node,
        other => McpServerType::Custom(other.to_string()),
    };

    let server = McpServer {
        id: generate_id(),
        name: req.name,
        server_type,
        status: McpServerStatus::Inactive,
        target_url: req.target_url,
        container_image: req.container_image,
        env_vars: req.env_vars,
        virtual_key_id: req.virtual_key_id,
        team_id: req.team_id,
        transport_config: req.transport_config,
        created_at: now,
        updated_at: now,
    };

    match state.mcp_server_store.create(&server).await {
        Ok(created) => (
            StatusCode::CREATED,
            Json(json!(server_to_response(created))),
        )
            .into_response(),
        Err(e) => internal_err(e.to_string()).into_response(),
    }
}

pub async fn update_mcp_server(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(req): Json<UpdateMcpServerRequest>,
) -> impl IntoResponse {
    let existing = match state.mcp_server_store.get(&id).await {
        Ok(s) => s,
        Err(e) => {
            return match &e {
                pylos_core::error::PylosError::NotFound(_) => {
                    not_found(e.to_string()).into_response()
                }
                _ => internal_err(e.to_string()).into_response(),
            }
        }
    };

    let now = now_ms();

    let updated = McpServer {
        id: existing.id.clone(),
        name: req.name.unwrap_or(existing.name.clone()),
        server_type: req
            .server_type
            .as_deref()
            .map(|s| match s {
                "python" => McpServerType::Python,
                "node" => McpServerType::Node,
                other => McpServerType::Custom(other.to_string()),
            })
            .unwrap_or(existing.server_type.clone()),
        status: req
            .status
            .as_deref()
            .map(|s| match s {
                "active" => McpServerStatus::Active,
                "inactive" => McpServerStatus::Inactive,
                "error" => McpServerStatus::Error,
                _ => existing.status.clone(),
            })
            .unwrap_or(existing.status.clone()),
        target_url: req.target_url.or(existing.target_url.clone()),
        container_image: req.container_image.or(existing.container_image.clone()),
        env_vars: req.env_vars.or(existing.env_vars.clone()),
        virtual_key_id: req.virtual_key_id.or(existing.virtual_key_id.clone()),
        team_id: req.team_id.or(existing.team_id.clone()),
        transport_config: req.transport_config.or(existing.transport_config.clone()),
        created_at: existing.created_at,
        updated_at: now,
    };

    match state.mcp_server_store.update(&updated).await {
        Ok(saved) => {
            let _ = state.mcp_registry.sync_server(&saved).await;
            (StatusCode::OK, Json(json!(server_to_response(saved)))).into_response()
        }
        Err(e) => internal_err(e.to_string()).into_response(),
    }
}

pub async fn delete_mcp_server(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    match state.mcp_server_store.delete(&id).await {
        Ok(_) => {
            state.mcp_registry.remove_server(&id).await;
            (StatusCode::OK, Json(json!({"deleted": true}))).into_response()
        }
        Err(e) => match &e {
            pylos_core::error::PylosError::NotFound(_) => not_found(e.to_string()).into_response(),
            _ => internal_err(e.to_string()).into_response(),
        },
    }
}

pub async fn activate_mcp_server(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    match state
        .mcp_server_store
        .set_status(&id, &McpServerStatus::Active)
        .await
    {
        Ok(server) => {
            let _ = state.mcp_registry.sync_server(&server).await;
            (StatusCode::OK, Json(json!(server_to_response(server)))).into_response()
        }
        Err(e) => match &e {
            pylos_core::error::PylosError::NotFound(_) => not_found(e.to_string()).into_response(),
            _ => internal_err(e.to_string()).into_response(),
        },
    }
}

pub async fn deactivate_mcp_server(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    match state
        .mcp_server_store
        .set_status(&id, &McpServerStatus::Inactive)
        .await
    {
        Ok(server) => {
            state.mcp_registry.remove_server(&id).await;
            (StatusCode::OK, Json(json!(server_to_response(server)))).into_response()
        }
        Err(e) => match &e {
            pylos_core::error::PylosError::NotFound(_) => not_found(e.to_string()).into_response(),
            _ => internal_err(e.to_string()).into_response(),
        },
    }
}

#[derive(Debug, Deserialize)]
pub struct CallToolRequest {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub approval_token: Option<String>,
    #[serde(default)]
    pub workflow_id: Option<String>,
    #[serde(default)]
    pub bolt_id: Option<String>,
}

pub fn hitl_is_enabled() -> bool {
    std::env::var("PYLOS_HITL_ENABLED")
        .map(|v| v != "false" && v != "0")
        .unwrap_or(true)
}

pub enum HitlGateOutcome {
    Allow {
        approval_id: Option<String>,
        risk_level: ToolRiskLevel,
    },
    Blocked(Response),
}

/// Shared HITL gate for `/mcp/tools/call` and `/mcp/{server}/{path}` proxy (#252).
#[allow(clippy::too_many_arguments)]
pub async fn evaluate_hitl_gate(
    state: &AppState,
    tool_name: &str,
    arguments: &Value,
    actor: &str,
    approval_token: Option<&str>,
    workflow_id: Option<&str>,
    bolt_id: Option<&str>,
) -> HitlGateOutcome {
    let (risk_level, requires_hitl) = state.mcp_registry.get_tool_risk(tool_name).await;
    if !hitl_is_enabled() || !requires_hitl {
        return HitlGateOutcome::Allow {
            approval_id: None,
            risk_level,
        };
    }

    let args_hash = hash_tool_args(arguments);
    let args_summary = summarize_tool_args(arguments);
    let repo: Arc<dyn Section9Repository> = state.section9_store.clone();

    if let Some(token) = approval_token {
        match repo
            .consume_approval_token(token, tool_name, &args_hash)
            .await
        {
            Ok(Some(consumed)) => {
                return HitlGateOutcome::Allow {
                    approval_id: Some(consumed.approval_id),
                    risk_level,
                };
            }
            _ => {
                emit_mcp_audit_and_span(
                    Some(&repo),
                    actor,
                    tool_name,
                    &args_hash,
                    "denied",
                    None,
                    workflow_id,
                    bolt_id,
                    risk_level,
                    0,
                    "invalid_approval_token",
                )
                .await;
                return HitlGateOutcome::Blocked(
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": format!("Invalid, expired, or mismatched approval_token for tool '{tool_name}'"),
                            "status": "denied"
                        })),
                    )
                        .into_response(),
                );
            }
        }
    }

    let approval_id = format!("apr-{:016x}", fastrand::u64(..));
    let now = now_ms();
    let pending = PendingToolApproval {
        approval_id: approval_id.clone(),
        tool_name: tool_name.to_string(),
        risk_level,
        args_hash: args_hash.clone(),
        args_summary: args_summary.clone(),
        actor: actor.to_string(),
        workflow_id: workflow_id.map(|s| s.to_string()),
        bolt_id: bolt_id.map(|s| s.to_string()),
        status: ApprovalStatus::Pending,
        approval_token: None,
        decided_by: None,
        decision_reason: None,
        created_at: now,
        updated_at: now,
        expires_at: now + 15 * 60 * 1000,
    };
    let _ = repo.create_tool_approval(&pending).await;

    emit_mcp_audit_and_span(
        Some(&repo),
        actor,
        tool_name,
        &args_hash,
        "pending_approval",
        Some(&approval_id),
        workflow_id,
        bolt_id,
        risk_level,
        0,
        "pending_approval",
    )
    .await;

    let summary = PendingApprovalSummary {
        approval_id,
        tool_name: tool_name.to_string(),
        risk_level,
        args_hash,
        args_summary,
    };

    HitlGateOutcome::Blocked(
        (
            StatusCode::ACCEPTED,
            Json(json!({
                "status": "pending_approval",
                "pending_approval": summary,
            })),
        )
            .into_response(),
    )
}

/// Endpoint S-MCP-04: GET /mcp/tools/list
/// Renvoie les outils disponibles au format standard OpenAI Tool, filtrés selon les autorisations
pub async fn list_tools_endpoint(
    State(state): State<AppState>,
    vk_info: Option<Extension<Option<VirtualKeyInfo>>>,
) -> impl IntoResponse {
    let (allowed, denied) = match vk_info.and_then(|Extension(vk)| vk) {
        Some(vk) => (vk.allowed_tools, vk.denied_tools),
        None => (None, None),
    };
    let tools = state
        .mcp_registry
        .list_tools(allowed.as_deref(), denied.as_deref())
        .await;
    (StatusCode::OK, Json(json!({ "tools": tools }))).into_response()
}

/// Endpoint POST /mcp/tools/call
/// Exécute un outil MCP ou built-in (avec gate HITL & audit OTLP/SQL #252)
pub async fn call_tool_endpoint(
    State(state): State<AppState>,
    vk_info: Option<Extension<Option<VirtualKeyInfo>>>,
    headers: HeaderMap,
    Json(req): Json<CallToolRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    let vk_opt = vk_info.and_then(|Extension(vk)| vk);
    let actor = vk_opt
        .as_ref()
        .map(|vk| vk.id.clone())
        .unwrap_or_else(|| "anonymous".to_string());
    let (allowed, denied) = match vk_opt {
        Some(vk) => (vk.allowed_tools, vk.denied_tools),
        None => (None, None),
    };

    let approval_token = req.approval_token.clone().or_else(|| {
        headers
            .get("x-approval-token")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    });
    let workflow_id = req.workflow_id.clone().or_else(|| {
        headers
            .get("x-workflow-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    });
    let bolt_id = req.bolt_id.clone().or_else(|| {
        headers
            .get("x-bolt-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    });

    let args_hash = hash_tool_args(&req.arguments);
    let repo: Arc<dyn Section9Repository> = state.section9_store.clone();

    let (approval_id, risk_level) = match evaluate_hitl_gate(
        &state,
        &req.name,
        &req.arguments,
        &actor,
        approval_token.as_deref(),
        workflow_id.as_deref(),
        bolt_id.as_deref(),
    )
    .await
    {
        HitlGateOutcome::Allow {
            approval_id,
            risk_level,
        } => (approval_id, risk_level),
        HitlGateOutcome::Blocked(resp) => return resp,
    };

    let decision = if approval_id.is_some() {
        "approved"
    } else {
        "allow"
    };

    let res = state
        .mcp_registry
        .execute_tool(
            &req.name,
            req.arguments,
            allowed.as_deref(),
            denied.as_deref(),
        )
        .await;
    let latency_ms = start.elapsed().as_millis() as u64;

    match res {
        Ok(call_res) => {
            let status = if call_res.is_error {
                "tool_error"
            } else {
                "ok"
            };
            emit_mcp_audit_and_span(
                Some(&repo),
                &actor,
                &req.name,
                &args_hash,
                decision,
                approval_id.as_deref(),
                workflow_id.as_deref(),
                bolt_id.as_deref(),
                risk_level,
                latency_ms,
                status,
            )
            .await;
            (StatusCode::OK, Json(json!(call_res))).into_response()
        }
        Err(e) => {
            let (status_code, status_str, resp) = match &e {
                pylos_core::error::PylosError::NotFound(msg) => (
                    StatusCode::NOT_FOUND,
                    "not_found",
                    not_found(msg.clone()).into_response(),
                ),
                pylos_core::error::PylosError::Unauthorized(msg) => (
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    (StatusCode::FORBIDDEN, Json(json!({"error": msg}))).into_response(),
                ),
                pylos_core::error::PylosError::InvalidRequest(msg) => (
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response(),
                ),
                _ => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "error",
                    internal_err(e.to_string()).into_response(),
                ),
            };
            let _ = status_code;
            emit_mcp_audit_and_span(
                Some(&repo),
                &actor,
                &req.name,
                &args_hash,
                if status_str == "forbidden" {
                    "denied"
                } else {
                    decision
                },
                approval_id.as_deref(),
                workflow_id.as_deref(),
                bolt_id.as_deref(),
                risk_level,
                latency_ms,
                status_str,
            )
            .await;
            resp
        }
    }
}
