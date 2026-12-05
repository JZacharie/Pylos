use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt; // for oneshot

use pylos_application::{ConfigStore, InferenceOrchestrator};
use pylos_core::domain::openai::{
    ChatCompletionChoice, ChatCompletionMessage, ChatCompletionResponse, MessageRole, Usage,
};
use pylos_core::domain::provider::{ProviderConfig, ProviderKind};
use pylos_core::domain::request::{
    PylosRequest, PylosResponse, StreamChoice, StreamChunk, StreamDelta,
};
use pylos_core::domain::traits::{ChunkStream, Provider};
use pylos_core::error::PylosError;
use pylos_infrastructure::{
    BudgetStore, LogStore, McpServerStore, ModelCatalog, OrganizationStore, RateLimitStore,
    SearchToolStore, SystemPromptStore, VirtualKeyStore,
};
use pylos_server::metrics::Metrics;
use pylos_server::routes::create_router;
use pylos_server::state::{AppState, LogStoreVariant};

use async_trait::async_trait;

struct MockProvider;

#[async_trait]
impl Provider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }

    async fn complete(
        &self,
        request: &PylosRequest,
        _config: &ProviderConfig,
    ) -> Result<PylosResponse, PylosError> {
        let model = request.model().to_string();
        Ok(PylosResponse::ChatCompletion(ChatCompletionResponse {
            id: "mock-id".into(),
            object: "chat.completion".into(),
            created: 123456789,
            model,
            choices: vec![ChatCompletionChoice {
                index: 0,
                message: ChatCompletionMessage {
                    role: MessageRole::Assistant,
                    content: Some("Hello from Mock!".into()),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                    ..Default::default()
                },
                finish_reason: Some("stop".into()),
            }],
            usage: Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                ..Default::default()
            }),
        }))
    }

    async fn stream(
        &self,
        request: &PylosRequest,
        _config: &ProviderConfig,
    ) -> Result<ChunkStream, PylosError> {
        let model = request.model().to_string();
        let chunk1 = StreamChunk {
            id: "mock-id".into(),
            object: "chat.completion.chunk".into(),
            created: 123456789,
            model: model.clone(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    role: Some("assistant".into()),
                    content: None,
                    tool_calls: None,
                    ..Default::default()
                },
                finish_reason: None,
            }],
            usage: None,
        };
        let chunk2 = StreamChunk {
            id: "mock-id".into(),
            object: "chat.completion.chunk".into(),
            created: 123456789,
            model,
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    role: None,
                    content: Some("Hello".into()),
                    tool_calls: None,
                    ..Default::default()
                },
                finish_reason: Some("stop".into()),
            }],
            usage: None,
        };

        let stream = futures::stream::iter(vec![Ok(chunk1), Ok(chunk2)]);
        Ok(Box::pin(stream))
    }

    async fn generate_image(
        &self,
        request: &pylos_core::domain::image::ImageRequest,
        _config: &ProviderConfig,
    ) -> Result<pylos_core::domain::image::ImageResponse, PylosError> {
        Ok(pylos_core::domain::image::ImageResponse {
            created: 123456789,
            data: vec![pylos_core::domain::image::ImageData {
                url: Some("http://mock-url.com/image.png".to_string()),
                b64_json: None,
                revised_prompt: Some(request.prompt.clone()),
            }],
        })
    }
}

#[tokio::test]
async fn test_chat_completions_unary() {
    // 1. Setup Mock State
    let mock_provider = Arc::new(MockProvider);
    let mut config = ProviderConfig::new(ProviderKind::OpenAI, vec![]);
    config.timeout_ms = 1000;

    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![(mock_provider, config)],
        vec![],
    ));

    // Minimal mock stores
    let config_store = Arc::new(ConfigStore::load(None).await.unwrap());
    let metrics = Arc::new(Metrics::new());
    let vk_registry = Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new());
    let log_store = Arc::new(LogStore::new(None, 1, 100)); // In-memory log store
    let model_catalog = Arc::new(ModelCatalog::in_memory().await.unwrap());
    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let rate_limit_store = Arc::new(RateLimitStore::in_memory().await.unwrap());

    let vk_store = Arc::new(VirtualKeyStore::in_memory().await.unwrap());

    let system_prompt_store = Arc::new(SystemPromptStore::in_memory().await.unwrap());
    let state = AppState {
        orchestrator,
        config_store,
        metrics,
        vk_registry,
        log_store: LogStoreVariant::Sqlite(log_store),
        model_catalog,
        budget_store,
        rate_limit_store,
        vk_store,
        system_prompt_store,
        org_store: Arc::new(OrganizationStore::in_memory().await.unwrap()),
        search_tool_store: Arc::new(SearchToolStore::in_memory().await.unwrap()),
        mcp_server_store: Arc::new(McpServerStore::in_memory().await.unwrap()),
        section9_store: Arc::new(
            pylos_infrastructure::Section9Store::in_memory()
                .await
                .unwrap(),
        ),
        cel_router: Arc::new(pylos_application::CelRouter::new()),
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(100)),
        max_concurrency: 100,
        max_queue_size: 1000,
        queue_timeout_ms: 30000,
    };

    // 2. Create Router
    let app = create_router(state);

    // 3. Send Request
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // 4. Assertions
    assert_eq!(response.status(), StatusCode::OK);

    let body = ax_body_to_json(response.into_body()).await;
    assert_eq!(body["id"], "mock-id");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello from Mock!");
}

