use axum::{
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    Json,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Instant;

use crate::mcp::{evaluate_hitl_gate, HitlGateOutcome};
use crate::state::AppState;
use pylos_application::emit_mcp_audit_and_span;
use pylos_core::domain::mcp_server::ToolRiskLevel;
use pylos_core::domain::section9::Section9Repository;

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// Proxy handler: transfère la requête au serveur MCP cible
/// après validation des droits (Virtual Key ou Team), gate HITL et audit OTLP/SQL (#252).
pub async fn mcp_proxy_handler(
    State(state): State<AppState>,
    Path((server_name, path)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let start = Instant::now();
    let repo: Arc<dyn Section9Repository> = state.section9_store.clone();
    let full_path = if path.starts_with('/') {
        path.clone()
    } else {
        format!("/{path}")
    };

    // Detect JSON-RPC tools/call to apply HITL gate & precise tool_name auditing
    let rpc_json = serde_json::from_slice::<serde_json::Value>(&body).ok();
    let rpc_tool_call = rpc_json.as_ref().and_then(|v| {
        if v.get("method").and_then(|m| m.as_str()) == Some("tools/call") {
            let params = v.get("params")?;
            let name = params.get("name")?.as_str()?.to_string();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            Some((name, args))
        } else {
            None
        }
    });
    let audit_tool_name = rpc_tool_call
        .as_ref()
        .map(|(n, _)| n.clone())
        .unwrap_or_else(|| format!("proxy:{server_name}:{full_path}"));
    let args_hash = sha256_bytes(&body);

    let approval_token = headers
        .get("x-approval-token")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let workflow_id = headers
        .get("x-workflow-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let bolt_id = headers
        .get("x-bolt-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // 1. Extraire l'authentification
    let token = headers
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string());

    // Valider la Virtual Key (rate limit + existence)
    let virtual_key_id = if let Some(ref t) = token {
        // Check dans le registre mémoire (rate limit)
        if let Err(msg) = state.vk_registry.check_and_increment(t).await {
            tracing::warn!(key = %t, error = %msg, "MCP proxy rate limit exceeded");
            emit_mcp_audit_and_span(
                Some(&repo),
                t,
                &audit_tool_name,
                &args_hash,
                "rate_limited",
                None,
                workflow_id.as_deref(),
                bolt_id.as_deref(),
                ToolRiskLevel::ReadOnly,
                start.elapsed().as_millis() as u64,
                "rate_limited",
            )
            .await;
            return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": msg}))).into_response();
        }
        // Récupérer l'ID DB depuis le store
        match state.vk_store.get_key_by_value(t).await {
            Ok(Some(vk)) => Some(vk.id.clone()),
            _ => None,
        }
    } else {
        None
    };

    let team_id = headers
        .get("X-Team-Id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let actor = virtual_key_id
        .clone()
        .or_else(|| team_id.clone())
        .unwrap_or_else(|| "anonymous".to_string());

    // 2. Chercher le serveur MCP actif correspondant
    let servers = state.mcp_server_store.list().await.unwrap_or_default();
    let server = servers.into_iter().find(|s| {
        s.name == server_name
            && s.status == pylos_core::domain::mcp_server::McpServerStatus::Active
            && (match (&s.virtual_key_id, &s.team_id) {
                (Some(vk_id), Some(t_id)) => {
                    virtual_key_id.as_ref() == Some(vk_id) && team_id.as_ref() == Some(t_id)
                }
                (Some(vk_id), None) => virtual_key_id.as_ref() == Some(vk_id),
                (None, Some(t_id)) => team_id.as_ref() == Some(t_id),
                (None, None) => false,
            })
    });

    let srv = match server {
        Some(s) => s,
        None => {
            emit_mcp_audit_and_span(
                Some(&repo),
                &actor,
                &audit_tool_name,
                &args_hash,
                "denied",
                None,
                workflow_id.as_deref(),
                bolt_id.as_deref(),
                ToolRiskLevel::ReadOnly,
                start.elapsed().as_millis() as u64,
                "forbidden",
            )
            .await;
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "No active MCP server found for this key/team"})),
            )
                .into_response();
        }
    };

    // 2b. HITL Gate if JSON-RPC tools/call targets a mutate/destructive tool (#252)
    let (approval_id, risk_level) = if let Some((ref tool_name, ref tool_args)) = rpc_tool_call {
        match evaluate_hitl_gate(
            &state,
            tool_name,
            tool_args,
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
        }
    } else {
        (None, ToolRiskLevel::ReadOnly)
    };

    // 3. Forwarder la requête
    let target_url = srv.target_url.unwrap_or_else(|| {
        format!(
            "http://pylos-mcp-{}:8000",
            srv.name.replace(' ', "-").to_lowercase()
        )
    });

    let full_url = format!("{}{}", target_url.trim_end_matches('/'), full_path);

    let client = reqwest::Client::new();

    // Convertir la méthode et l'URL
    let reqwest_method =
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut proxy_req = client.request(reqwest_method, &full_url);

    // Copier les en-têtes en excluant ceux qui portent les credentials de l'appelant
    // ou un contexte de proxy : un serveur MCP amont ne doit jamais recevoir le
    // Bearer/Virtual Key du client.
    for (key, value) in headers.iter() {
        let key_str = key.as_str().to_string();
        if let Ok(val_str) = value.to_str() {
            if forwardable_header(&key_str) {
                proxy_req = proxy_req.header(&key_str, val_str);
            }
        }
    }

    // Copier le body
    if !body.is_empty() {
        proxy_req = proxy_req.body(body.to_vec());
    }

    let decision = if approval_id.is_some() {
        "approved"
    } else {
        "allow"
    };

    match proxy_req.send().await {
        Ok(resp) => {
            let status_code = resp.status().as_u16();
            let resp_headers = resp.headers().clone();
            let resp_body = resp.bytes().await.unwrap_or_default();

            let mut response = axum::response::Response::new(axum::body::Body::from(resp_body));
            *response.status_mut() =
                StatusCode::from_u16(status_code).unwrap_or(StatusCode::BAD_GATEWAY);

            for (key, value) in resp_headers.iter() {
                let key_lower = key.as_str().to_lowercase();
                if key_lower != "transfer-encoding"
                    && key_lower != "content-length"
                    && key_lower != "set-cookie"
                {
                    if let Ok(val_str) = value.to_str() {
                        if let Ok(header_name) =
                            axum::http::HeaderName::from_bytes(key.as_str().as_bytes())
                        {
                            if let Ok(header_value) = axum::http::HeaderValue::from_str(val_str) {
                                response.headers_mut().insert(header_name, header_value);
                            }
                        }
                    }
                }
            }

            let status_str = format!("http_{status_code}");
            emit_mcp_audit_and_span(
                Some(&repo),
                &actor,
                &audit_tool_name,
                &args_hash,
                decision,
                approval_id.as_deref(),
                workflow_id.as_deref(),
                bolt_id.as_deref(),
                risk_level,
                start.elapsed().as_millis() as u64,
                &status_str,
            )
            .await;

            response
        }
        Err(e) => {
            tracing::warn!(server = %server_name, error = %e, "MCP proxy request failed");
            emit_mcp_audit_and_span(
                Some(&repo),
                &actor,
                &audit_tool_name,
                &args_hash,
                decision,
                approval_id.as_deref(),
                workflow_id.as_deref(),
                bolt_id.as_deref(),
                risk_level,
                start.elapsed().as_millis() as u64,
                "bad_gateway",
            )
            .await;
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": "MCP server unreachable",
                    "server": server_name
                })),
            )
                .into_response()
        }
    }
}

