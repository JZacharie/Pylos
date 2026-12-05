use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::join_all;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use pylos_core::domain::logging::now_ms;
use pylos_core::domain::mcp_server::{McpContentItem, ToolRiskLevel};
use pylos_core::domain::openai::{
    ChatCompletionMessage, ChatCompletionRequest, MessageRole, ToolCall, ToolCallFunction,
};
use pylos_core::domain::request::{
    PylosRequest, PylosResponse, RequestContext, StreamToolCallChunk,
};
use pylos_core::domain::section9::{
    ApprovalStatus, McpAuditEntry, PendingToolApproval, Section9Repository,
};
use pylos_core::error::PylosError;

use super::registry::McpToolRegistry;
use crate::otel_plugin::{record_mcp_tool_span, McpToolSpanRecord};
use crate::use_cases::inference::InferenceOrchestrator;

const DEFAULT_APPROVAL_TTL_MS: i64 = 15 * 60 * 1000;

/// Compute canonical SHA-256 hex hash of tool arguments.
pub fn hash_tool_args(args: &serde_json::Value) -> String {
    let serialized = serde_json::to_string(args).unwrap_or_else(|_| "null".to_string());
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Build a redacted, truncated summary of tool arguments for HITL review (never leaks raw secrets).
pub fn summarize_tool_args(args: &serde_json::Value) -> String {
    fn redact(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::Object(map) => {
                let mut out = serde_json::Map::new();
                for (k, val) in map {
                    let lower = k.to_ascii_lowercase();
                    if lower.contains("password")
                        || lower.contains("secret")
                        || lower.contains("token")
                        || lower.contains("api_key")
                        || lower.contains("authorization")
                    {
                        out.insert(k.clone(), serde_json::Value::String("[REDACTED]".into()));
                    } else {
                        out.insert(k.clone(), redact(val));
                    }
                }
                serde_json::Value::Object(out)
            }
            serde_json::Value::Array(arr) => {
                serde_json::Value::Array(arr.iter().map(redact).collect())
            }
            other => other.clone(),
        }
    }

    let s = serde_json::to_string(&redact(args)).unwrap_or_else(|_| "{}".to_string());
    if s.len() > 256 {
        format!("{}...", &s[..253])
    } else {
        s
    }
}

/// Summary returned to callers when an HITL gate pauses a `mutate`/`destructive` tool (#252).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingApprovalSummary {
    pub approval_id: String,
    pub tool_name: String,
    pub risk_level: ToolRiskLevel,
    pub args_hash: String,
    pub args_summary: String,
}

/// Emit both an OTLP `tool.<name>` span and an immutable SQL audit record (#252).
#[allow(clippy::too_many_arguments)]
pub async fn emit_mcp_audit_and_span(
    repo: Option<&Arc<dyn Section9Repository>>,
    actor: &str,
    tool_name: &str,
    args_hash: &str,
    decision: &str,
    approval_id: Option<&str>,
    workflow_id: Option<&str>,
    bolt_id: Option<&str>,
    risk_level: ToolRiskLevel,
    latency_ms: u64,
    status: &str,
) {
    record_mcp_tool_span(&McpToolSpanRecord {
        tool_name,
        actor,
        args_hash,
        decision,
        approval_id,
        workflow_id,
        bolt_id,
        risk_level: &risk_level.to_string(),
        latency_ms,
        status,
    });

    if let Some(store) = repo {
        let entry = McpAuditEntry {
            id: format!("aud-{:016x}", fastrand::u64(..)),
            actor: actor.to_string(),
            tool_name: tool_name.to_string(),
            args_hash: args_hash.to_string(),
            decision: decision.to_string(),
            approval_id: approval_id.map(|s| s.to_string()),
            workflow_id: workflow_id.map(|s| s.to_string()),
            bolt_id: bolt_id.map(|s| s.to_string()),
            latency_ms,
            status: status.to_string(),
            created_at: now_ms(),
        };
        if let Err(e) = store.append_mcp_audit(&entry).await {
            warn!(tool = %tool_name, error = %e, "Failed to persist MCP audit entry");
        }
    }
}