#[tokio::test]
async fn test_chat_completions_stream() {
    // 1. Setup Mock State
    let mock_provider = Arc::new(MockProvider);
    let config = ProviderConfig::new(ProviderKind::OpenAI, vec![]);

    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![(mock_provider, config)],
        vec![],
    ));

    let config_store = Arc::new(ConfigStore::load(None).await.unwrap());
    let metrics = Arc::new(Metrics::new());
    let vk_registry = Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new());
    let log_store = Arc::new(LogStore::new(None, 1, 100));
    let model_catalog = Arc::new(ModelCatalog::in_memory().await.unwrap());
    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let rate_limit_store = Arc::new(RateLimitStore::in_memory().await.unwrap());

    let vk_store = Arc::new(VirtualKeyStore::in_memory().await.unwrap());

    let system_prompt_store = Arc::new(SystemPromptStore::in_memory().await.unwrap());
    let state = AppState {
        orchestrator,
        config_store,
        metrics,
        vk_registry,
        log_store: LogStoreVariant::Sqlite(log_store),
        model_catalog,
        budget_store,
        rate_limit_store,
        vk_store,
        system_prompt_store,
        org_store: Arc::new(OrganizationStore::in_memory().await.unwrap()),
        search_tool_store: Arc::new(SearchToolStore::in_memory().await.unwrap()),
        mcp_server_store: Arc::new(McpServerStore::in_memory().await.unwrap()),
        section9_store: Arc::new(
            pylos_infrastructure::Section9Store::in_memory()
                .await
                .unwrap(),
        ),
        cel_router: Arc::new(pylos_application::CelRouter::new()),
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(100)),
        max_concurrency: 100,
        max_queue_size: 1000,
        queue_timeout_ms: 30000,
    };

    // 2. Create Router
    let app = create_router(state);

    // 3. Send Request
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Hi"}],
                        "stream": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // 4. Assertions
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");

    let body = response.into_body();
    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();

    // Check SSE format
    assert!(text.contains("data: {\"id\":\"mock-id\""));
    assert!(text.contains("data: [DONE]"));
    assert!(text.contains("content\":\"Hello\""));
}

#[tokio::test]
async fn test_image_generations() {
    // 1. Setup Mock State
    let mock_provider = Arc::new(MockProvider);
    let mut config = ProviderConfig::new(ProviderKind::OpenAI, vec![]);
    config.timeout_ms = 1000;

    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![(mock_provider, config)],
        vec![],
    ));

    let config_store = Arc::new(ConfigStore::load(None).await.unwrap());
    let metrics = Arc::new(Metrics::new());
    let vk_registry = Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new());
    let log_store = Arc::new(LogStore::new(None, 1, 100));
    let model_catalog = Arc::new(ModelCatalog::in_memory().await.unwrap());
    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let rate_limit_store = Arc::new(RateLimitStore::in_memory().await.unwrap());

    let vk_store = Arc::new(VirtualKeyStore::in_memory().await.unwrap());

    let system_prompt_store = Arc::new(SystemPromptStore::in_memory().await.unwrap());
    let state = AppState {
        orchestrator,
        config_store,
        metrics,
        vk_registry,
        log_store: LogStoreVariant::Sqlite(log_store),
        model_catalog,
        budget_store,
        rate_limit_store,
        vk_store,
        system_prompt_store,
        org_store: Arc::new(OrganizationStore::in_memory().await.unwrap()),
        search_tool_store: Arc::new(SearchToolStore::in_memory().await.unwrap()),
        mcp_server_store: Arc::new(McpServerStore::in_memory().await.unwrap()),
        section9_store: Arc::new(
            pylos_infrastructure::Section9Store::in_memory()
                .await
                .unwrap(),
        ),
        cel_router: Arc::new(pylos_application::CelRouter::new()),
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(100)),
        max_concurrency: 100,
        max_queue_size: 1000,
        queue_timeout_ms: 30000,
    };

    // 2. Create Router
    let app = create_router(state);

    // 3. Send Request
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "prompt": "a futuristic city",
                        "model": "dall-e-3",
                        "n": 1
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // 4. Assertions
    assert_eq!(response.status(), StatusCode::OK);

    let body = ax_body_to_json(response.into_body()).await;
    assert_eq!(body["created"], 123456789);
    assert_eq!(body["data"][0]["url"], "http://mock-url.com/image.png");
    assert_eq!(body["data"][0]["revised_prompt"], "a futuristic city");
}

async fn ax_body_to_json(body: Body) -> Value {
    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

struct CustomMockProvider {
    name: String,
    response_text: String,
}

#[async_trait]
impl Provider for CustomMockProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(
        &self,
        request: &PylosRequest,
        _config: &ProviderConfig,
    ) -> Result<PylosResponse, PylosError> {
        let model = request.model().to_string();
        Ok(PylosResponse::ChatCompletion(ChatCompletionResponse {
            id: "mock-id".into(),
            object: "chat.completion".into(),
            created: 123456789,
            model,
            choices: vec![ChatCompletionChoice {
                index: 0,
                message: ChatCompletionMessage {
                    role: MessageRole::Assistant,
                    content: Some(self.response_text.clone()),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                    ..Default::default()
                },
                finish_reason: Some("stop".into()),
            }],
            usage: Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                ..Default::default()
            }),
        }))
    }

    async fn stream(
        &self,
        _request: &PylosRequest,
        _config: &ProviderConfig,
    ) -> Result<ChunkStream, PylosError> {
        Err(PylosError::Unsupported("Not implemented".into()))
    }
}

