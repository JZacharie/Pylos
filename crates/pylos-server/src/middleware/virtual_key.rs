use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use pylos_core::domain::virtual_key::VIRTUAL_KEY_PREFIX;

use crate::state::AppState;

/// Horodatage courant en millisecondes (les `expires_at` sont stockes en ms epoch).
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Une Virtual Key est expiree si son `expires_at` (ms epoch) est dans le passe.
///
/// `None`, `Some(0)` et les valeurs negatives sont traites comme "pas d'expiration" :
/// la couche de persistance relit une colonne NULL comme `0`, ce qui ne doit pas
/// invalider toutes les cles existantes.
fn is_expired(expires_at: Option<i64>) -> bool {
    matches!(expires_at, Some(ts) if ts > 0 && now_ms() > ts)
}

fn expired_response() -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": {
                "message": "Virtual key is expired",
                "type": "governance_error",
                "code": 401
            }
        })),
    )
        .into_response()
}

/// Middleware Axum de vérification des Virtual Keys
///
/// Si le header Authorization est présent avec un sk-pylos-* :
///   - Vérifie la clé dans le registre / la base / la config statique
///   - Enrichit le contexte de la requête avec `VirtualKeyInfo`
///
/// Si le header est absent ou n'est pas une clé gouvernée (ni admin) :
///   - Si `server.enforce_auth_on_inference` est `true` (défaut), rejette avec `401 Unauthorized`
///   - Si `server.enforce_auth_on_inference` est `false`, laisse passer (mode non-gouverné explicite)
pub async fn virtual_key_middleware(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    // Extraction du Bearer token depuis Authorization header
    // Token possede : evite de garder un emprunt immuable de `req` pendant qu'on
    // enrichit ses extensions.
    let auth_token = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|value| value.to_string());

    let admin_key_header = req
        .headers()
        .get("x-admin-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // 0. Reconnaissance automatique des administrateurs (sk-pylos-admin, PYLOS_ADMIN_KEY ou JWT admin)
    let is_admin_token = if let Some(ref token) = auth_token {
        if token == "sk-pylos-admin" {
            true
        } else if let Some(expected_hash) = &*state.admin_key_hash.read().await {
            crate::state::verify_admin_secret(token, expected_hash)
        } else {
            false
        }
    } else if let Some(ref key) = admin_key_header {
        if let Some(expected_hash) = &*state.admin_key_hash.read().await {
            crate::state::verify_admin_secret(key, expected_hash)
        } else {
            false
        }
    } else {
        false
    };

    let is_admin_jwt = if !is_admin_token {
        if let Some(ref token) = auth_token {
            if let Ok(claims) = jsonwebtoken::decode::<serde_json::Value>(
                token,
                &jsonwebtoken::DecodingKey::from_secret(state.jwt_secret.as_bytes()),
                &jsonwebtoken::Validation::default(),
            ) {
                let role = claims.claims.get("role").and_then(|r| r.as_str());
                let sub = claims
                    .claims
                    .get("sub")
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                role == Some("admin") || crate::interfaces::http::auth::is_admin_email(sub)
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };

    if is_admin_token || is_admin_jwt {
        let cfg = state.config_store.get().await;
        let static_admin = cfg
            .governance
            .virtual_keys
            .iter()
            .find(|v| v.id == "vk-admin");
        let (vk_id, vk_name, mut provider_configs, allowed_tools, denied_tools) =
            if let Some(vk_cfg) = static_admin {
                (
                    vk_cfg.id.clone(),
                    vk_cfg.name.clone(),
                    vk_cfg.provider_configs.clone(),
                    vk_cfg.allowed_tools.clone(),
                    vk_cfg.denied_tools.clone(),
                )
            } else {
                (
                    "vk-admin".to_string(),
                    "Admin Key".to_string(),
                    vec![pylos_core::domain::config::VkProviderConfig {
                        provider: "*".to_string(),
                        weight: 1.0,
                        allowed_models: vec!["*".to_string()],
                        key_names: vec!["*".to_string()],
                    }],
                    None,
                    None,
                )
            };
        // L'administrateur doit toujours pouvoir tester le quota global Antigravity depuis le Playground (#215)
        if cfg.providers.contains_key("antigravity")
            && !provider_configs
                .iter()
                .any(|p| p.provider == "*" || p.provider == "antigravity")
        {
            provider_configs.push(pylos_core::domain::config::VkProviderConfig {
                provider: "antigravity".to_string(),
                weight: 1.0,
                allowed_models: vec!["*".to_string()],
                key_names: vec!["*".to_string()],
            });
        }
        req.extensions_mut().insert(Some(VirtualKeyInfo {
            id: vk_id,
            name: vk_name,
            key: auth_token.unwrap_or_else(|| "sk-pylos-admin".to_string()),
            provider_configs,
            allowed_tools,
            denied_tools,
        }));
        return next.run(req).await;
    }

    match auth_token.as_deref() {
        Some(token) if token.starts_with(VIRTUAL_KEY_PREFIX) => {
            // 1. Check in the database for absolute configuration freshness
            let db_vk = match state.vk_store.get_key_by_value(token).await {
                Ok(Some(vk_cfg)) => {
                    if !vk_cfg.is_active {
                        // Deactivated in DB -> ensure it is removed from memory
                        state.vk_registry.deregister(token).await;
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "error": {
                                    "message": "Virtual key is inactive",
                                    "type": "governance_error",
                                    "code": 401
                                }
                            })),
                        )
                            .into_response();
                    }
                    if is_expired(vk_cfg.expires_at) {
                        // Cle expiree -> retiree du registre memoire et refusee
                        state.vk_registry.deregister(token).await;
                        return expired_response();
                    }
                    Some(vk_cfg)
                }
                Ok(None) => {
                    // Deleted in DB -> ensure it is removed from memory only if not in static config
                    let cfg = state.config_store.get().await;
                    let is_in_static = token == "sk-pylos-admin"
                        || cfg.governance.virtual_keys.iter().any(|v| {
                            v.value.as_ref().and_then(|val| val.resolve()).as_deref() == Some(token)
                        });
                    if !is_in_static {
                        state.vk_registry.deregister(token).await;
                    }
                    None
                }
                Err(_) => {
                    // Fallback to memory registry if DB query fails
                    None
                }
            };

            // 2. If active key is found in DB or config, register/update it in the in-memory registry
            let (vk_id, vk_name, provider_configs, allowed_tools, denied_tools) =
                if let Some(ref vk_cfg) = db_vk {
                    let cfg = state.config_store.get().await;
                    let rate_limit = cfg
                        .governance
                        .rate_limits
                        .iter()
                        .find(|rl| Some(&rl.id) == vk_cfg.rate_limit_id.as_ref())
                        .map(|rl| rl.request_max_limit)
                        .unwrap_or(0);

                    let v_key = pylos_core::domain::virtual_key::VirtualKey::new(
                        token.to_string(),
                        &vk_cfg.name,
                    )
                    .with_rpm(rate_limit);
                    state.vk_registry.register(v_key).await;
                    (
                        vk_cfg.id.clone(),
                        vk_cfg.name.clone(),
                        vk_cfg.provider_configs.clone(),
                        vk_cfg.allowed_tools.clone(),
                        vk_cfg.denied_tools.clone(),
                    )
                } else {
                    let cfg = state.config_store.get().await;
                    let static_vk = cfg.governance.virtual_keys.iter().find(|v| {
                        v.value.as_ref().and_then(|val| val.resolve()).as_deref() == Some(token)
                    });

                    if let Some(vk_cfg) = static_vk {
                        if !vk_cfg.is_active {
                            state.vk_registry.deregister(token).await;
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "error": {
                                        "message": "Virtual key is inactive",
                                        "type": "governance_error",
                                        "code": 401
                                    }
                                })),
                            )
                                .into_response();
                        }

                        if is_expired(vk_cfg.expires_at) {
                            state.vk_registry.deregister(token).await;
                            return expired_response();
                        }

                        let rate_limit = cfg
                            .governance
                            .rate_limits
                            .iter()
                            .find(|rl| Some(&rl.id) == vk_cfg.rate_limit_id.as_ref())
                            .map(|rl| rl.request_max_limit)
                            .unwrap_or(0);

                        let v_key = pylos_core::domain::virtual_key::VirtualKey::new(
                            token.to_string(),
                            &vk_cfg.name,
                        )
                        .with_rpm(rate_limit);
                        state.vk_registry.register(v_key).await;
                        (
                            vk_cfg.id.clone(),
                            vk_cfg.name.clone(),
                            vk_cfg.provider_configs.clone(),
                            vk_cfg.allowed_tools.clone(),
                            vk_cfg.denied_tools.clone(),
                        )
                    } else if token == "sk-pylos-admin" {
                        let static_admin = cfg
                            .governance
                            .virtual_keys
                            .iter()
                            .find(|v| v.id == "vk-admin");
                        if let Some(vk_cfg) = static_admin {
                            (
                                vk_cfg.id.clone(),
                                vk_cfg.name.clone(),
                                vk_cfg.provider_configs.clone(),
                                vk_cfg.allowed_tools.clone(),
                                vk_cfg.denied_tools.clone(),
                            )
                        } else {
                            (
                                "vk-admin".to_string(),
                                "Admin Key".to_string(),
                                vec![pylos_core::domain::config::VkProviderConfig {
                                    provider: "*".to_string(),
                                    weight: 1.0,
                                    allowed_models: vec!["*".to_string()],
                                    key_names: vec!["*".to_string()],
                                }],
                                None,
                                None,
                            )
                        }
                    } else {
                        (String::new(), String::new(), Vec::new(), None, None)
                    }
                };

            // 3. La cle doit exister (base de donnees ou configuration statique)
            if vk_id.is_empty() {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "error": {
                            "message": "Virtual key not found",
                            "type": "governance_error",
                            "code": 401
                        }
                    })),
                )
                    .into_response();
            }

            // Le quota de requetes (RPM/TPM) est applique par le RateLimitPlugin sur le
            // store persistant, partage entre repliques et conserve au redemarrage.
            // L'ancien compteur en memoire (par processus) est volontairement abandonne.
            req.extensions_mut().insert(Some(VirtualKeyInfo {
                id: vk_id,
                name: vk_name,
                key: token.to_string(),
                provider_configs,
                allowed_tools,
                denied_tools,
            }));
            next.run(req).await
        }
        _ => {
            let cfg = state.config_store.get().await;
            if cfg.server.enforce_auth_on_inference {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "error": {
                            "message": "Authentication required: provide a valid Virtual Key (Authorization: Bearer sk-pylos-*)",
                            "type": "governance_error",
                            "code": 401
                        }
                    })),
                )
                    .into_response();
            }
            // Mode non-gouverné explicitement activé (enforce_auth_on_inference = false)
            req.extensions_mut().insert(None::<VirtualKeyInfo>);
            next.run(req).await
        }
    }
}

