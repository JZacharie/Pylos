use std::sync::Arc;

use tracing::debug;

use crate::cel_router::CelRouter;
use pylos_core::domain::repositories::VirtualKeyRepository;
use pylos_core::domain::request::{PylosRequest, PylosResponse, RequestContext};
use pylos_core::domain::section9::{CelRoutingContext, Section9Repository};
use pylos_core::domain::traits::LlmPlugin;
use pylos_core::error::PylosError;

/// Plugin de gouvernance Section 9 (#251) :
/// - Vérifie le quota mensuel de tokens et les modèles autorisés pour les clés agents
/// - Évalue les règles de routage CEL (Zero-Exfiltration) et injecte `x-pylos-cel-target`
/// - Incrémente `tokens_used` après chaque inférence réussie
pub struct Section9GovernancePlugin {
    cel_router: Arc<CelRouter>,
    repo: Arc<dyn Section9Repository>,
    vk_repo: Option<Arc<dyn VirtualKeyRepository>>,
}

impl Section9GovernancePlugin {
    pub fn new(cel_router: Arc<CelRouter>, repo: Arc<dyn Section9Repository>) -> Self {
        Self {
            cel_router,
            repo,
            vk_repo: None,
        }
    }

    pub fn with_vk_repo(mut self, vk_repo: Arc<dyn VirtualKeyRepository>) -> Self {
        self.vk_repo = Some(vk_repo);
        self
    }
}

fn estimate_prompt_tokens(request: &PylosRequest) -> u64 {
    match request {
        PylosRequest::ChatCompletion(req) => {
            let chars: usize = req
                .messages
                .iter()
                .map(|m| m.content.as_deref().map(str::len).unwrap_or(0))
                .sum();
            ((chars / 4).max(1)) as u64
        }
        _ => 1,
    }
}

#[async_trait::async_trait]
impl LlmPlugin for Section9GovernancePlugin {
    fn name(&self) -> &str {
        "section9_governance"
    }

    fn priority(&self) -> i32 {
        -65
    }

    async fn pre_hook(
        &self,
        request: &mut PylosRequest,
        ctx: &mut RequestContext,
    ) -> Result<Option<PylosResponse>, PylosError> {
        let mut alloc_sensitivity: Option<String> = None;
        let mut alloc_agent_id: Option<String> = None;

        if let Some(ref vk_id) = ctx.virtual_key {
            if let Some(alloc) = self.repo.get_agent_key_by_vk_id(vk_id).await? {
                if alloc.tokens_used >= alloc.monthly_token_budget {
                    return Err(PylosError::BudgetExceeded(format!(
                        "Agent '{}' monthly token budget exceeded ({}/{})",
                        alloc.agent_id, alloc.tokens_used, alloc.monthly_token_budget
                    )));
                }
                let model = request.model();
                if !alloc.allowed_models.is_empty()
                    && !alloc.allowed_models.iter().any(|m| m == "*" || m == model)
                {
                    return Err(PylosError::Unauthorized(format!(
                        "Model '{}' is not allowed for agent '{}'",
                        model, alloc.agent_id
                    )));
                }
                alloc_sensitivity = Some(alloc.sensitivity_level);
                alloc_agent_id = Some(alloc.agent_id);
            }
        }

        let sensitivity_level = ctx
            .headers
            .get("x-pylos-sensitivity")
            .or_else(|| ctx.headers.get("x-sensitivity-level"))
            .cloned()
            .or(alloc_sensitivity)
            .unwrap_or_else(|| "internal".to_string());

        let complexity_score = ctx
            .headers
            .get("x-pylos-complexity")
            .or_else(|| ctx.headers.get("x-complexity-score"))
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(0.5);

        let token_count = ctx
            .headers
            .get("x-pylos-token-count")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or_else(|| estimate_prompt_tokens(request));

        let agent_id = ctx
            .headers
            .get("x-pylos-agent-id")
            .cloned()
            .or(alloc_agent_id)
            .or_else(|| ctx.virtual_key.clone())
            .unwrap_or_else(|| "anonymous".to_string());

        let gpu_overloaded = ctx.headers.get("x-pylos-gpu-overloaded").is_some_and(|v| {
            matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
        });

        let cel_ctx = CelRoutingContext {
            sensitivity_level,
            token_count,
            complexity_score,
            agent_id,
            model_requested: request.model().to_string(),
            gpu_overloaded,
        };

        let decision = self.cel_router.route(&cel_ctx).await;
        debug!(
            matched_rule = %decision.matched_rule,
            target = %decision.target,
            fallback_applied = decision.fallback_applied,
            "Section9 CEL routing evaluated"
        );
        ctx.headers
            .insert("x-pylos-cel-target".to_string(), decision.target);
        ctx.headers
            .insert("x-pylos-cel-rule".to_string(), decision.matched_rule);

        Ok(None)
    }