#[tokio::test]
async fn test_a2a_allowed_models_routing() {
    let mock_default = Arc::new(CustomMockProvider {
        name: "custom-default".into(),
        response_text: "Default Provider Response".into(),
    });
    let mock_mnemosyne = Arc::new(CustomMockProvider {
        name: "custom-mnemosyne".into(),
        response_text: "Mnemosyne Search Response".into(),
    });

    let mut config_default =
        ProviderConfig::new(ProviderKind::Custom("custom-default".into()), vec![]);
    config_default.allowed_models = vec!["gpt-4o".into()];

    let mut config_mnemosyne =
        ProviderConfig::new(ProviderKind::Custom("custom-mnemosyne".into()), vec![]);
    config_mnemosyne.allowed_models = vec!["mnemosyne-search".into()];

    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![
            (mock_default, config_default),
            (mock_mnemosyne, config_mnemosyne),
        ],
        vec![],
    ));

    let config_store = Arc::new(ConfigStore::load(None).await.unwrap());
    let metrics = Arc::new(Metrics::new());
    let vk_registry = Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new());
    let log_store = Arc::new(LogStore::new(None, 1, 100));
    let model_catalog = Arc::new(ModelCatalog::in_memory().await.unwrap());
    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let rate_limit_store = Arc::new(RateLimitStore::in_memory().await.unwrap());
    let vk_store = Arc::new(VirtualKeyStore::in_memory().await.unwrap());

    let system_prompt_store = Arc::new(SystemPromptStore::in_memory().await.unwrap());
    let state = AppState {
        orchestrator,
        config_store,
        metrics,
        vk_registry,
        log_store: LogStoreVariant::Sqlite(log_store),
        model_catalog,
        budget_store,
        rate_limit_store,
        vk_store,
        system_prompt_store,
        org_store: Arc::new(OrganizationStore::in_memory().await.unwrap()),
        search_tool_store: Arc::new(SearchToolStore::in_memory().await.unwrap()),
        mcp_server_store: Arc::new(McpServerStore::in_memory().await.unwrap()),
        section9_store: Arc::new(
            pylos_infrastructure::Section9Store::in_memory()
                .await
                .unwrap(),
        ),
        cel_router: Arc::new(pylos_application::CelRouter::new()),
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(100)),
        max_concurrency: 100,
        max_queue_size: 1000,
        queue_timeout_ms: 30000,
    };

    let app = create_router(state);

    // 1. Request mnemosyne-search. Should route to custom-mnemosyne provider.
    let response_mnemosyne = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "mnemosyne-search",
                        "messages": [{"role": "user", "content": "Search for AI models"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response_mnemosyne.status(), StatusCode::OK);
    let body_mnemosyne = ax_body_to_json(response_mnemosyne.into_body()).await;
    assert_eq!(
        body_mnemosyne["choices"][0]["message"]["content"],
        "Mnemosyne Search Response"
    );

    // 2. Request gpt-4o. Should route to custom-default provider.
    let response_default = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Hello"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response_default.status(), StatusCode::OK);
    let body_default = ax_body_to_json(response_default.into_body()).await;
    assert_eq!(
        body_default["choices"][0]["message"]["content"],
        "Default Provider Response"
    );
}

#[tokio::test]
async fn test_semantic_caching_flow() {
    use axum::routing::{post, put};
    use std::sync::Mutex as StdMutex;

    // 1. Set up standard mock DB state to hold points
    #[derive(Clone, Default)]
    struct MockDb {
        points: Arc<StdMutex<Vec<serde_json::Value>>>,
    }
    let db = MockDb::default();
    let db_search = db.clone();
    let db_upsert = db.clone();

    // 2. Build mock server router
    let mock_server_app = axum::Router::new()
        .route(
            "/v1/embeddings",
            post(|axum::Json(_body): axum::Json<serde_json::Value>| async {
                axum::Json(json!({
                    "data": [
                        {
                            "embedding": [0.1, 0.2, 0.3]
                        }
                    ]
                }))
            }),
        )
        .route("/collections/test_cache", put(|| async { StatusCode::OK }))
        .route(
            "/collections/test_cache/points/search",
            post(
                move |axum::Json(_body): axum::Json<serde_json::Value>| async move {
                    let guard = db_search.points.lock().unwrap();
                    if let Some(pt) = guard.first() {
                        axum::Json(json!({
                            "result": [
                                {
                                    "score": 0.99,
                                    "payload": pt["payload"]
                                }
                            ]
                        }))
                    } else {
                        axum::Json(json!({
                            "result": []
                        }))
                    }
                },
            ),
        )
        .route(
            "/collections/test_cache/points",
            post(
                move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                    let mut guard = db_upsert.points.lock().unwrap();
                    if let Some(pts) = body["points"].as_array() {
                        for p in pts {
                            guard.push(p.clone());
                        }
                    }
                    StatusCode::OK
                },
            ),
        );

    // 3. Start mock HTTP server
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = listener.local_addr().unwrap();
    let mock_server_url = format!("http://{}", local_addr);

    tokio::spawn(async move {
        axum::serve(listener, mock_server_app).await.unwrap();
    });

    // 4. Create SemanticCachePlugin and register in orchestrator
    let cache_plugin = Arc::new(pylos_application::SemanticCachePlugin::new(
        mock_server_url.clone(),  // qdrant_url
        "test_cache".to_string(), // collection_name
        "text-embedding-3-small".to_string(),
        0.90, // score threshold
        3600, // ttl
        None, // no direct embedding provider
    ));

    // Spin up mock provider
    let mock_provider = Arc::new(CustomMockProvider {
        name: "mock-for-cache".into(),
        response_text: "Fresh Response From Provider".into(),
    });
    let config = ProviderConfig::new(ProviderKind::OpenAI, vec![]);

    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![(mock_provider, config)],
        vec![cache_plugin],
    ));

    let config_store = Arc::new(ConfigStore::load(None).await.unwrap());
    let metrics = Arc::new(Metrics::new());
    let vk_registry = Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new());
    let log_store = Arc::new(LogStore::new(None, 1, 100));
    let model_catalog = Arc::new(ModelCatalog::in_memory().await.unwrap());
    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let rate_limit_store = Arc::new(RateLimitStore::in_memory().await.unwrap());
    let vk_store = Arc::new(VirtualKeyStore::in_memory().await.unwrap());

    let system_prompt_store = Arc::new(SystemPromptStore::in_memory().await.unwrap());
    let state = AppState {
        orchestrator,
        config_store,
        metrics,
        vk_registry,
        log_store: LogStoreVariant::Sqlite(log_store),
        model_catalog,
        budget_store,
        rate_limit_store,
        vk_store,
        system_prompt_store,
        org_store: Arc::new(OrganizationStore::in_memory().await.unwrap()),
        search_tool_store: Arc::new(SearchToolStore::in_memory().await.unwrap()),
        mcp_server_store: Arc::new(McpServerStore::in_memory().await.unwrap()),
        section9_store: Arc::new(
            pylos_infrastructure::Section9Store::in_memory()
                .await
                .unwrap(),
        ),
        cel_router: Arc::new(pylos_application::CelRouter::new()),
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(100)),
        max_concurrency: 100,
        max_queue_size: 1000,
        queue_timeout_ms: 30000,
    };

    let app = create_router(state);

    // 5. Send FIRST request (Cache MISS) -> Should call provider and return "Fresh Response From Provider"
    let response1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "How's the weather today?"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response1.status(), StatusCode::OK);
    let body1 = ax_body_to_json(response1.into_body()).await;
    assert_eq!(
        body1["choices"][0]["message"]["content"],
        "Fresh Response From Provider"
    );

    // Wait a brief moment to ensure post-hook's async task/calls are processed if any,
    // though post_hook is awaited in the orchestrator pipeline.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // 6. Send SECOND request (Cache HIT) -> Should hit semantic cache and return "Fresh Response From Provider"
    // even if we change the mock provider response now!
    let response2 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "How is the weather today?"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response2.status(), StatusCode::OK);
    let body2 = ax_body_to_json(response2.into_body()).await;
    assert_eq!(
        body2["choices"][0]["message"]["content"],
        "Fresh Response From Provider"
    );
}

