use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::domain::logging::now_ms;
use crate::domain::mcp_server::ToolRiskLevel;
use crate::error::PylosError;

/// Context variables available to CEL routing rules (Wave 3 — Issue #238).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CelRoutingContext {
    pub sensitivity_level: String,
    pub token_count: u64,
    pub complexity_score: f64,
    pub agent_id: String,
    pub model_requested: String,
    pub gpu_overloaded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CelRoutingRule {
    pub name: String,
    pub expression: String,
    pub target: String,
    pub priority: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CelRoutingDecision {
    pub matched_rule: String,
    pub target: String,
    pub reason: String,
    pub fallback_applied: bool,
}

/// Persistent ledger of provisioned Section 9 agent Virtual Keys & token budgets (#236, #251).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentKeyAllocation {
    pub agent_id: String,
    #[serde(default)]
    pub virtual_key_id: String,
    pub virtual_key: String,
    pub sensitivity_level: String,
    pub monthly_token_budget: u64,
    pub tokens_used: u64,
    pub allowed_models: Vec<String>,
}

/// 2-GPU local model piloting policy (#244, #251).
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

/// Status of an HITL tool approval request (#252).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Consumed,
    Expired,
}

impl ApprovalStatus {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "approved" => Self::Approved,
            "rejected" => Self::Rejected,
            "consumed" => Self::Consumed,
            "expired" => Self::Expired,
            _ => Self::Pending,
        }
    }
}

impl std::fmt::Display for ApprovalStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Approved => write!(f, "approved"),
            Self::Rejected => write!(f, "rejected"),
            Self::Consumed => write!(f, "consumed"),
            Self::Expired => write!(f, "expired"),
        }
    }
}

/// Persistent HITL approval record for `mutate` / `destructive` MCP tools (#252).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingToolApproval {
    pub approval_id: String,
    pub tool_name: String,
    pub risk_level: ToolRiskLevel,
    pub args_hash: String,
    pub args_summary: String,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bolt_id: Option<String>,
    pub status: ApprovalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
}

/// Immutable SQL audit trail entry for MCP tool calls, proxy requests, and Section 9 mutations (#252).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpAuditEntry {
    pub id: String,
    pub actor: String,
    pub tool_name: String,
    pub args_hash: String,
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bolt_id: Option<String>,
    pub latency_ms: u64,
    pub status: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct McpAuditFilter {
    pub tool_name: Option<String>,
    pub actor: Option<String>,
    pub workflow_id: Option<String>,
    pub limit: Option<usize>,
}

/// Port de persistance pour le Control Plane Section 9 (règles CEL, clés agents, politique GPU, HITL, audit).
#[async_trait]
pub trait Section9Repository: Send + Sync {
    async fn list_cel_rules(&self) -> Result<Vec<CelRoutingRule>, PylosError>;
    async fn replace_cel_rules(&self, rules: &[CelRoutingRule]) -> Result<(), PylosError>;
    async fn upsert_agent_key(&self, alloc: &AgentKeyAllocation) -> Result<(), PylosError>;
    async fn get_agent_key(&self, agent_id: &str)
        -> Result<Option<AgentKeyAllocation>, PylosError>;
    async fn get_agent_key_by_vk_id(
        &self,
        vk_id: &str,
    ) -> Result<Option<AgentKeyAllocation>, PylosError>;
    async fn increment_agent_tokens(&self, vk_id: &str, tokens: u64) -> Result<(), PylosError>;
    async fn get_gpu_policy(&self) -> Result<Option<GpuPilotingPolicy>, PylosError>;
    async fn save_gpu_policy(&self, policy: &GpuPilotingPolicy) -> Result<(), PylosError>;