/// Configuration de l'agent loop Pylos
#[derive(Clone)]
pub struct AgentLoopConfig {
    /// Nombre maximal d'itérations tool_call -> LLM (défaut : 5)
    pub max_iterations: usize,
    /// Timeout d'exécution d'un tool individuel (défaut : 30 secondes)
    pub tool_timeout: Duration,
    /// Exécution automatique des tool_calls côté serveur (défaut : true)
    pub auto_execute_tools: bool,
    /// Active le gate HITL sur les outils `mutate`/`destructive` (défaut : true)
    pub hitl_enabled: bool,
    /// Jeton d'approbation HITL fourni par Amaraki/Mnemosyne pour débloquer un outil
    pub approval_token: Option<String>,
    /// Identifiant de workflow AI-DLC pour la piste d'audit
    pub workflow_id: Option<String>,
    /// Identifiant de bolt AI-DLC pour la piste d'audit
    pub bolt_id: Option<String>,
    /// Acteur / Virtual Key ID pour la piste d'audit
    pub actor: Option<String>,
    /// Dépôt Section 9 pour persister les approbations HITL et l'audit SQL
    pub section9_repo: Option<Arc<dyn Section9Repository>>,
}

impl std::fmt::Debug for AgentLoopConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentLoopConfig")
            .field("max_iterations", &self.max_iterations)
            .field("tool_timeout", &self.tool_timeout)
            .field("auto_execute_tools", &self.auto_execute_tools)
            .field("hitl_enabled", &self.hitl_enabled)
            .field(
                "approval_token",
                &self.approval_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("workflow_id", &self.workflow_id)
            .field("bolt_id", &self.bolt_id)
            .field("actor", &self.actor)
            .finish()
    }
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self {
            max_iterations: 5,
            tool_timeout: Duration::from_secs(30),
            auto_execute_tools: true,
            hitl_enabled: true,
            approval_token: None,
            workflow_id: None,
            bolt_id: None,
            actor: None,
            section9_repo: None,
        }
    }
}

/// Accumulateur pour reconstituer les ToolCalls fragmentés en streaming SSE
#[derive(Debug, Default)]
pub struct StreamToolCallAccumulator {
    calls: HashMap<i32, (Option<String>, Option<String>, String)>,
}

impl StreamToolCallAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Intègre un chunk de streaming
    pub fn ingest(&mut self, chunk: &StreamToolCallChunk) {
        let entry = self
            .calls
            .entry(chunk.index)
            .or_insert_with(|| (None, None, String::new()));

        if let Some(ref id) = chunk.id {
            entry.0 = Some(id.clone());
        }
        if let Some(ref f) = chunk.function {
            if let Some(ref name) = f.name {
                entry.1 = Some(name.clone());
            }
            if let Some(ref args) = f.arguments {
                entry.2.push_str(args);
            }
        }
    }

    /// Reconstitue la liste ordonnée des appels d'outils
    pub fn to_tool_calls(&self) -> Vec<ToolCall> {
        let mut sorted_keys: Vec<_> = self.calls.keys().copied().collect();
        sorted_keys.sort();

        let mut res = Vec::new();
        for k in sorted_keys {
            if let Some((id, name, args)) = self.calls.get(&k) {
                res.push(ToolCall {
                    id: id.clone().unwrap_or_else(|| format!("call_{k}")),
                    call_type: "function".to_string(),
                    function: ToolCallFunction {
                        name: name.clone().unwrap_or_default(),
                        arguments: args.clone(),
                    },
                    index: Some(k),
                });
            }
        }
        res
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }
}