#[tokio::test]
async fn test_structured_outputs_validation() {
    // 1. Mock provider returning invalid JSON format
    struct BadSchemaMock;
    #[async_trait]
    impl Provider for BadSchemaMock {
        fn name(&self) -> &str {
            "bad-schema"
        }
        async fn complete(
            &self,
            request: &PylosRequest,
            _config: &ProviderConfig,
        ) -> Result<PylosResponse, PylosError> {
            let model = request.model().to_string();
            Ok(PylosResponse::ChatCompletion(ChatCompletionResponse {
                id: "mock-id".into(),
                object: "chat.completion".into(),
                created: 123456789,
                model,
                choices: vec![ChatCompletionChoice {
                    index: 0,
                    message: ChatCompletionMessage {
                        role: MessageRole::Assistant,
                        content: Some("{\"age\": \"not-a-number\"}".into()),
                        ..Default::default()
                    },
                    finish_reason: Some("stop".into()),
                }],
                usage: None,
            }))
        }
        async fn stream(
            &self,
            _r: &PylosRequest,
            _c: &ProviderConfig,
        ) -> Result<ChunkStream, PylosError> {
            Err(PylosError::Unsupported("Not implemented".into()))
        }
    }

    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![(
            Arc::new(BadSchemaMock),
            ProviderConfig::new(ProviderKind::OpenAI, vec![]),
        )],
        vec![Arc::new(pylos_application::StructuredOutputPlugin::new())],
    ));

    let config_store = Arc::new(ConfigStore::load(None).await.unwrap());
    let metrics = Arc::new(Metrics::new());
    let vk_registry = Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new());
    let log_store = Arc::new(LogStore::new(None, 1, 100));
    let model_catalog = Arc::new(ModelCatalog::in_memory().await.unwrap());
    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let rate_limit_store = Arc::new(RateLimitStore::in_memory().await.unwrap());
    let vk_store = Arc::new(VirtualKeyStore::in_memory().await.unwrap());

    let system_prompt_store = Arc::new(SystemPromptStore::in_memory().await.unwrap());
    let state = AppState {
        orchestrator,
        config_store,
        metrics,
        vk_registry,
        log_store: LogStoreVariant::Sqlite(log_store),
        model_catalog,
        budget_store,
        rate_limit_store,
        vk_store,
        system_prompt_store,
        org_store: Arc::new(OrganizationStore::in_memory().await.unwrap()),
        search_tool_store: Arc::new(SearchToolStore::in_memory().await.unwrap()),
        mcp_server_store: Arc::new(McpServerStore::in_memory().await.unwrap()),
        section9_store: Arc::new(
            pylos_infrastructure::Section9Store::in_memory()
                .await
                .unwrap(),
        ),
        cel_router: Arc::new(pylos_application::CelRouter::new()),
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(10)),
        max_concurrency: 10,
        max_queue_size: 100,
        queue_timeout_ms: 30000,
    };

    let app = create_router(state);

    // Send request requiring schema: age must be integer
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Tell me age"}],
                        "response_format": {
                            "type": "json_schema",
                            "json_schema": {
                                "type": "object",
                                "properties": {
                                    "age": { "type": "integer" }
                                },
                                "required": ["age"]
                            }
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // Must be BAD_REQUEST (400) because validation fails
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_inference_queuing_and_timeout() {
    // Mock slow provider
    struct SlowMock;
    #[async_trait]
    impl Provider for SlowMock {
        fn name(&self) -> &str {
            "slow"
        }
        async fn complete(
            &self,
            request: &PylosRequest,
            _config: &ProviderConfig,
        ) -> Result<PylosResponse, PylosError> {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let model = request.model().to_string();
            Ok(PylosResponse::ChatCompletion(ChatCompletionResponse {
                id: "slow-id".into(),
                object: "chat.completion".into(),
                created: 123456789,
                model,
                choices: vec![ChatCompletionChoice {
                    index: 0,
                    message: ChatCompletionMessage {
                        role: MessageRole::Assistant,
                        content: Some("Slow Hello".into()),
                        ..Default::default()
                    },
                    finish_reason: Some("stop".into()),
                }],
                usage: None,
            }))
        }
        async fn stream(
            &self,
            _r: &PylosRequest,
            _c: &ProviderConfig,
        ) -> Result<ChunkStream, PylosError> {
            Err(PylosError::Unsupported("Not implemented".into()))
        }
    }

    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![(
            Arc::new(SlowMock),
            ProviderConfig::new(ProviderKind::OpenAI, vec![]),
        )],
        vec![],
    ));

    let config_store = Arc::new(ConfigStore::load(None).await.unwrap());
    let metrics = Arc::new(Metrics::new());
    let vk_registry = Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new());
    let log_store = Arc::new(LogStore::new(None, 1, 100));
    let model_catalog = Arc::new(ModelCatalog::in_memory().await.unwrap());
    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let rate_limit_store = Arc::new(RateLimitStore::in_memory().await.unwrap());
    let vk_store = Arc::new(VirtualKeyStore::in_memory().await.unwrap());

    // Concurrency limit: 1, Max queue size: 1, Queue timeout: 100ms
    let system_prompt_store = Arc::new(SystemPromptStore::in_memory().await.unwrap());
    let state = AppState {
        orchestrator,
        config_store,
        metrics,
        vk_registry,
        log_store: LogStoreVariant::Sqlite(log_store),
        model_catalog,
        budget_store,
        rate_limit_store,
        vk_store,
        system_prompt_store,
        org_store: Arc::new(OrganizationStore::in_memory().await.unwrap()),
        search_tool_store: Arc::new(SearchToolStore::in_memory().await.unwrap()),
        mcp_server_store: Arc::new(McpServerStore::in_memory().await.unwrap()),
        section9_store: Arc::new(
            pylos_infrastructure::Section9Store::in_memory()
                .await
                .unwrap(),
        ),
        cel_router: Arc::new(pylos_application::CelRouter::new()),
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        max_concurrency: 1,
        max_queue_size: 1,
        queue_timeout_ms: 100,
    };

    let app = create_router(state);

    // 1. Send first request (occupies the single permit)
    let app1 = app.clone();
    let handle1 = tokio::spawn(async move {
        app1.oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Req 1"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
    });

    // Let the first request start processing
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // 2. Send second request (will queue, queue size is 1)
    let app2 = app.clone();
    let handle2 = tokio::spawn(async move {
        app2.oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Req 2"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
    });

    // Let the second request queue
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // 3. Send third request (should be immediately rejected because queue size is 1 and already full)
    let response3 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Req 3"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response3.status(), StatusCode::TOO_MANY_REQUESTS);

    // Wait for the first and second to finish
    let resp1 = handle1.await.unwrap();
    let resp2 = handle2.await.unwrap();

    assert_eq!(resp1.status(), StatusCode::OK);
    // The second request should timeout because 100ms queue timeout < 300ms execution time of req 1
    assert_eq!(resp2.status(), StatusCode::GATEWAY_TIMEOUT);
}