/// Information sur la Virtual Key injectée dans les extensions de requête
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct VirtualKeyInfo {
    /// Identifiant de la Virtual Key (clé de gouvernance : budgets, rate limits).
    pub id: String,
    pub name: String,
    pub key: String,
    pub provider_configs: Vec<pylos_core::domain::config::VkProviderConfig>,
    pub allowed_tools: Option<Vec<String>>,
    pub denied_tools: Option<Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{middleware, routing::post, Router};
    use pylos_application::{ConfigStore, InferenceOrchestrator, McpToolRegistry};
    use pylos_core::domain::config::{EnvVar, PylosConfig, VirtualKeyConfig};
    use pylos_core::domain::virtual_key::VirtualKeyRegistry;
    use pylos_infrastructure::{
        BudgetStore, LogStore, McpServerStore, ModelCatalog, OrganizationStore, RateLimitStore,
        SearchToolStore, SystemPromptStore, VirtualKeyStore,
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    async fn build_test_state(enforce_auth: bool, virtual_keys: Vec<VirtualKeyConfig>) -> AppState {
        let mut cfg = PylosConfig::default();
        cfg.server.enforce_auth_on_inference = enforce_auth;
        cfg.governance.virtual_keys = virtual_keys;

        AppState {
            orchestrator: Arc::new(InferenceOrchestrator::new(vec![], vec![])),
            config_store: Arc::new(ConfigStore::from_config(cfg)),
            metrics: Arc::new(crate::metrics::Metrics::new()),
            vk_registry: Arc::new(VirtualKeyRegistry::new()),
            log_store: crate::state::LogStoreVariant::Sqlite(Arc::new(LogStore::new(None, 1, 10))),
            model_catalog: Arc::new(ModelCatalog::in_memory().await.unwrap()),
            budget_store: Arc::new(BudgetStore::in_memory().await.unwrap()),
            rate_limit_store: Arc::new(RateLimitStore::in_memory().await.unwrap()),
            vk_store: Arc::new(VirtualKeyStore::in_memory().await.unwrap()),
            system_prompt_store: Arc::new(SystemPromptStore::in_memory().await.unwrap()),
            org_store: Arc::new(OrganizationStore::in_memory().await.unwrap()),
            search_tool_store: Arc::new(SearchToolStore::in_memory().await.unwrap()),
            mcp_server_store: Arc::new(McpServerStore::in_memory().await.unwrap()),
            section9_store: Arc::new(
                pylos_infrastructure::Section9Store::in_memory()
                    .await
                    .unwrap(),
            ),
            cel_router: Arc::new(pylos_application::CelRouter::new()),
            mcp_registry: Arc::new(McpToolRegistry::new()),
            admin_key_hash: Arc::new(tokio::sync::RwLock::new(None)),
            setup_required: Arc::new(tokio::sync::RwLock::new(false)),
            google_client_id: None,
            google_client_secret: None,
            google_redirect_uri: None,
            jwt_secret: "test-jwt-secret".to_string(),
            allowed_origins: vec!["*".into()],
            inference_semaphore: Arc::new(tokio::sync::Semaphore::new(10)),
            max_concurrency: 10,
            max_queue_size: 100,
            queue_timeout_ms: 5000,
        }
    }

    fn test_app(state: AppState) -> Router {
        Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    |axum::Extension(vk): axum::Extension<Option<VirtualKeyInfo>>| async move {
                        let id = vk.map(|v| v.id).unwrap_or_else(|| "none".to_string());
                        (StatusCode::OK, id)
                    },
                ),
            )
            .layer(middleware::from_fn_with_state(
                state.clone(),
                virtual_key_middleware,
            ))
            .with_state(state)
    }

    #[tokio::test]
    async fn rejects_unauthenticated_when_enforce_auth_enabled() {
        let state = build_test_state(true, vec![]).await;
        let app = test_app(state);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Raw provider key (non sk-pylos-*) must also be rejected
        let raw_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer sk-openai-raw")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(raw_resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn allows_unauthenticated_when_enforce_auth_explicitly_disabled() {
        let state = build_test_state(false, vec![]).await;
        let app = test_app(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(bytes, "none");
    }

    #[tokio::test]
    async fn allows_valid_virtual_key_when_enforce_auth_enabled() {
        let vk = VirtualKeyConfig {
            id: "vk-unit-1".into(),
            name: "unit-1".into(),
            value: Some(EnvVar::Literal("sk-pylos-unit-secret".into())),
            is_active: true,
            ..Default::default()
        };
        let state = build_test_state(true, vec![vk]).await;
        let app = test_app(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer sk-pylos-unit-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(bytes, "vk-unit-1");
    }
}
