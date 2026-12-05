use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;
use tracing::{debug, warn};

use pylos_core::domain::logging::estimate_cost;
use pylos_core::domain::provider::ProviderKind;
use pylos_core::domain::repositories::{BudgetRepository, EnvelopeCheckStatus};
use pylos_core::domain::request::{PylosRequest, PylosResponse, RequestContext};
use pylos_core::domain::traits::LlmPlugin;
use pylos_core::error::PylosError;

#[derive(Debug, Clone)]
struct PendingCostEntry {
    vk_id: Option<String>,
    workflow_id: Option<String>,
    bolt_id: Option<String>,
    estimated_cost: f64,
}

pub struct BudgetPlugin {
    repo: Arc<dyn BudgetRepository>,
    /// Coûts en vol indexés par `request_id` (UUID) pour éviter tout écrasement concurrent (#253).
    pending_cost: Arc<Mutex<HashMap<String, PendingCostEntry>>>,
}

impl BudgetPlugin {
    pub fn new(repo: Arc<dyn BudgetRepository>) -> Self {
        Self {
            repo,
            pending_cost: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    async fn pending_count(&self) -> usize {
        self.pending_cost.lock().await.len()
    }
}

fn generate_uuid_v4() -> String {
    let raw = fastrand::u128(..);
    let time_low = (raw >> 96) as u32;
    let time_mid = ((raw >> 80) & 0xffff) as u16;
    let time_hi_and_version = (((raw >> 64) & 0x0fff) as u16) | 0x4000;
    let clock_seq = (((raw >> 48) & 0x3fff) as u16) | 0x8000;
    let node = (raw & 0xffff_ffff_ffff) as u64;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        time_low, time_mid, time_hi_and_version, clock_seq, node
    )
}

/// Estime les tokens d'entrée et de sortie à partir du payload réel (#253).
pub fn estimate_request_tokens(request: &PylosRequest) -> (i32, i32) {
    match request {
        PylosRequest::ChatCompletion(req) => {
            let mut chars: usize = 0;
            for msg in &req.messages {
                if let Some(ref content) = msg.content {
                    chars += content.len();
                }
                if let Some(ref name) = msg.name {
                    chars += name.len();
                }
                if let Some(ref tool_calls) = msg.tool_calls {
                    for tc in tool_calls {
                        chars += tc.function.name.len() + tc.function.arguments.len();
                    }
                }
            }
            if let Some(ref tools) = req.tools {
                for tool in tools {
                    chars += tool.function.name.len();
                    if let Some(ref desc) = tool.function.description {
                        chars += desc.len();
                    }
                    if let Some(ref params) = tool.function.parameters {
                        chars += params.to_string().len();
                    }
                }
            }
            let input_tokens = ((chars / 4).max(1)) as i32;
            let output_tokens = req.max_tokens.unwrap_or(1000).max(0);
            (input_tokens, output_tokens)
        }
        PylosRequest::TextCompletion(req) => {
            let prompt_chars = serde_json::to_string(&req.prompt)
                .map(|s| s.len())
                .unwrap_or(0);
            let input_tokens = ((prompt_chars / 4).max(1)) as i32;
            let output_tokens = req.max_tokens.unwrap_or(1000).max(0);
            (input_tokens, output_tokens)
        }
        PylosRequest::Embedding(req) => {
            let chars: usize = req.input.as_strings().iter().map(|s| s.len()).sum();
            let input_tokens = ((chars / 4).max(1)) as i32;
            (input_tokens, 0)
        }
        PylosRequest::Image(_) => (1000, 0),
    }
}

fn estimate_request_cost(request: &PylosRequest) -> f64 {
    let model = request.model();
    let provider = ProviderKind::guess_from_model(model).to_string();
    let (input_tokens, output_tokens) = estimate_request_tokens(request);
    estimate_cost(&provider, model, input_tokens, output_tokens)
}

fn handle_envelope_status(status: EnvelopeCheckStatus, ctx: &mut RequestContext) {
    if let EnvelopeCheckStatus::SoftCapExceeded {
        scope_type,
        scope_id,
        current_usd,
        soft_limit_usd,
        hard_limit_usd,
    } = status
    {
        warn!(
            scope_type = %scope_type,
            scope_id = %scope_id,
            current_usd = current_usd,
            soft_limit_usd = soft_limit_usd,
            hard_limit_usd = hard_limit_usd,
            "FinOps soft-cap reached"
        );
        ctx.headers.insert(
            "x-aidlc-budget-warning".to_string(),
            format!(
                "soft-cap reached for {} '{}' (${:.4}/${:.2}, hard-cap ${:.2})",
                scope_type, scope_id, current_usd, soft_limit_usd, hard_limit_usd
            ),
        );
    }
}

#[async_trait::async_trait]
impl LlmPlugin for BudgetPlugin {
    fn name(&self) -> &str {
        "budget"
    }