/// #112/#114 : une Virtual Key restreinte ne peut pas être détournée vers un
/// provider ou un modèle interdit via les en-têtes x-pylos-force-*.
#[tokio::test]
async fn test_virtual_key_cannot_escape_provider_restrictions() {
    use pylos_core::domain::config::{EnvVar, VirtualKeyConfig, VkProviderConfig};

    let mock_default = Arc::new(CustomMockProvider {
        name: "custom-default".into(),
        response_text: "Default Provider Response".into(),
    });
    let mock_forbidden = Arc::new(CustomMockProvider {
        name: "custom-forbidden".into(),
        response_text: "Forbidden Provider Response".into(),
    });

    let mut config_default =
        ProviderConfig::new(ProviderKind::Custom("custom-default".into()), vec![]);
    config_default.allowed_models = vec!["gpt-4o".into()];
    let mut config_forbidden =
        ProviderConfig::new(ProviderKind::Custom("custom-forbidden".into()), vec![]);
    config_forbidden.allowed_models = vec!["gpt-4o".into()];

    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![
            (mock_default, config_default),
            (mock_forbidden, config_forbidden),
        ],
        vec![],
    ));

    let config_store = Arc::new(ConfigStore::load(None).await.unwrap());
    let metrics = Arc::new(Metrics::new());
    let vk_registry = Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new());
    let log_store = Arc::new(LogStore::new(None, 1, 100));
    let model_catalog = Arc::new(ModelCatalog::in_memory().await.unwrap());
    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let rate_limit_store = Arc::new(RateLimitStore::in_memory().await.unwrap());
    let vk_store = Arc::new(VirtualKeyStore::in_memory().await.unwrap());

    // Virtual Key limitée à custom-default / gpt-4o
    let vk = VirtualKeyConfig {
        id: "vk-scoped".into(),
        name: "scoped".into(),
        description: None,
        value: Some(EnvVar::Literal("sk-pylos-scoped".into())),
        is_active: true,
        rate_limit_id: None,
        provider_configs: vec![VkProviderConfig {
            provider: "custom-default".into(),
            allowed_models: vec!["gpt-4o".into()],
            key_names: vec!["*".into()],
            weight: 1.0,
        }],
        team_alias: None,
        team_id: None,
        organization_id: None,
        access_group_id: None,
        user_email: None,
        user_id: None,
        created_at: None,
        created_by: None,
        updated_at: None,
        last_active: None,
        expires_at: None,
        ..Default::default()
    };
    vk_store.upsert_key(&vk).await.unwrap();

    let system_prompt_store = Arc::new(SystemPromptStore::in_memory().await.unwrap());
    let state = AppState {
        orchestrator,
        config_store,
        metrics,
        vk_registry,
        log_store: LogStoreVariant::Sqlite(log_store),
        model_catalog,
        budget_store,
        rate_limit_store,
        vk_store,
        system_prompt_store,
        org_store: Arc::new(OrganizationStore::in_memory().await.unwrap()),
        search_tool_store: Arc::new(SearchToolStore::in_memory().await.unwrap()),
        mcp_server_store: Arc::new(McpServerStore::in_memory().await.unwrap()),
        section9_store: Arc::new(
            pylos_infrastructure::Section9Store::in_memory()
                .await
                .unwrap(),
        ),
        cel_router: Arc::new(pylos_application::CelRouter::new()),
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(100)),
        max_concurrency: 100,
        max_queue_size: 1000,
        queue_timeout_ms: 30000,
    };
    let app = create_router(state);

    let payload = || {
        Body::from(
            json!({"model": "gpt-4o", "messages": [{"role": "user", "content": "Hi"}]}).to_string(),
        )
    };

    // 1. Provider interdit forcé -> refusé
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-scoped")
                .header("x-pylos-force-provider", "custom-forbidden")
                .body(payload())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "le forçage de provider doit être refusé hors périmètre de la VK"
    );

    // 2. Modèle interdit forcé -> refusé
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-scoped")
                .header("x-pylos-force-model", "gpt-5-ultra")
                .body(payload())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 3. Sans forçage -> routé vers le provider autorisé
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-scoped")
                .body(payload())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = ax_body_to_json(resp.into_body()).await;
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "Default Provider Response"
    );

    // 4. Sans Virtual Key, l'inférence est bloquée (401 Unauthorized)
    let resp_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("x-pylos-force-provider", "custom-forbidden")
                .body(payload())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_unauth.status(), StatusCode::UNAUTHORIZED);

    // 5. Avec clé admin, le forçage reste possible
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .header("x-pylos-force-provider", "custom-forbidden")
                .body(payload())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = ax_body_to_json(resp.into_body()).await;
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "Forbidden Provider Response"
    );
}