/// Endpoint de statut pour un serveur MCP (GET /mcp/:server_name)
pub async fn mcp_server_status(
    State(state): State<AppState>,
    Path(server_name): Path<String>,
) -> impl IntoResponse {
    let servers = state.mcp_server_store.list().await.unwrap_or_default();
    let server = servers.into_iter().find(|s| s.name == server_name);

    match server {
        Some(s) => (
            StatusCode::OK,
            Json(json!({
                "id": s.id,
                "name": s.name,
                "server_type": s.server_type.to_string(),
                "status": s.status.to_string(),
                "target_url": s.target_url,
                "active": s.status == pylos_core::domain::mcp_server::McpServerStatus::Active,
            })),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("MCP server '{server_name}' not found")})),
        )
            .into_response(),
    }
}
/// En-têtes qui ne doivent JAMAIS être transmis à un serveur MCP amont :
/// credentials de l'appelant, contexte de proxy, cookies et en-têtes de connexion.
pub fn forwardable_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "host"
            | "authorization"
            | "x-admin-key"
            | "x-team-id"
            | "cookie"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "x-forwarded-for"
            | "x-forwarded-host"
            | "x-forwarded-proto"
            | "x-real-ip"
            | "connection"
            | "keep-alive"
            | "transfer-encoding"
            | "upgrade"
    )
}

#[cfg(test)]
mod tests {
    use super::forwardable_header;

    #[test]
    fn test_sensitive_headers_are_not_forwarded() {
        for header in [
            "Authorization",
            "authorization",
            "X-Admin-Key",
            "X-Team-Id",
            "Cookie",
            "Host",
            "Proxy-Authorization",
            "X-Forwarded-For",
        ] {
            assert!(
                !forwardable_header(header),
                "{header} ne doit pas etre transmis"
            );
        }
    }

    #[test]
    fn test_safe_headers_are_forwarded() {
        for header in ["content-type", "accept", "user-agent", "mcp-session-id"] {
            assert!(forwardable_header(header), "{header} doit etre transmis");
        }
    }
}