    fn priority(&self) -> i32 {
        -70
    }

    async fn pre_hook(
        &self,
        request: &mut PylosRequest,
        ctx: &mut RequestContext,
    ) -> Result<Option<PylosResponse>, PylosError> {
        let vk_id = ctx.virtual_key.clone();
        let workflow_id = ctx.workflow_id.clone();
        let bolt_id = ctx.bolt_id.clone();

        if vk_id.is_none() && workflow_id.is_none() && bolt_id.is_none() {
            return Ok(None);
        }

        let request_id = ctx.request_id.get_or_insert_with(generate_uuid_v4).clone();

        let estimated = estimate_request_cost(request);

        let (pending_vk, pending_wf, pending_bolt) = {
            let pending = self.pending_cost.lock().await;
            let sum_for = |pred: &dyn Fn(&PendingCostEntry) -> bool| -> f64 {
                pending
                    .values()
                    .filter(|e| pred(e))
                    .map(|e| e.estimated_cost)
                    .sum()
            };
            (
                vk_id
                    .as_ref()
                    .map(|id| sum_for(&|e| e.vk_id.as_ref() == Some(id)))
                    .unwrap_or(0.0),
                workflow_id
                    .as_ref()
                    .map(|id| sum_for(&|e| e.workflow_id.as_ref() == Some(id)))
                    .unwrap_or(0.0),
                bolt_id
                    .as_ref()
                    .map(|id| sum_for(&|e| e.bolt_id.as_ref() == Some(id)))
                    .unwrap_or(0.0),
            )
        };

        if let Some(ref vk) = vk_id {
            self.repo.check_budget(vk, estimated + pending_vk).await?;
        }
        if let Some(ref wf) = workflow_id {
            let status = self
                .repo
                .check_envelope("workflow", wf, estimated + pending_wf)
                .await?;
            handle_envelope_status(status, ctx);
        }
        if let Some(ref bolt) = bolt_id {
            let status = self
                .repo
                .check_envelope("bolt", bolt, estimated + pending_bolt)
                .await?;
            handle_envelope_status(status, ctx);
        }

        let mut pending = self.pending_cost.lock().await;
        pending.insert(
            request_id,
            PendingCostEntry {
                vk_id,
                workflow_id,
                bolt_id,
                estimated_cost: estimated,
            },
        );

        Ok(None)
    }