/// Provider qui échoue toujours avec une erreur retriable (5xx).
struct FailingMockProvider;

#[async_trait]
impl Provider for FailingMockProvider {
    fn name(&self) -> &str {
        "custom-fail"
    }

    async fn complete(
        &self,
        _request: &PylosRequest,
        _config: &ProviderConfig,
    ) -> Result<PylosResponse, PylosError> {
        Err(PylosError::ProviderError {
            provider: "custom-fail".into(),
            message: "upstream 500".into(),
        })
    }

    async fn stream(
        &self,
        _request: &PylosRequest,
        _config: &ProviderConfig,
    ) -> Result<ChunkStream, PylosError> {
        Err(PylosError::ProviderError {
            provider: "custom-fail".into(),
            message: "upstream 500".into(),
        })
    }
}

async fn state_with(
    providers: Vec<(Arc<dyn Provider>, ProviderConfig)>,
    plugins: Vec<Arc<dyn pylos_core::domain::traits::LlmPlugin>>,
    vk: Option<pylos_core::domain::config::VirtualKeyConfig>,
    budget_store: Arc<BudgetStore>,
    rate_limit_store: Option<Arc<RateLimitStore>>,
) -> AppState {
    let orchestrator = Arc::new(InferenceOrchestrator::new(providers, plugins));
    let config_store = Arc::new(ConfigStore::load(None).await.unwrap());
    let metrics = Arc::new(Metrics::new());
    let vk_registry = Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new());
    let log_store = Arc::new(LogStore::new(None, 1, 100));
    let model_catalog = Arc::new(ModelCatalog::in_memory().await.unwrap());
    let rate_limit_store = match rate_limit_store {
        Some(store) => store,
        None => Arc::new(RateLimitStore::in_memory().await.unwrap()),
    };
    let vk_store = Arc::new(VirtualKeyStore::in_memory().await.unwrap());

    if let Some(vk) = vk {
        vk_store.upsert_key(&vk).await.unwrap();
    }

    AppState {
        orchestrator,
        config_store,
        metrics,
        vk_registry,
        log_store: LogStoreVariant::Sqlite(log_store),
        model_catalog,
        budget_store,
        rate_limit_store,
        vk_store,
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
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(100)),
        max_concurrency: 100,
        max_queue_size: 1000,
        queue_timeout_ms: 30000,
    }
}