    async fn post_hook(
        &self,
        _request: &PylosRequest,
        response: &mut PylosResponse,
        ctx: &mut RequestContext,
    ) -> Result<(), PylosError> {
        let Some(ref vk_id) = ctx.virtual_key else {
            return Ok(());
        };

        let tokens = match response {
            PylosResponse::ChatCompletion(resp) => resp
                .usage
                .as_ref()
                .map(|u| {
                    let sum = u.prompt_tokens.saturating_add(u.completion_tokens);
                    u.total_tokens.max(sum) as u64
                })
                .unwrap_or(0),
            PylosResponse::Embedding(resp) => resp.usage.total_tokens as u64,
            _ => 0,
        };

        if tokens > 0 {
            self.repo.increment_agent_tokens(vk_id, tokens).await?;
            debug!(vk_id = %vk_id, tokens, "Agent token usage incremented");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pylos_core::domain::openai::{
        ChatCompletionChoice, ChatCompletionMessage, ChatCompletionRequest, ChatCompletionResponse,
        MessageRole, Usage,
    };
    use pylos_core::domain::section9::{AgentKeyAllocation, InMemorySection9Repository};

    fn make_req(model: &str) -> PylosRequest {
        PylosRequest::ChatCompletion(ChatCompletionRequest {
            model: model.to_string(),
            messages: vec![ChatCompletionMessage {
                role: MessageRole::User,
                content: Some("hello".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    fn make_resp(model: &str, prompt: i32, completion: i32) -> PylosResponse {
        PylosResponse::ChatCompletion(ChatCompletionResponse {
            id: "resp-1".to_string(),
            object: "chat.completion".to_string(),
            created: 0,
            model: model.to_string(),
            choices: vec![ChatCompletionChoice {
                index: 0,
                message: ChatCompletionMessage {
                    role: MessageRole::Assistant,
                    content: Some("ok".to_string()),
                    ..Default::default()
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(Usage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: prompt + completion,
                ..Default::default()
            }),
        })
    }

    #[tokio::test]
    async fn blocks_when_monthly_token_budget_exceeded() {
        let repo = Arc::new(InMemorySection9Repository::new());
        repo.upsert_agent_key(&AgentKeyAllocation {
            agent_id: "batou".to_string(),
            virtual_key_id: "section9-batou".to_string(),
            virtual_key: "sk-pylos-batou".to_string(),
            sensitivity_level: "high".to_string(),
            monthly_token_budget: 100,
            tokens_used: 100,
            allowed_models: vec!["llama3.1:8b".to_string()],
        })
        .await
        .unwrap();

        let plugin = Section9GovernancePlugin::new(Arc::new(CelRouter::new()), repo);
        let mut req = make_req("llama3.1:8b");
        let mut ctx = RequestContext {
            virtual_key: Some("section9-batou".to_string()),
            ..Default::default()
        };

        let err = plugin.pre_hook(&mut req, &mut ctx).await.unwrap_err();
        assert!(matches!(err, PylosError::BudgetExceeded(_)));
    }

    #[tokio::test]
    async fn blocks_disallowed_model_and_increments_tokens() {
        let repo = Arc::new(InMemorySection9Repository::new());
        repo.upsert_agent_key(&AgentKeyAllocation {
            agent_id: "batou".to_string(),
            virtual_key_id: "section9-batou".to_string(),
            virtual_key: "sk-pylos-batou".to_string(),
            sensitivity_level: "high".to_string(),
            monthly_token_budget: 500,
            tokens_used: 0,
            allowed_models: vec!["llama3.1:8b".to_string()],
        })
        .await
        .unwrap();

        let plugin = Section9GovernancePlugin::new(Arc::new(CelRouter::new()), repo.clone());

        let mut bad_req = make_req("gpt-4o");
        let mut ctx = RequestContext {
            virtual_key: Some("section9-batou".to_string()),
            ..Default::default()
        };
        let err = plugin.pre_hook(&mut bad_req, &mut ctx).await.unwrap_err();
        assert!(matches!(err, PylosError::Unauthorized(_)));

        let mut ok_req = make_req("llama3.1:8b");
        let mut ctx2 = RequestContext {
            virtual_key: Some("section9-batou".to_string()),
            ..Default::default()
        };
        assert!(plugin
            .pre_hook(&mut ok_req, &mut ctx2)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            ctx2.headers.get("x-pylos-cel-target").map(String::as_str),
            Some("local_gpu")
        );

        let mut resp = make_resp("llama3.1:8b", 40, 60);
        plugin
            .post_hook(&ok_req, &mut resp, &mut ctx2)
            .await
            .unwrap();

        let updated = repo.get_agent_key("batou").await.unwrap().unwrap();
        assert_eq!(updated.tokens_used, 100);
    }
}