    // HITL Approvals (#252)
    async fn create_tool_approval(&self, approval: &PendingToolApproval) -> Result<(), PylosError>;
    async fn get_tool_approval(
        &self,
        approval_id: &str,
    ) -> Result<Option<PendingToolApproval>, PylosError>;
    async fn list_tool_approvals(
        &self,
        status: Option<ApprovalStatus>,
    ) -> Result<Vec<PendingToolApproval>, PylosError>;
    async fn approve_tool_call(
        &self,
        approval_id: &str,
        approval_token: &str,
        decided_by: Option<&str>,
        reason: Option<&str>,
    ) -> Result<PendingToolApproval, PylosError>;
    async fn reject_tool_call(
        &self,
        approval_id: &str,
        decided_by: Option<&str>,
        reason: Option<&str>,
    ) -> Result<PendingToolApproval, PylosError>;
    async fn consume_approval_token(
        &self,
        approval_token: &str,
        tool_name: &str,
        args_hash: &str,
    ) -> Result<Option<PendingToolApproval>, PylosError>;

    // Immutable MCP Audit Trail (#252)
    async fn append_mcp_audit(&self, entry: &McpAuditEntry) -> Result<(), PylosError>;
    async fn list_mcp_audit(
        &self,
        filter: &McpAuditFilter,
    ) -> Result<Vec<McpAuditEntry>, PylosError>;
}

/// Fake in-memory pour les tests unitaires sans base de données.
#[derive(Default, Clone)]
pub struct InMemorySection9Repository {
    cel_rules: Arc<RwLock<Vec<CelRoutingRule>>>,
    agent_keys: Arc<RwLock<HashMap<String, AgentKeyAllocation>>>,
    gpu_policy: Arc<RwLock<Option<GpuPilotingPolicy>>>,
    approvals: Arc<RwLock<HashMap<String, PendingToolApproval>>>,
    audit_logs: Arc<RwLock<Vec<McpAuditEntry>>>,
}

impl InMemorySection9Repository {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Section9Repository for InMemorySection9Repository {
    async fn list_cel_rules(&self) -> Result<Vec<CelRoutingRule>, PylosError> {
        let mut rules = self.cel_rules.read().await.clone();
        rules.sort_by_key(|r| std::cmp::Reverse(r.priority));
        Ok(rules)
    }

    async fn replace_cel_rules(&self, rules: &[CelRoutingRule]) -> Result<(), PylosError> {
        let mut guard = self.cel_rules.write().await;
        *guard = rules.to_vec();
        guard.sort_by_key(|r| std::cmp::Reverse(r.priority));
        Ok(())
    }

    async fn upsert_agent_key(&self, alloc: &AgentKeyAllocation) -> Result<(), PylosError> {
        self.agent_keys
            .write()
            .await
            .insert(alloc.agent_id.clone(), alloc.clone());
        Ok(())
    }

    async fn get_agent_key(
        &self,
        agent_id: &str,
    ) -> Result<Option<AgentKeyAllocation>, PylosError> {
        Ok(self.agent_keys.read().await.get(agent_id).cloned())
    }

    async fn get_agent_key_by_vk_id(
        &self,
        vk_id: &str,
    ) -> Result<Option<AgentKeyAllocation>, PylosError> {
        Ok(self
            .agent_keys
            .read()
            .await
            .values()
            .find(|a| a.virtual_key_id == vk_id)
            .cloned())
    }

    async fn increment_agent_tokens(&self, vk_id: &str, tokens: u64) -> Result<(), PylosError> {
        let mut guard = self.agent_keys.write().await;
        for alloc in guard.values_mut() {
            if alloc.virtual_key_id == vk_id {
                alloc.tokens_used = alloc.tokens_used.saturating_add(tokens);
            }
        }
        Ok(())
    }

    async fn get_gpu_policy(&self) -> Result<Option<GpuPilotingPolicy>, PylosError> {
        Ok(self.gpu_policy.read().await.clone())
    }

    async fn save_gpu_policy(&self, policy: &GpuPilotingPolicy) -> Result<(), PylosError> {
        *self.gpu_policy.write().await = Some(policy.clone());
        Ok(())
    }

    async fn create_tool_approval(&self, approval: &PendingToolApproval) -> Result<(), PylosError> {
        self.approvals
            .write()
            .await
            .insert(approval.approval_id.clone(), approval.clone());
        Ok(())
    }

