use std::path::Path;

use async_trait::async_trait;
use tracing::info;

use super::db_pool::{DbPool, DbRow, DbValue};
use pylos_core::domain::logging::now_ms;
use pylos_core::domain::mcp_server::ToolRiskLevel;
use pylos_core::domain::section9::{
    AgentKeyAllocation, ApprovalStatus, CelRoutingRule, GpuPilotingPolicy, McpAuditEntry,
    McpAuditFilter, PendingToolApproval, Section9Repository,
};
use pylos_core::error::PylosError;
use pylos_core::{key_decrypt, key_encrypt};

const DEFAULT_POLICY_ID: &str = "default";

#[derive(Clone)]
pub struct Section9Store {
    pool: DbPool,
}

impl Section9Store {
    pub async fn in_memory() -> Result<Self, sqlx::Error> {
        let pool = DbPool::in_memory(2).await?;
        pool.execute(
            r#"
            CREATE TABLE IF NOT EXISTS cel_rules (
                name        TEXT PRIMARY KEY,
                expression  TEXT NOT NULL,
                target      TEXT NOT NULL,
                priority    INTEGER NOT NULL,
                enabled     INTEGER NOT NULL DEFAULT 1,
                updated_at  INTEGER NOT NULL
            )
            "#,
            vec![],
        )
        .await?;
        pool.execute(
            r#"
            CREATE TABLE IF NOT EXISTS agent_key_allocations (
                agent_id             TEXT PRIMARY KEY,
                virtual_key_id       TEXT NOT NULL,
                virtual_key          TEXT NOT NULL,
                sensitivity_level    TEXT NOT NULL,
                monthly_token_budget INTEGER NOT NULL,
                tokens_used          INTEGER NOT NULL DEFAULT 0,
                allowed_models       TEXT NOT NULL DEFAULT '[]',
                updated_at           INTEGER NOT NULL
            )
            "#,
            vec![],
        )
        .await?;
        pool.execute(
            r#"
            CREATE TABLE IF NOT EXISTS gpu_model_policy (
                id                        TEXT PRIMARY KEY,
                min_free_vram_gb          REAL NOT NULL,
                max_cloud_escalation_rate REAL NOT NULL,
                max_local_latency_ms      INTEGER NOT NULL,
                candidate_upgrade_model   TEXT NOT NULL,
                fallback_compact_model    TEXT NOT NULL,
                auto_gitops_pr            INTEGER NOT NULL DEFAULT 1,
                updated_at                INTEGER NOT NULL
            )
            "#,
            vec![],
        )
        .await?;
        pool.execute(
            r#"
            CREATE TABLE IF NOT EXISTS mcp_tool_approvals (
                approval_id      TEXT PRIMARY KEY,
                tool_name        TEXT NOT NULL,
                risk_level       TEXT NOT NULL,
                args_hash        TEXT NOT NULL,
                args_summary     TEXT NOT NULL,
                actor            TEXT NOT NULL,
                workflow_id      TEXT,
                bolt_id          TEXT,
                status           TEXT NOT NULL,
                approval_token   TEXT,
                decided_by       TEXT,
                decision_reason  TEXT,
                created_at       INTEGER NOT NULL,
                updated_at       INTEGER NOT NULL,
                expires_at       INTEGER NOT NULL
            )
            "#,
            vec![],
        )
        .await?;
        pool.execute(
            r#"
            CREATE TABLE IF NOT EXISTS mcp_audit_logs (
                id           TEXT PRIMARY KEY,
                actor        TEXT NOT NULL,
                tool_name    TEXT NOT NULL,
                args_hash    TEXT NOT NULL,
                decision     TEXT NOT NULL,
                approval_id  TEXT,
                workflow_id  TEXT,
                bolt_id      TEXT,
                latency_ms   INTEGER NOT NULL,
                status       TEXT NOT NULL,
                created_at   INTEGER NOT NULL
            )
            "#,
            vec![],
        )
        .await?;
        Ok(Self { pool })
    }

