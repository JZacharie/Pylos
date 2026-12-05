use std::path::Path;

use async_trait::async_trait;
use tracing::info;

use super::db_pool::{DbPool, DbRow, DbValue};
use pylos_core::domain::logging::now_ms;
use pylos_core::domain::section9::{
    AgentKeyAllocation, CelRoutingRule, GpuPilotingPolicy, Section9Repository,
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
}