    async fn get_tool_approval(
        &self,
        approval_id: &str,
    ) -> Result<Option<PendingToolApproval>, PylosError> {
        Ok(self.approvals.read().await.get(approval_id).cloned())
    }

    async fn list_tool_approvals(
        &self,
        status: Option<ApprovalStatus>,
    ) -> Result<Vec<PendingToolApproval>, PylosError> {
        let mut items: Vec<_> = self
            .approvals
            .read()
            .await
            .values()
            .filter(|a| status.is_none_or(|s| a.status == s))
            .cloned()
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(items)
    }

    async fn approve_tool_call(
        &self,
        approval_id: &str,
        approval_token: &str,
        decided_by: Option<&str>,
        reason: Option<&str>,
    ) -> Result<PendingToolApproval, PylosError> {
        let mut guard = self.approvals.write().await;
        let entry = guard
            .get_mut(approval_id)
            .ok_or_else(|| PylosError::NotFound(format!("Approval '{approval_id}' not found")))?;
        if entry.status != ApprovalStatus::Pending {
            return Err(PylosError::InvalidRequest(format!(
                "Approval '{approval_id}' is already in status '{}'",
                entry.status
            )));
        }
        entry.status = ApprovalStatus::Approved;
        entry.approval_token = Some(approval_token.to_string());
        entry.decided_by = decided_by.map(|s| s.to_string());
        entry.decision_reason = reason.map(|s| s.to_string());
        entry.updated_at = now_ms();
        Ok(entry.clone())
    }

    async fn reject_tool_call(
        &self,
        approval_id: &str,
        decided_by: Option<&str>,
        reason: Option<&str>,
    ) -> Result<PendingToolApproval, PylosError> {
        let mut guard = self.approvals.write().await;
        let entry = guard
            .get_mut(approval_id)
            .ok_or_else(|| PylosError::NotFound(format!("Approval '{approval_id}' not found")))?;
        if entry.status != ApprovalStatus::Pending {
            return Err(PylosError::InvalidRequest(format!(
                "Approval '{approval_id}' is already in status '{}'",
                entry.status
            )));
        }
        entry.status = ApprovalStatus::Rejected;
        entry.decided_by = decided_by.map(|s| s.to_string());
        entry.decision_reason = reason.map(|s| s.to_string());
        entry.updated_at = now_ms();
        Ok(entry.clone())
    }

    async fn consume_approval_token(
        &self,
        approval_token: &str,
        tool_name: &str,
        args_hash: &str,
    ) -> Result<Option<PendingToolApproval>, PylosError> {
        let mut guard = self.approvals.write().await;
        let now = now_ms();
        for entry in guard.values_mut() {
            if entry.approval_token.as_deref() == Some(approval_token)
                && entry.status == ApprovalStatus::Approved
                && entry.tool_name == tool_name
                && entry.args_hash == args_hash
                && entry.expires_at > now
            {
                entry.status = ApprovalStatus::Consumed;
                entry.updated_at = now;
                return Ok(Some(entry.clone()));
            }
        }
        Ok(None)
    }

    async fn append_mcp_audit(&self, entry: &McpAuditEntry) -> Result<(), PylosError> {
        self.audit_logs.write().await.push(entry.clone());
        Ok(())
    }

    async fn list_mcp_audit(
        &self,
        filter: &McpAuditFilter,
    ) -> Result<Vec<McpAuditEntry>, PylosError> {
        let mut items: Vec<_> = self
            .audit_logs
            .read()
            .await
            .iter()
            .filter(|e| {
                filter.tool_name.as_ref().is_none_or(|t| &e.tool_name == t)
                    && filter.actor.as_ref().is_none_or(|a| &e.actor == a)
                    && filter
                        .workflow_id
                        .as_ref()
                        .is_none_or(|w| e.workflow_id.as_ref() == Some(w))
            })
            .cloned()
            .collect();
        items.sort_by_key(|e| std::cmp::Reverse(e.created_at));
        if let Some(limit) = filter.limit {
            items.truncate(limit);
        }
        Ok(items)
    }
}