    pub async fn open(db_path: &Path) -> Result<Self, sqlx::Error> {
        let pool = DbPool::open_sqlite(db_path, "section9_store", 2).await?;
        let store = Self { pool };
        store.pool.run_migrations().await?;
        info!(path = %db_path.display(), "Section 9 control plane store opened (SQLite)");
        Ok(store)
    }

    pub async fn open_postgres(database_url: &str) -> Result<Self, sqlx::Error> {
        let pool = DbPool::open_postgres(database_url, "section9_store").await?;
        let store = Self { pool };
        store.pool.run_migrations().await?;
        info!("Section 9 control plane store opened (PostgreSQL)");
        Ok(store)
    }

    pub async fn from_pool(pool: DbPool) -> Result<Self, sqlx::Error> {
        let store = Self { pool };
        store.pool.run_migrations().await?;
        Ok(store)
    }
}

fn row_to_cel_rule(row: &DbRow) -> CelRoutingRule {
    CelRoutingRule {
        name: row.get_str("name"),
        expression: row.get_str("expression"),
        target: row.get_str("target"),
        priority: row.get_i64("priority") as i32,
        enabled: row.get_bool("enabled"),
    }
}

fn row_to_agent_key(row: &DbRow) -> AgentKeyAllocation {
    let raw_vk = row.get_str("virtual_key");
    let virtual_key = key_decrypt(&raw_vk).unwrap_or(raw_vk);
    let allowed_models: Vec<String> = row
        .get_opt_str("allowed_models")
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    AgentKeyAllocation {
        agent_id: row.get_str("agent_id"),
        virtual_key_id: row.get_str("virtual_key_id"),
        virtual_key,
        sensitivity_level: row.get_str("sensitivity_level"),
        monthly_token_budget: row.get_i64("monthly_token_budget").max(0) as u64,
        tokens_used: row.get_i64("tokens_used").max(0) as u64,
        allowed_models,
    }
}

fn row_to_gpu_policy(row: &DbRow) -> GpuPilotingPolicy {
    GpuPilotingPolicy {
        min_free_vram_gb: row.get_f64("min_free_vram_gb"),
        max_cloud_escalation_rate: row.get_f64("max_cloud_escalation_rate"),
        max_local_latency_ms: row.get_i64("max_local_latency_ms").max(0) as u64,
        candidate_upgrade_model: row.get_str("candidate_upgrade_model"),
        fallback_compact_model: row.get_str("fallback_compact_model"),
        auto_gitops_pr: row.get_bool("auto_gitops_pr"),
    }
}

fn row_to_tool_approval(row: &DbRow) -> PendingToolApproval {
    let risk_level =
        ToolRiskLevel::parse(&row.get_str("risk_level")).unwrap_or(ToolRiskLevel::Mutate);
    PendingToolApproval {
        approval_id: row.get_str("approval_id"),
        tool_name: row.get_str("tool_name"),
        risk_level,
        args_hash: row.get_str("args_hash"),
        args_summary: row.get_str("args_summary"),
        actor: row.get_str("actor"),
        workflow_id: row.get_opt_str("workflow_id"),
        bolt_id: row.get_opt_str("bolt_id"),
        status: ApprovalStatus::parse(&row.get_str("status")),
        approval_token: row.get_opt_str("approval_token"),
        decided_by: row.get_opt_str("decided_by"),
        decision_reason: row.get_opt_str("decision_reason"),
        created_at: row.get_i64("created_at"),
        updated_at: row.get_i64("updated_at"),
        expires_at: row.get_i64("expires_at"),
    }
}

fn row_to_mcp_audit(row: &DbRow) -> McpAuditEntry {
    McpAuditEntry {
        id: row.get_str("id"),
        actor: row.get_str("actor"),
        tool_name: row.get_str("tool_name"),
        args_hash: row.get_str("args_hash"),
        decision: row.get_str("decision"),
        approval_id: row.get_opt_str("approval_id"),
        workflow_id: row.get_opt_str("workflow_id"),
        bolt_id: row.get_opt_str("bolt_id"),
        latency_ms: row.get_i64("latency_ms").max(0) as u64,
        status: row.get_str("status"),
        created_at: row.get_i64("created_at"),
    }
}