/// Exécute une liste de tool calls en parallèle avec timeout individuel (S-MCP-07)
pub async fn execute_tool_calls_parallel(
    registry: &McpToolRegistry,
    tool_calls: &[ToolCall],
    timeout: Duration,
    allowed_tools: Option<&[String]>,
    denied_tools: Option<&[String]>,
) -> Vec<(String, String, String)> {
    let mut tasks = Vec::with_capacity(tool_calls.len());

    for call in tool_calls {
        let tool_name = call.function.name.clone();
        let call_id = call.id.clone();
        let args_val = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
            .unwrap_or(serde_json::Value::Null);

        let registry = registry.clone();
        let allowed = allowed_tools.map(|s| s.to_vec());
        let denied = denied_tools.map(|s| s.to_vec());

        tasks.push(async move {
            let exec_future = registry.execute_tool(
                &tool_name,
                args_val,
                allowed.as_deref(),
                denied.as_deref(),
            );

            let res = tokio::time::timeout(timeout, exec_future).await;

            match res {
                Ok(Ok(call_result)) => {
                    let text = call_result
                        .content
                        .iter()
                        .filter_map(|c| match c {
                            McpContentItem::Text { text } => Some(text.as_str()),
                            McpContentItem::Resource {
                                text: Some(ref t), ..
                            } => Some(t.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");

                    let text = if text.is_empty() {
                        serde_json::to_string(&call_result).unwrap_or_else(|_| "{}".to_string())
                    } else {
                        text
                    };
                    (call_id, tool_name, text)
                }
                Ok(Err(e)) => {
                    warn!(tool = %tool_name, error = %e, "Tool execution failed in agent loop");
                    (
                        call_id,
                        tool_name,
                        format!("{{\"error\": \"Tool execution failed: {}\"}}", e),
                    )
                }
                Err(_) => {
                    warn!(tool = %tool_name, timeout_secs = timeout.as_secs(), "Tool execution timed out");
                    (
                        call_id,
                        tool_name,
                        format!(
                            "{{\"error\": \"Tool execution timed out after {} seconds\"}}",
                            timeout.as_secs()
                        ),
                    )
                }
            }
        });
    }

    join_all(tasks).await
}

/// Orchestre la boucle agent complète non-streaming (S-MCP-06 / S-MCP-09)
pub async fn run_agent_loop(
    orchestrator: Arc<InferenceOrchestrator>,
    registry: Arc<McpToolRegistry>,
    mut chat_req: ChatCompletionRequest,
    mut ctx: RequestContext,
    config: &AgentLoopConfig,
    allowed_tools: Option<&[String]>,
    denied_tools: Option<&[String]>,
) -> Result<(PylosResponse, RequestContext), PylosError> {
    let mut iteration = 0;
    let mut total_prompt_tokens = 0;
    let mut total_completion_tokens = 0;
    let mut total_tokens = 0;

    loop {
        // Pour chaque nouveau tour d'inférence de l'agent loop, réinitialiser la chaîne de fallback
        ctx.tried_providers.clear();

        debug!(
            iteration = iteration,
            messages_count = chat_req.messages.len(),
            "Agent loop: starting iteration"
        );

        let (resp, updated_ctx) = orchestrator
            .complete(PylosRequest::ChatCompletion(chat_req.clone()), ctx.clone())
            .await?;
        ctx = updated_ctx;

        match resp {
            PylosResponse::ChatCompletion(mut chat_resp) => {
                let choice = chat_resp.choices.first().cloned();
                let tool_calls = choice.as_ref().and_then(|c| c.message.tool_calls.clone());

                if let Some(calls) = tool_calls {
                    if !calls.is_empty() && config.auto_execute_tools {
                        // Cumuler les tokens
                        if let Some(ref usage) = chat_resp.usage {
                            total_prompt_tokens += usage.prompt_tokens;
                            total_completion_tokens += usage.completion_tokens;
                            total_tokens += usage.total_tokens;
                        }

                        iteration += 1;
                        if iteration > config.max_iterations {
                            warn!(
                                max_iterations = config.max_iterations,
                                "Max agent loop iterations reached; returning current response"
                            );
                            if let Some(usage) = &mut chat_resp.usage {
                                usage.prompt_tokens = total_prompt_tokens;
                                usage.completion_tokens = total_completion_tokens;
                                usage.total_tokens = total_tokens;
                            }
                            return Ok((PylosResponse::ChatCompletion(chat_resp), ctx));
                        }

                        info!(
                            iteration = iteration,
                            tool_count = calls.len(),
                            "Agent loop: evaluating tools requested by model"
                        );

                        let actor = config
                            .actor
                            .as_deref()
                            .or(ctx.virtual_key.as_deref())
                            .unwrap_or("anonymous");

                        // HITL Gate (#252): check if any tool requires human approval
                        let mut pending_approvals = Vec::new();
                        let mut approved_ids: HashMap<String, String> = HashMap::new();

                        if config.hitl_enabled {
                            for call in &calls {
                                let (risk_level, requires_hitl) =
                                    registry.get_tool_risk(&call.function.name).await;
                                if !requires_hitl {
                                    continue;
                                }

                                let args_val = serde_json::from_str::<serde_json::Value>(
                                    &call.function.arguments,
                                )
                                .unwrap_or(serde_json::Value::Null);
                                let args_hash = hash_tool_args(&args_val);
                                let args_summary = summarize_tool_args(&args_val);

                                if let Some(ref token) = config.approval_token {
                                    if let Some(ref repo) = config.section9_repo {
                                        if let Ok(Some(consumed)) = repo
                                            .consume_approval_token(
                                                token,
                                                &call.function.name,
                                                &args_hash,
                                            )
                                            .await
                                        {
                                            approved_ids
                                                .insert(call.id.clone(), consumed.approval_id);
                                            continue;
                                        }
                                    }
                                    emit_mcp_audit_and_span(
                                        config.section9_repo.as_ref(),
                                        actor,
                                        &call.function.name,
                                        &args_hash,
                                        "denied",
                                        None,
                                        config.workflow_id.as_deref(),
                                        config.bolt_id.as_deref(),
                                        risk_level,
                                        0,
                                        "invalid_approval_token",
                                    )
                                    .await;
                                    return Err(PylosError::Unauthorized(format!(
                                        "Invalid, expired, or mismatched approval_token for tool '{}'",
                                        call.function.name
                                    )));
                                }

                                let approval_id = format!("apr-{:016x}", fastrand::u64(..));
                                let now = now_ms();
                                if let Some(ref repo) = config.section9_repo {
                                    let pending = PendingToolApproval {
                                        approval_id: approval_id.clone(),
                                        tool_name: call.function.name.clone(),
                                        risk_level,
                                        args_hash: args_hash.clone(),
                                        args_summary: args_summary.clone(),
                                        actor: actor.to_string(),
                                        workflow_id: config.workflow_id.clone(),
                                        bolt_id: config.bolt_id.clone(),
                                        status: ApprovalStatus::Pending,
                                        approval_token: None,
                                        decided_by: None,
                                        decision_reason: None,
                                        created_at: now,
                                        updated_at: now,
                                        expires_at: now + DEFAULT_APPROVAL_TTL_MS,
                                    };
                                    if let Err(e) = repo.create_tool_approval(&pending).await {
                                        warn!(error = %e, "Failed to persist pending tool approval");
                                    }
                                }

                                emit_mcp_audit_and_span(
                                    config.section9_repo.as_ref(),
                                    actor,
                                    &call.function.name,
                                    &args_hash,
                                    "pending_approval",
                                    Some(&approval_id),
                                    config.workflow_id.as_deref(),
                                    config.bolt_id.as_deref(),
                                    risk_level,
                                    0,
                                    "pending_approval",
                                )
                                .await;

                                pending_approvals.push(PendingApprovalSummary {
                                    approval_id,
                                    tool_name: call.function.name.clone(),
                                    risk_level,
                                    args_hash,
                                    args_summary,
                                });
                            }
                        }

                        if !pending_approvals.is_empty() {
                            if let Some(first_choice) = chat_resp.choices.first_mut() {
                                first_choice.finish_reason = Some("pending_approval".to_string());
                                first_choice.message.content = Some(
                                    serde_json::json!({
                                        "status": "pending_approval",
                                        "pending_approvals": pending_approvals,
                                    })
                                    .to_string(),
                                );
                            }
                            if let Some(usage) = &mut chat_resp.usage {
                                usage.prompt_tokens = total_prompt_tokens;
                                usage.completion_tokens = total_completion_tokens;
                                usage.total_tokens = total_tokens;
                            }
                            return Ok((PylosResponse::ChatCompletion(chat_resp), ctx));
                        }

                        // 1. Ajouter le message de l'assistant (avec les tool_calls) à l'historique
                        let Some(c) = choice else {
                            continue;
                        };
                        chat_req.messages.push(c.message);

                        // 2. Exécuter tous les tool_calls en parallèle (S-MCP-07)
                        let exec_start = Instant::now();
                        let results = execute_tool_calls_parallel(
                            &registry,
                            &calls,
                            config.tool_timeout,
                            allowed_tools,
                            denied_tools,
                        )
                        .await;
                        let exec_latency_ms = exec_start.elapsed().as_millis() as u64;

                        // Emit OTLP span & SQL audit for each executed tool
                        for call in &calls {
                            let (risk_level, _) = registry.get_tool_risk(&call.function.name).await;
                            let args_val =
                                serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                                    .unwrap_or(serde_json::Value::Null);
                            let args_hash = hash_tool_args(&args_val);
                            let approval_id = approved_ids.get(&call.id).map(|s| s.as_str());
                            let decision = if approval_id.is_some() {
                                "approved"
                            } else {
                                "allow"
                            };
                            let tool_status = results
                                .iter()
                                .find(|(id, _, _)| id == &call.id)
                                .map(|(_, _, text)| {
                                    if text.contains("\"error\"") {
                                        "error"
                                    } else {
                                        "ok"
                                    }
                                })
                                .unwrap_or("ok");

                            emit_mcp_audit_and_span(
                                config.section9_repo.as_ref(),
                                actor,
                                &call.function.name,
                                &args_hash,
                                decision,
                                approval_id,
                                config.workflow_id.as_deref(),
                                config.bolt_id.as_deref(),
                                risk_level,
                                exec_latency_ms,
                                tool_status,
                            )
                            .await;
                        }

                        // 3. Injecter les réponses des outils (role = "tool")
                        for (call_id, tool_name, result_text) in results {
                            chat_req.messages.push(ChatCompletionMessage {
                                role: MessageRole::Tool,
                                content: Some(result_text),
                                tool_call_id: Some(call_id),
                                name: Some(tool_name),
                                ..Default::default()
                            });
                        }

                        // Boucler vers le LLM avec le contexte mis à jour
                        continue;
                    }
                }

                // Pas de tool call ou auto_execute_tools désactivé : fin du cycle
                if let Some(usage) = &mut chat_resp.usage {
                    usage.prompt_tokens += total_prompt_tokens;
                    usage.completion_tokens += total_completion_tokens;
                    usage.total_tokens += total_tokens;
                }
                return Ok((PylosResponse::ChatCompletion(chat_resp), ctx));
            }
            other => return Ok((other, ctx)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stream_tool_call_accumulator() {
        let mut acc = StreamToolCallAccumulator::new();
        assert!(acc.is_empty());

        acc.ingest(&StreamToolCallChunk {
            index: 0,
            id: Some("call_abc123".to_string()),
            call_type: Some("function".to_string()),
            function: Some(pylos_core::domain::request::StreamToolCallFunction {
                name: Some("web_fetch".to_string()),
                arguments: Some("{\"url\":".to_string()),
            }),
        });

        acc.ingest(&StreamToolCallChunk {
            index: 0,
            id: None,
            call_type: None,
            function: Some(pylos_core::domain::request::StreamToolCallFunction {
                name: None,
                arguments: Some(" \"https://example.com\"}".to_string()),
            }),
        });

        let calls = acc.to_tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_abc123");
        assert_eq!(calls[0].function.name, "web_fetch");
        assert_eq!(
            calls[0].function.arguments,
            "{\"url\": \"https://example.com\"}"
        );
    }
}
