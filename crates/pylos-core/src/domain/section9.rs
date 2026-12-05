use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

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

/// Port de persistance pour le Control Plane Section 9 (règles CEL, clés agents, politique GPU).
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
}

/// Fake in-memory pour les tests unitaires sans base de données.
#[derive(Default, Clone)]
pub struct InMemorySection9Repository {
    cel_rules: Arc<RwLock<Vec<CelRoutingRule>>>,
    agent_keys: Arc<RwLock<HashMap<String, AgentKeyAllocation>>>,
    gpu_policy: Arc<RwLock<Option<GpuPilotingPolicy>>>,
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
}