#[async_trait]
impl Section9Repository for Section9Store {
    async fn list_cel_rules(&self) -> Result<Vec<CelRoutingRule>, PylosError> {
        let rows = self
            .pool
            .fetch_all(
                "SELECT name, expression, target, priority, enabled FROM cel_rules ORDER BY priority DESC, name ASC",
                vec![],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to list CEL rules: {e}")))?;
        Ok(rows.iter().map(row_to_cel_rule).collect())
    }

    async fn replace_cel_rules(&self, rules: &[CelRoutingRule]) -> Result<(), PylosError> {
        let ts = now_ms();
        self.pool
            .execute("DELETE FROM cel_rules", vec![])
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to clear CEL rules: {e}")))?;

        for rule in rules {
            self.pool
                .execute(
                    "INSERT INTO cel_rules (name, expression, target, priority, enabled, updated_at) \
                     VALUES ($1, $2, $3, $4, $5, $6) \
                     ON CONFLICT(name) DO UPDATE SET \
                       expression = excluded.expression, \
                       target = excluded.target, \
                       priority = excluded.priority, \
                       enabled = excluded.enabled, \
                       updated_at = excluded.updated_at",
                    vec![
                        DbValue::Text(rule.name.clone()),
                        DbValue::Text(rule.expression.clone()),
                        DbValue::Text(rule.target.clone()),
                        DbValue::I64(i64::from(rule.priority)),
                        DbValue::Bool(rule.enabled),
                        DbValue::I64(ts),
                    ],
                )
                .await
                .map_err(|e| PylosError::Internal(format!("Failed to insert CEL rule: {e}")))?;
        }
        Ok(())
    }

    async fn upsert_agent_key(&self, alloc: &AgentKeyAllocation) -> Result<(), PylosError> {
        let ts = now_ms();
        let encrypted_vk = key_encrypt(&alloc.virtual_key)
            .map_err(|e| PylosError::Internal(format!("Failed to encrypt virtual key: {e}")))?;
        let allowed_models_json =
            serde_json::to_string(&alloc.allowed_models).unwrap_or_else(|_| "[]".to_string());

        self.pool
            .execute(
                "INSERT INTO agent_key_allocations \
                 (agent_id, virtual_key_id, virtual_key, sensitivity_level, monthly_token_budget, tokens_used, allowed_models, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
                 ON CONFLICT(agent_id) DO UPDATE SET \
                   virtual_key_id = excluded.virtual_key_id, \
                   virtual_key = excluded.virtual_key, \
                   sensitivity_level = excluded.sensitivity_level, \
                   monthly_token_budget = excluded.monthly_token_budget, \
                   tokens_used = excluded.tokens_used, \
                   allowed_models = excluded.allowed_models, \
                   updated_at = excluded.updated_at",
                vec![
                    DbValue::Text(alloc.agent_id.clone()),
                    DbValue::Text(alloc.virtual_key_id.clone()),
                    DbValue::Text(encrypted_vk),
                    DbValue::Text(alloc.sensitivity_level.clone()),
                    DbValue::I64(alloc.monthly_token_budget.min(i64::MAX as u64) as i64),
                    DbValue::I64(alloc.tokens_used.min(i64::MAX as u64) as i64),
                    DbValue::Text(allowed_models_json),
                    DbValue::I64(ts),
                ],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to upsert agent key: {e}")))?;
        Ok(())
    }

    async fn get_agent_key(
        &self,
        agent_id: &str,
    ) -> Result<Option<AgentKeyAllocation>, PylosError> {
        let row = self
            .pool
            .fetch_optional(
                "SELECT * FROM agent_key_allocations WHERE agent_id = $1",
                vec![DbValue::Text(agent_id.to_string())],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to get agent key: {e}")))?;
        Ok(row.as_ref().map(row_to_agent_key))
    }

    async fn get_agent_key_by_vk_id(
        &self,
        vk_id: &str,
    ) -> Result<Option<AgentKeyAllocation>, PylosError> {
        let row = self
            .pool
            .fetch_optional(
                "SELECT * FROM agent_key_allocations WHERE virtual_key_id = $1",
                vec![DbValue::Text(vk_id.to_string())],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to get agent key by vk_id: {e}")))?;
        Ok(row.as_ref().map(row_to_agent_key))
    }

    async fn increment_agent_tokens(&self, vk_id: &str, tokens: u64) -> Result<(), PylosError> {
        if tokens == 0 {
            return Ok(());
        }
        let ts = now_ms();
        self.pool
            .execute(
                "UPDATE agent_key_allocations \
                 SET tokens_used = tokens_used + $1, updated_at = $2 \
                 WHERE virtual_key_id = $3",
                vec![
                    DbValue::I64(tokens.min(i64::MAX as u64) as i64),
                    DbValue::I64(ts),
                    DbValue::Text(vk_id.to_string()),
                ],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to increment agent tokens: {e}")))?;
        Ok(())
    }

    async fn get_gpu_policy(&self) -> Result<Option<GpuPilotingPolicy>, PylosError> {
        let row = self
            .pool
            .fetch_optional(
                "SELECT * FROM gpu_model_policy WHERE id = $1",
                vec![DbValue::Text(DEFAULT_POLICY_ID.to_string())],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to get GPU policy: {e}")))?;
        Ok(row.as_ref().map(row_to_gpu_policy))
    }

    async fn save_gpu_policy(&self, policy: &GpuPilotingPolicy) -> Result<(), PylosError> {
        let ts = now_ms();
        self.pool
            .execute(
                "INSERT INTO gpu_model_policy \
                 (id, min_free_vram_gb, max_cloud_escalation_rate, max_local_latency_ms, candidate_upgrade_model, fallback_compact_model, auto_gitops_pr, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
                 ON CONFLICT(id) DO UPDATE SET \
                   min_free_vram_gb = excluded.min_free_vram_gb, \
                   max_cloud_escalation_rate = excluded.max_cloud_escalation_rate, \
                   max_local_latency_ms = excluded.max_local_latency_ms, \
                   candidate_upgrade_model = excluded.candidate_upgrade_model, \
                   fallback_compact_model = excluded.fallback_compact_model, \
                   auto_gitops_pr = excluded.auto_gitops_pr, \
                   updated_at = excluded.updated_at",
                vec![
                    DbValue::Text(DEFAULT_POLICY_ID.to_string()),
                    DbValue::F64(policy.min_free_vram_gb),
                    DbValue::F64(policy.max_cloud_escalation_rate),
                    DbValue::I64(policy.max_local_latency_ms.min(i64::MAX as u64) as i64),
                    DbValue::Text(policy.candidate_upgrade_model.clone()),
                    DbValue::Text(policy.fallback_compact_model.clone()),
                    DbValue::Bool(policy.auto_gitops_pr),
                    DbValue::I64(ts),
                ],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to save GPU policy: {e}")))?;
        Ok(())
    }

    async fn create_tool_approval(&self, approval: &PendingToolApproval) -> Result<(), PylosError> {
        self.pool
            .execute(
                "INSERT INTO mcp_tool_approvals \
                 (approval_id, tool_name, risk_level, args_hash, args_summary, actor, workflow_id, bolt_id, status, approval_token, decided_by, decision_reason, created_at, updated_at, expires_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
                vec![
                    DbValue::Text(approval.approval_id.clone()),
                    DbValue::Text(approval.tool_name.clone()),
                    DbValue::Text(approval.risk_level.to_string()),
                    DbValue::Text(approval.args_hash.clone()),
                    DbValue::Text(approval.args_summary.clone()),
                    DbValue::Text(approval.actor.clone()),
                    DbValue::OptText(approval.workflow_id.clone()),
                    DbValue::OptText(approval.bolt_id.clone()),
                    DbValue::Text(approval.status.to_string()),
                    DbValue::OptText(approval.approval_token.clone()),
                    DbValue::OptText(approval.decided_by.clone()),
                    DbValue::OptText(approval.decision_reason.clone()),
                    DbValue::I64(approval.created_at),
                    DbValue::I64(approval.updated_at),
                    DbValue::I64(approval.expires_at),
                ],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to create tool approval: {e}")))?;
        Ok(())
    }

    async fn get_tool_approval(
        &self,
        approval_id: &str,
    ) -> Result<Option<PendingToolApproval>, PylosError> {
        let row = self
            .pool
            .fetch_optional(
                "SELECT * FROM mcp_tool_approvals WHERE approval_id = $1",
                vec![DbValue::Text(approval_id.to_string())],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to get tool approval: {e}")))?;
        Ok(row.as_ref().map(row_to_tool_approval))
    }

    async fn list_tool_approvals(
        &self,
        status: Option<ApprovalStatus>,
    ) -> Result<Vec<PendingToolApproval>, PylosError> {
        let rows = match status {
            Some(s) => {
                self.pool
                    .fetch_all(
                        "SELECT * FROM mcp_tool_approvals WHERE status = $1 ORDER BY created_at DESC LIMIT 100",
                        vec![DbValue::Text(s.to_string())],
                    )
                    .await
            }
            None => {
                self.pool
                    .fetch_all(
                        "SELECT * FROM mcp_tool_approvals ORDER BY created_at DESC LIMIT 100",
                        vec![],
                    )
                    .await
            }
        }
        .map_err(|e| PylosError::Internal(format!("Failed to list tool approvals: {e}")))?;
        Ok(rows.iter().map(row_to_tool_approval).collect())
    }

    async fn approve_tool_call(
        &self,
        approval_id: &str,
        approval_token: &str,
        decided_by: Option<&str>,
        reason: Option<&str>,
    ) -> Result<PendingToolApproval, PylosError> {
        let existing = self
            .get_tool_approval(approval_id)
            .await?
            .ok_or_else(|| PylosError::NotFound(format!("Approval '{approval_id}' not found")))?;
        if existing.status != ApprovalStatus::Pending {
            return Err(PylosError::InvalidRequest(format!(
                "Approval '{approval_id}' is already in status '{}'",
                existing.status
            )));
        }
        let ts = now_ms();
        self.pool
            .execute(
                "UPDATE mcp_tool_approvals \
                 SET status = $1, approval_token = $2, decided_by = $3, decision_reason = $4, updated_at = $5 \
                 WHERE approval_id = $6 AND status = 'pending'",
                vec![
                    DbValue::Text(ApprovalStatus::Approved.to_string()),
                    DbValue::Text(approval_token.to_string()),
                    DbValue::OptText(decided_by.map(|s| s.to_string())),
                    DbValue::OptText(reason.map(|s| s.to_string())),
                    DbValue::I64(ts),
                    DbValue::Text(approval_id.to_string()),
                ],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to approve tool call: {e}")))?;
        self.get_tool_approval(approval_id)
            .await?
            .ok_or_else(|| PylosError::NotFound(format!("Approval '{approval_id}' not found")))
    }

    async fn reject_tool_call(
        &self,
        approval_id: &str,
        decided_by: Option<&str>,
        reason: Option<&str>,
    ) -> Result<PendingToolApproval, PylosError> {
        let existing = self
            .get_tool_approval(approval_id)
            .await?
            .ok_or_else(|| PylosError::NotFound(format!("Approval '{approval_id}' not found")))?;
        if existing.status != ApprovalStatus::Pending {
            return Err(PylosError::InvalidRequest(format!(
                "Approval '{approval_id}' is already in status '{}'",
                existing.status
            )));
        }
        let ts = now_ms();
        self.pool
            .execute(
                "UPDATE mcp_tool_approvals \
                 SET status = $1, decided_by = $2, decision_reason = $3, updated_at = $4 \
                 WHERE approval_id = $5 AND status = 'pending'",
                vec![
                    DbValue::Text(ApprovalStatus::Rejected.to_string()),
                    DbValue::OptText(decided_by.map(|s| s.to_string())),
                    DbValue::OptText(reason.map(|s| s.to_string())),
                    DbValue::I64(ts),
                    DbValue::Text(approval_id.to_string()),
                ],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to reject tool call: {e}")))?;
        self.get_tool_approval(approval_id)
            .await?
            .ok_or_else(|| PylosError::NotFound(format!("Approval '{approval_id}' not found")))
    }

    async fn consume_approval_token(
        &self,
        approval_token: &str,
        tool_name: &str,
        args_hash: &str,
    ) -> Result<Option<PendingToolApproval>, PylosError> {
        let now = now_ms();
        let row = self
            .pool
            .fetch_optional(
                "SELECT * FROM mcp_tool_approvals \
                 WHERE approval_token = $1 AND status = 'approved' AND tool_name = $2 AND args_hash = $3 AND expires_at > $4",
                vec![
                    DbValue::Text(approval_token.to_string()),
                    DbValue::Text(tool_name.to_string()),
                    DbValue::Text(args_hash.to_string()),
                    DbValue::I64(now),
                ],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to verify approval token: {e}")))?;
        let Some(r) = row else {
            return Ok(None);
        };
        let mut approval = row_to_tool_approval(&r);
        let updated = self
            .pool
            .execute(
                "UPDATE mcp_tool_approvals SET status = 'consumed', updated_at = $1 \
                 WHERE approval_id = $2 AND status = 'approved'",
                vec![
                    DbValue::I64(now),
                    DbValue::Text(approval.approval_id.clone()),
                ],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to consume approval token: {e}")))?;
        if updated == 0 {
            return Ok(None);
        }
        approval.status = ApprovalStatus::Consumed;
        approval.updated_at = now;
        Ok(Some(approval))
    }

    async fn append_mcp_audit(&self, entry: &McpAuditEntry) -> Result<(), PylosError> {
        self.pool
            .execute(
                "INSERT INTO mcp_audit_logs \
                 (id, actor, tool_name, args_hash, decision, approval_id, workflow_id, bolt_id, latency_ms, status, created_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                vec![
                    DbValue::Text(entry.id.clone()),
                    DbValue::Text(entry.actor.clone()),
                    DbValue::Text(entry.tool_name.clone()),
                    DbValue::Text(entry.args_hash.clone()),
                    DbValue::Text(entry.decision.clone()),
                    DbValue::OptText(entry.approval_id.clone()),
                    DbValue::OptText(entry.workflow_id.clone()),
                    DbValue::OptText(entry.bolt_id.clone()),
                    DbValue::I64(entry.latency_ms.min(i64::MAX as u64) as i64),
                    DbValue::Text(entry.status.clone()),
                    DbValue::I64(entry.created_at),
                ],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to append MCP audit entry: {e}")))?;
        Ok(())
    }

    async fn list_mcp_audit(
        &self,
        filter: &McpAuditFilter,
    ) -> Result<Vec<McpAuditEntry>, PylosError> {
        let rows = self
            .pool
            .fetch_all(
                "SELECT * FROM mcp_audit_logs ORDER BY created_at DESC LIMIT 200",
                vec![],
            )
            .await
            .map_err(|e| PylosError::Internal(format!("Failed to list MCP audit logs: {e}")))?;
        let mut entries: Vec<_> = rows
            .iter()
            .map(row_to_mcp_audit)
            .filter(|e| {
                filter.tool_name.as_ref().is_none_or(|t| &e.tool_name == t)
                    && filter.actor.as_ref().is_none_or(|a| &e.actor == a)
                    && filter
                        .workflow_id
                        .as_ref()
                        .is_none_or(|w| e.workflow_id.as_ref() == Some(w))
            })
            .collect();
        if let Some(limit) = filter.limit {
            entries.truncate(limit);
        }
        Ok(entries)
    }
}
