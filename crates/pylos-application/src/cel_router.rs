use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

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

/// Dynamic CEL-like routing engine supporting live rule reload without restart.
#[derive(Clone)]
pub struct CelRouter {
    rules: Arc<RwLock<Vec<CelRoutingRule>>>,
}

impl Default for CelRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl CelRouter {
    pub fn new() -> Self {
        Self {
            rules: Arc::new(RwLock::new(Self::default_rules())),
        }
    }

    pub fn default_rules() -> Vec<CelRoutingRule> {
        vec![
            CelRoutingRule {
                name: "sensitive-to-local-gpu".to_string(),
                expression: "sensitivity_level == 'high' || sensitivity_level == 'critical'"
                    .to_string(),
                target: "local_gpu".to_string(),
                priority: 100,
                enabled: true,
            },
            CelRoutingRule {
                name: "simple-short-to-local-gpu".to_string(),
                expression: "token_count <= 2000 && complexity_score < 0.5".to_string(),
                target: "local_gpu".to_string(),
                priority: 80,
                enabled: true,
            },
            CelRoutingRule {
                name: "complex-nonsensitive-to-cloud".to_string(),
                expression: "sensitivity_level == 'low' && complexity_score >= 0.5".to_string(),
                target: "cloud_filtered".to_string(),
                priority: 50,
                enabled: true,
            },
        ]
    }

    /// Replace routing rules dynamically without restarting Pylos.
    pub async fn reload_rules(&self, mut new_rules: Vec<CelRoutingRule>) {
        new_rules.sort_by_key(|a| std::cmp::Reverse(a.priority));
        let mut guard = self.rules.write().await;
        *guard = new_rules;
        info!(
            "CelRouter: {} routing rules reloaded dynamically",
            guard.len()
        );
    }

    pub async fn list_rules(&self) -> Vec<CelRoutingRule> {
        self.rules.read().await.clone()
    }

    pub async fn route(&self, ctx: &CelRoutingContext) -> CelRoutingDecision {
        let rules = self.rules.read().await;
        let mut sorted = rules.clone();
        sorted.sort_by_key(|a| std::cmp::Reverse(a.priority));

        for rule in sorted {
            if !rule.enabled {
                continue;
            }
            if eval_cel_expr(&rule.expression, ctx) {
                // Fallback if local GPU is overloaded
                if rule.target == "local_gpu" && ctx.gpu_overloaded {
                    let decision = CelRoutingDecision {
                        matched_rule: rule.name.clone(),
                        target: "cloud_filtered".to_string(),
                        reason: format!(
                            "Rule '{}' matched local_gpu, but GPU overloaded -> fallback cloud_filtered with PII guardrails",
                            rule.name
                        ),
                        fallback_applied: true,
                    };
                    info!(
                        agent_id = %ctx.agent_id,
                        rule = %decision.matched_rule,
                        target = %decision.target,
                        "CEL routing decision (fallback)"
                    );
                    return decision;
                }

                let decision = CelRoutingDecision {
                    matched_rule: rule.name.clone(),
                    target: rule.target.clone(),
                    reason: format!("Rule '{}' matched ({})", rule.name, rule.expression),
                    fallback_applied: false,
                };
                info!(
                    agent_id = %ctx.agent_id,
                    rule = %decision.matched_rule,
                    target = %decision.target,
                    "CEL routing decision"
                );
                return decision;
            }
        }

        CelRoutingDecision {
            matched_rule: "default".to_string(),
            target: if ctx.gpu_overloaded {
                "cloud_filtered".to_string()
            } else {
                "local_gpu".to_string()
            },
            reason: "No explicit CEL rule matched; default routing applied".to_string(),
            fallback_applied: ctx.gpu_overloaded,
        }
    }
}

/// Evaluates simple boolean CEL expressions with `||`, `&&`, and comparison clauses.
pub fn eval_cel_expr(expr: &str, ctx: &CelRoutingContext) -> bool {
    for or_part in expr.split("||") {
        let and_ok = or_part
            .split("&&")
            .all(|clause| eval_clause(clause.trim(), ctx));
        if and_ok {
            return true;
        }
    }
    false
}

fn eval_clause(clause: &str, ctx: &CelRoutingContext) -> bool {
    if let Some((lhs, rhs)) = clause.split_once("==") {
        return eval_eq(
            lhs.trim(),
            rhs.trim().trim_matches('\'').trim_matches('"'),
            ctx,
        );
    }
    if let Some((lhs, rhs)) = clause.split_once("!=") {
        return !eval_eq(
            lhs.trim(),
            rhs.trim().trim_matches('\'').trim_matches('"'),
            ctx,
        );
    }
    for (op, cmp_fn) in [
        (">=", (|a: f64, b: f64| a >= b) as fn(f64, f64) -> bool),
        ("<=", |a, b| a <= b),
        (">", |a, b| a > b),
        ("<", |a, b| a < b),
    ] {
        if let Some((lhs, rhs)) = clause.split_once(op) {
            if let (Some(lval), Ok(rval)) = (eval_num(lhs.trim(), ctx), rhs.trim().parse::<f64>()) {
                return cmp_fn(lval, rval);
            }
            return false;
        }
    }
    false
}

fn eval_eq(field: &str, val: &str, ctx: &CelRoutingContext) -> bool {
    match field {
        "sensitivity_level" => ctx.sensitivity_level.eq_ignore_ascii_case(val),
        "agent_id" => ctx.agent_id == val,
        "model_requested" => ctx.model_requested == val,
        "gpu_overloaded" => ctx.gpu_overloaded.to_string() == val,
        _ => false,
    }
}

fn eval_num(field: &str, ctx: &CelRoutingContext) -> Option<f64> {
    match field {
        "token_count" => Some(ctx.token_count as f64),
        "complexity_score" => Some(ctx.complexity_score),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cel_routes_sensitive_to_local_gpu_and_falls_back_when_overloaded() {
        let router = CelRouter::new();
        let ctx = CelRoutingContext {
            sensitivity_level: "high".to_string(),
            token_count: 500,
            complexity_score: 0.3,
            agent_id: "batou".to_string(),
            model_requested: "llama3.1:8b".to_string(),
            gpu_overloaded: false,
        };
        let dec = router.route(&ctx).await;
        assert_eq!(dec.target, "local_gpu");
        assert!(!dec.fallback_applied);

        let overloaded = CelRoutingContext {
            gpu_overloaded: true,
            ..ctx
        };
        let dec2 = router.route(&overloaded).await;
        assert_eq!(dec2.target, "cloud_filtered");
        assert!(dec2.fallback_applied);
    }

    #[tokio::test]
    async fn cel_supports_dynamic_rule_reload() {
        let router = CelRouter::new();
        router
            .reload_rules(vec![CelRoutingRule {
                name: "custom-agent-cloud".to_string(),
                expression: "agent_id == 'togusa'".to_string(),
                target: "cloud_filtered".to_string(),
                priority: 200,
                enabled: true,
            }])
            .await;

        let dec = router
            .route(&CelRoutingContext {
                sensitivity_level: "high".to_string(),
                token_count: 100,
                complexity_score: 0.1,
                agent_id: "togusa".to_string(),
                model_requested: "gpt-4o".to_string(),
                gpu_overloaded: false,
            })
            .await;
        assert_eq!(dec.matched_rule, "custom-agent-cloud");
        assert_eq!(dec.target, "cloud_filtered");
    }
}