    async fn post_hook(
        &self,
        _request: &PylosRequest,
        response: &mut PylosResponse,
        ctx: &mut RequestContext,
    ) -> Result<(), PylosError> {
        if let Some(ref request_id) = ctx.request_id {
            let mut pending = self.pending_cost.lock().await;
            pending.remove(request_id);
        }

        let actual_cost = match response {
            PylosResponse::ChatCompletion(r) => r
                .usage
                .as_ref()
                .map(|u| {
                    let provider = ProviderKind::guess_from_model(&r.model).to_string();
                    estimate_cost(&provider, &r.model, u.prompt_tokens, u.completion_tokens)
                })
                .unwrap_or(0.0),
            PylosResponse::TextCompletion(r) => r
                .usage
                .as_ref()
                .map(|u| {
                    let provider = ProviderKind::guess_from_model(&r.model).to_string();
                    estimate_cost(&provider, &r.model, u.prompt_tokens, u.completion_tokens)
                })
                .unwrap_or(0.0),
            PylosResponse::Embedding(r) => {
                let provider = ProviderKind::guess_from_model(&r.model).to_string();
                estimate_cost(&provider, &r.model, r.usage.prompt_tokens, 0)
            }
            _ => 0.0,
        };

        if actual_cost > 0.0 {
            if let Some(ref vk_id) = ctx.virtual_key {
                self.repo.record_usage(vk_id, actual_cost).await;
                debug!(vk_id = %vk_id, cost_usd = actual_cost, "Budget usage recorded");
            }
            if let Some(ref wf_id) = ctx.workflow_id {
                self.repo
                    .record_envelope_usage("workflow", wf_id, actual_cost)
                    .await;
            }
            if let Some(ref bolt_id) = ctx.bolt_id {
                self.repo
                    .record_envelope_usage("bolt", bolt_id, actual_cost)
                    .await;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pylos_core::domain::config::{BudgetConfig, Duration, FinOpsEnvelopeConfig};
    use pylos_core::domain::openai::{
        ChatCompletionChoice, ChatCompletionMessage, ChatCompletionRequest, ChatCompletionResponse,
        MessageRole, Usage,
    };
    use pylos_core::domain::repositories::InMemoryBudgetRepository;

    fn sample_request(content: &str, max_tokens: Option<i32>) -> PylosRequest {
        PylosRequest::ChatCompletion(ChatCompletionRequest {
            model: "gpt-4o".into(),
            messages: vec![ChatCompletionMessage {
                role: MessageRole::User,
                content: Some(content.into()),
                ..Default::default()
            }],
            max_tokens,
            ..Default::default()
        })
    }

    fn sample_response(prompt_tokens: i32, completion_tokens: i32) -> PylosResponse {
        PylosResponse::ChatCompletion(ChatCompletionResponse {
            id: "chatcmpl-1".into(),
            object: "chat.completion".into(),
            created: 0,
            model: "gpt-4o".into(),
            choices: vec![ChatCompletionChoice {
                index: 0,
                message: ChatCompletionMessage {
                    role: MessageRole::Assistant,
                    content: Some("ok".into()),
                    ..Default::default()
                },
                finish_reason: Some("stop".into()),
            }],
            usage: Some(Usage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens + completion_tokens,
                ..Default::default()
            }),
        })
    }

    #[tokio::test]
    async fn test_budget_plugin_with_in_memory_fake() {
        let repo = Arc::new(InMemoryBudgetRepository::new());
        repo.upsert_budget(
            "vk-mem",
            &BudgetConfig {
                id: "b1".into(),
                max_limit: 0.01,
                reset_duration: Duration("1d".into()),
                current_usage: 0.05,
                virtual_key_id: Some("vk-mem".into()),
            },
        )
        .await
        .unwrap();

        let plugin = BudgetPlugin::new(repo);
        let mut req = sample_request("hi", None);
        let mut ctx = RequestContext {
            virtual_key: Some("vk-mem".into()),
            ..Default::default()
        };

        let err = plugin.pre_hook(&mut req, &mut ctx).await.unwrap_err();
        assert!(matches!(err, PylosError::BudgetExceeded(_)));
    }

    #[tokio::test]
    async fn test_concurrent_requests_same_vk_do_not_overwrite_pending_cost() {
        let repo = Arc::new(InMemoryBudgetRepository::new());
        repo.upsert_budget(
            "vk-shared",
            &BudgetConfig {
                id: "b-shared".into(),
                max_limit: 100.0,
                reset_duration: Duration("1d".into()),
                current_usage: 0.0,
                virtual_key_id: Some("vk-shared".into()),
            },
        )
        .await
        .unwrap();

        let plugin = Arc::new(BudgetPlugin::new(repo.clone()));
        let n = 16;
        let mut contexts = Vec::with_capacity(n);

        for i in 0..n {
            let mut req = sample_request(&format!("prompt {}", i), Some(100));
            let mut ctx = RequestContext {
                virtual_key: Some("vk-shared".into()),
                ..Default::default()
            };
            plugin.pre_hook(&mut req, &mut ctx).await.unwrap();
            assert!(ctx.request_id.is_some());
            contexts.push((req, ctx));
        }

        // All 16 in-flight requests must be tracked simultaneously without overwriting each other.
        assert_eq!(plugin.pending_count().await, n);

        for (req, mut ctx) in contexts {
            let mut resp = sample_response(100, 50);
            plugin.post_hook(&req, &mut resp, &mut ctx).await.unwrap();
        }

        assert_eq!(plugin.pending_count().await, 0);
    }

    #[test]
    fn test_estimate_request_tokens_uses_actual_payload() {
        let small = sample_request("hello", Some(64));
        let large = sample_request(&"a".repeat(8000), Some(200));

        let (small_in, small_out) = estimate_request_tokens(&small);
        let (large_in, large_out) = estimate_request_tokens(&large);

        assert!(large_in > small_in * 10);
        assert_eq!(small_out, 64);
        assert_eq!(large_out, 200);
    }

    #[tokio::test]
    async fn test_finops_envelope_soft_cap_warning_and_hard_cap_block() {
        let repo = Arc::new(InMemoryBudgetRepository::new());
        repo.upsert_envelope(&FinOpsEnvelopeConfig {
            id: "env-bolt-1".into(),
            scope_type: "bolt".into(),
            scope_id: "bolt-42".into(),
            soft_limit_usd: Some(0.05),
            hard_limit_usd: 0.10,
            current_usage_usd: 0.055,
        })
        .await
        .unwrap();

        let plugin = BudgetPlugin::new(repo.clone());
        let mut req = sample_request("hi", Some(100));
        let mut ctx = RequestContext {
            bolt_id: Some("bolt-42".into()),
            ..Default::default()
        };

        // Between soft-cap (0.05) and hard-cap (0.10): allowed with warning header
        plugin.pre_hook(&mut req, &mut ctx).await.unwrap();
        assert!(ctx.headers.contains_key("x-aidlc-budget-warning"));

        // Exceed hard-cap
        repo.record_envelope_usage("bolt", "bolt-42", 0.05).await;
        let mut ctx2 = RequestContext {
            bolt_id: Some("bolt-42".into()),
            ..Default::default()
        };
        let err = plugin.pre_hook(&mut req, &mut ctx2).await.unwrap_err();
        assert!(matches!(err, PylosError::BudgetExceeded(_)));
    }
}