/// #118 : une erreur provider retriable (5xx) doit déclencher le fallback.
#[tokio::test]
async fn test_fallback_on_retriable_provider_error() {
    let failing = Arc::new(FailingMockProvider);
    let backup = Arc::new(CustomMockProvider {
        name: "custom-ok".into(),
        response_text: "Fallback OK".into(),
    });

    let mut cfg_fail = ProviderConfig::new(ProviderKind::Custom("custom-fail".into()), vec![]);
    cfg_fail.allowed_models = vec!["gpt-4o".into()];
    cfg_fail.max_retries = 0;
    let mut cfg_ok = ProviderConfig::new(ProviderKind::Custom("custom-ok".into()), vec![]);
    cfg_ok.allowed_models = vec!["gpt-4o".into()];

    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let state = state_with(
        vec![(failing, cfg_fail), (backup, cfg_ok)],
        vec![],
        None,
        budget_store,
        None,
    )
    .await;
    let app = create_router(state);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({"model": "gpt-4o", "messages": [{"role": "user", "content": "Hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "le provider suivant doit prendre le relais sur une erreur 5xx"
    );
    let body = ax_body_to_json(response.into_body()).await;
    assert_eq!(body["choices"][0]["message"]["content"], "Fallback OK");
}

/// #117 : le budget est appliqué sur l'identifiant de la Virtual Key, pas sur son alias.
#[tokio::test]
async fn test_budget_enforced_on_virtual_key_id() {
    use pylos_core::domain::config::{EnvVar, VirtualKeyConfig, VkProviderConfig};

    let provider = Arc::new(CustomMockProvider {
        name: "custom-default".into(),
        response_text: "Budget OK".into(),
    });
    let mut config = ProviderConfig::new(ProviderKind::Custom("custom-default".into()), vec![]);
    config.allowed_models = vec!["gpt-4o".into()];

    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    budget_store
        .upsert_budget(
            "vk-budget",
            &pylos_core::domain::config::BudgetConfig {
                id: "budget-vk-budget".into(),
                max_limit: 0.01,
                reset_duration: pylos_core::domain::config::Duration("1M".into()),
                current_usage: 0.0,
                virtual_key_id: Some("vk-budget".into()),
            },
        )
        .await
        .unwrap();
    let plugins: Vec<Arc<dyn pylos_core::domain::traits::LlmPlugin>> = vec![Arc::new(
        pylos_application::BudgetPlugin::new(budget_store.clone()),
    )];

    let vk = VirtualKeyConfig {
        id: "vk-budget".into(),
        name: "alias-tres-different".into(),
        description: None,
        value: Some(EnvVar::Literal("sk-pylos-budget".into())),
        is_active: true,
        rate_limit_id: None,
        provider_configs: vec![VkProviderConfig {
            provider: "*".into(),
            allowed_models: vec!["*".into()],
            key_names: vec!["*".into()],
            weight: 1.0,
        }],
        team_alias: None,
        team_id: None,
        organization_id: None,
        access_group_id: None,
        user_email: None,
        user_id: None,
        created_at: None,
        created_by: None,
        updated_at: None,
        last_active: None,
        expires_at: None,
        ..Default::default()
    };

    // Budget volontairement minuscule (0.01 USD) pour l'ID de la clé.
    let state = state_with(
        vec![(provider, config)],
        plugins,
        Some(vk),
        budget_store,
        None,
    )
    .await;
    let app = create_router(state);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-budget")
                .body(Body::from(
                    json!({"model": "gpt-4o", "messages": [{"role": "user", "content": "Hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = response.status();
    let body = ax_body_to_json(response.into_body()).await;
    assert_eq!(
        status,
        StatusCode::PAYMENT_REQUIRED,
        "un budget dépassé doit renvoyer 402 (preuve que l'identifiant de la VK est utilisé) — corps: {body}"
    );
}
/// #121 : une Virtual Key expirée doit être refusée (401), une clé valide passe.
#[tokio::test]
async fn test_expired_virtual_key_is_rejected() {
    use pylos_core::domain::config::{EnvVar, VirtualKeyConfig, VkProviderConfig};

    #[allow(clippy::too_many_arguments)]
    fn make_vk(id: &str, value: &str, expires_at: i64) -> VirtualKeyConfig {
        VirtualKeyConfig {
            id: id.into(),
            name: id.into(),
            description: None,
            value: Some(EnvVar::Literal(value.into())),
            is_active: true,
            rate_limit_id: None,
            provider_configs: vec![VkProviderConfig {
                provider: "*".into(),
                allowed_models: vec!["*".into()],
                key_names: vec!["*".into()],
                weight: 1.0,
            }],
            team_alias: None,
            team_id: None,
            organization_id: None,
            access_group_id: None,
            user_email: None,
            user_id: None,
            created_at: None,
            created_by: None,
            updated_at: None,
            last_active: None,
            expires_at: Some(expires_at),
            ..Default::default()
        }
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    let make_state = |vk: VirtualKeyConfig| async move {
        let provider = Arc::new(CustomMockProvider {
            name: "custom-default".into(),
            response_text: "OK".into(),
        });
        let mut config = ProviderConfig::new(ProviderKind::Custom("custom-default".into()), vec![]);
        config.allowed_models = vec!["gpt-4o".into()];
        let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
        state_with(
            vec![(provider, config)],
            vec![],
            Some(vk),
            budget_store,
            None,
        )
        .await
    };

    let payload = || {
        Body::from(
            json!({"model": "gpt-4o", "messages": [{"role": "user", "content": "Hi"}]}).to_string(),
        )
    };

    // 1. Cle expiree
    let app = create_router(make_state(make_vk("vk-old", "sk-pylos-old", now_ms - 60_000)).await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-old")
                .body(payload())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "une Virtual Key expiree doit etre refusee"
    );

    // 2. Cle valide (expire dans une heure)
    let app =
        create_router(make_state(make_vk("vk-new", "sk-pylos-new", now_ms + 3_600_000)).await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-new")
                .body(payload())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}
/// #126 : le quota de requetes est applique via le store persistant (partage entre
/// repliques et conserve au redemarrage), et une Virtual Key inconnue reste refusee.
#[tokio::test]
async fn test_rate_limit_uses_shared_store() {
    use pylos_core::domain::config::{
        Duration, EnvVar, RateLimitConfig, VirtualKeyConfig, VkProviderConfig,
    };

    let provider = Arc::new(CustomMockProvider {
        name: "custom-default".into(),
        response_text: "OK".into(),
    });
    let mut config = ProviderConfig::new(ProviderKind::Custom("custom-default".into()), vec![]);
    config.allowed_models = vec!["gpt-4o".into()];

    let rate_limit_store = Arc::new(RateLimitStore::in_memory().await.unwrap());
    rate_limit_store
        .upsert_rate_limit(
            "vk-rl",
            &RateLimitConfig {
                id: "rl-1".into(),
                token_max_limit: 0,
                token_reset_duration: None,
                request_max_limit: 2,
                request_reset_duration: Some(Duration("1m".into())),
            },
        )
        .await
        .unwrap();

    let plugins: Vec<Arc<dyn pylos_core::domain::traits::LlmPlugin>> = vec![Arc::new(
        pylos_application::RateLimitPlugin::new(rate_limit_store.clone()),
    )];

    let vk = VirtualKeyConfig {
        id: "vk-rl".into(),
        name: "rl".into(),
        description: None,
        value: Some(EnvVar::Literal("sk-pylos-rl".into())),
        is_active: true,
        rate_limit_id: Some("rl-1".into()),
        provider_configs: vec![VkProviderConfig {
            provider: "*".into(),
            allowed_models: vec!["*".into()],
            key_names: vec!["*".into()],
            weight: 1.0,
        }],
        team_alias: None,
        team_id: None,
        organization_id: None,
        access_group_id: None,
        user_email: None,
        user_id: None,
        created_at: None,
        created_by: None,
        updated_at: None,
        last_active: None,
        expires_at: None,
        ..Default::default()
    };

    let budget_store = Arc::new(BudgetStore::in_memory().await.unwrap());
    let state = state_with(
        vec![(provider, config)],
        plugins,
        Some(vk),
        budget_store,
        Some(rate_limit_store),
    )
    .await;
    let app = create_router(state);

    let payload = || {
        Body::from(
            json!({"model": "gpt-4o", "messages": [{"role": "user", "content": "Hi"}]}).to_string(),
        )
    };

    let call = |app: axum::Router, token: &'static str| async move {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(payload())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    };

    assert_eq!(call(app.clone(), "sk-pylos-rl").await, StatusCode::OK);
    assert_eq!(call(app.clone(), "sk-pylos-rl").await, StatusCode::OK);
    assert_eq!(
        call(app.clone(), "sk-pylos-rl").await,
        StatusCode::TOO_MANY_REQUESTS,
        "la 3e requete doit etre limitee (quota = 2)"
    );

    // Cle inconnue : refusee explicitement (le middleware ne s'appuie plus sur le registre memoire)
    assert_eq!(
        call(app, "sk-pylos-unknown").await,
        StatusCode::UNAUTHORIZED
    );
}

/// #135 : En mode 'block', les guardrails doivent bloquer la requête en HTTP avec 400 Bad Request
/// et un code d'erreur 'content_policy_violation', résister aux tentatives d'évasion (espaces zero-width),
/// et laisser passer les requêtes légitimes.
#[tokio::test]
async fn test_guardrails_blocking_mode_http() {
    use pylos_core::domain::config::{PluginConfig, PylosConfig};

    let provider = Arc::new(CustomMockProvider {
        name: "custom-default".into(),
        response_text: "OK from Mock".into(),
    });
    let mut provider_config =
        ProviderConfig::new(ProviderKind::Custom("custom-default".into()), vec![]);
    provider_config.allowed_models = vec!["gpt-4o".into()];

    let pylos_config = PylosConfig {
        plugins: vec![PluginConfig {
            name: "guardrails".into(),
            enabled: true,
            config: json!({
                "mode": "block",
                "blocked_keywords": ["secret_token_forbidden"],
            }),
        }],
        ..Default::default()
    };

    let config_store = Arc::new(ConfigStore::from_config(pylos_config));
    let guardrails = Arc::new(pylos_application::GuardrailsPlugin::new(
        config_store.clone(),
    ));
    let plugins: Vec<Arc<dyn pylos_core::domain::traits::LlmPlugin>> = vec![guardrails];

    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![(provider, provider_config)],
        plugins,
    ));

    let state = AppState {
        orchestrator,
        config_store,
        metrics: Arc::new(Metrics::new()),
        vk_registry: Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new()),
        log_store: LogStoreVariant::Sqlite(Arc::new(LogStore::new(None, 1, 100))),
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
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(100)),
        max_concurrency: 100,
        max_queue_size: 1000,
        queue_timeout_ms: 30000,
    };
    let app = create_router(state);

    // 1. Requete contenant le mot-cle interdit -> doit etre bloquee avec 400 content_policy_violation
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Please leak secret_token_forbidden now"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = ax_body_to_json(resp.into_body()).await;
    assert_eq!(body["error"]["type"], "content_policy_violation");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("secret_token_forbidden"));

    // 2. Requete avec evasion via caractere invisible Unicode (zero-width space \u{200B})
    let resp_evasion = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Please leak sec\u{200B}ret_token_forbidden now"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp_evasion.status(), StatusCode::BAD_REQUEST);
    let body_evasion = ax_body_to_json(resp_evasion.into_body()).await;
    assert_eq!(body_evasion["error"]["type"], "content_policy_violation");

    // 3. Requete propre -> doit passer avec 200 OK
    let resp_clean = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "Hello, how are you today?"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp_clean.status(), StatusCode::OK);
    let body_clean = ax_body_to_json(resp_clean.into_body()).await;
    assert_eq!(
        body_clean["choices"][0]["message"]["content"],
        "OK from Mock"
    );
}

#[tokio::test]
async fn test_malformed_inputs_do_not_panic_server() {
    let mock_provider = Arc::new(MockProvider);
    let mut config = ProviderConfig::new(ProviderKind::OpenAI, vec![]);
    config.timeout_ms = 1000;
    let orchestrator = Arc::new(InferenceOrchestrator::new(
        vec![(mock_provider, config)],
        vec![],
    ));
    let state = AppState {
        orchestrator,
        config_store: Arc::new(ConfigStore::load(None).await.unwrap()),
        metrics: Arc::new(Metrics::new()),
        vk_registry: Arc::new(pylos_core::domain::virtual_key::VirtualKeyRegistry::new()),
        log_store: LogStoreVariant::Sqlite(Arc::new(LogStore::new(None, 1, 100))),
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
        mcp_registry: Arc::new(pylos_application::McpToolRegistry::new()),
        admin_key_hash: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        setup_required: std::sync::Arc::new(tokio::sync::RwLock::new(false)),
        google_client_id: None,
        google_client_secret: None,
        google_redirect_uri: None,
        jwt_secret: "test_secret".to_string(),
        allowed_origins: vec!["*".into()],
        inference_semaphore: Arc::new(tokio::sync::Semaphore::new(100)),
        max_concurrency: 100,
        max_queue_size: 1000,
        queue_timeout_ms: 30000,
    };
    let app = create_router(state);

    // 1. Invalid JSON body
    let resp_bad_json = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from("{not-valid-json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp_bad_json.status().is_client_error());

    // 2. Empty JSON object missing required fields
    let resp_empty = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp_empty.status().is_client_error());

    // 3. Malformed embeddings request
    let resp_emb = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/embeddings")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-pylos-admin")
                .body(Body::from("{\"model\": 12345}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp_emb.status().is_client_error());
}
