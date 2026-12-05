use std::collections::HashMap;
use std::sync::Arc;

use pylos_core::domain::mcp_server::{
    McpServer, McpServerStatus, McpTool, McpToolAnnotations, McpToolCallResult, ToolRiskLevel,
};
use pylos_core::domain::openai::Tool;
use pylos_core::domain::organization::ToolPolicy;
use pylos_core::error::PylosError;
use serde_json::Value;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use super::client::{create_mcp_client, McpClient};
use super::web_fetch::{execute_web_fetch, web_fetch_tool_def, WebFetchArgs, WEB_FETCH_TOOL_NAME};

#[allow(dead_code)]
struct RegisteredServer {
    server: McpServer,
    client: Arc<dyn McpClient>,
    tools: Vec<McpTool>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolRiskOverride {
    pub risk_level: Option<ToolRiskLevel>,
    pub require_approval: Option<bool>,
}

#[derive(Clone)]
pub struct McpToolRegistry {
    servers: Arc<RwLock<HashMap<String, RegisteredServer>>>,
    // Mapping tool_name -> server_id
    tool_index: Arc<RwLock<HashMap<String, String>>>,
    // Risk/HITL overrides from `tool-policies` (#252)
    tool_risk_overrides: Arc<RwLock<HashMap<String, ToolRiskOverride>>>,
}

impl Default for McpToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl McpToolRegistry {
    pub fn new() -> Self {
        Self {
            servers: Arc::new(RwLock::new(HashMap::new())),
            tool_index: Arc::new(RwLock::new(HashMap::new())),
            tool_risk_overrides: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Override risk level or HITL requirement for a specific tool (from `tool-policies`).
    pub async fn set_tool_policy_override(
        &self,
        tool_name: &str,
        risk_level: Option<ToolRiskLevel>,
        require_approval: Option<bool>,
    ) {
        self.tool_risk_overrides.write().await.insert(
            tool_name.to_string(),
            ToolRiskOverride {
                risk_level,
                require_approval,
            },
        );
    }

    /// Sync active `ToolPolicy` rules into the registry's risk override table.
    pub async fn sync_tool_policies(&self, policies: &[ToolPolicy]) {
        let mut guard = self.tool_risk_overrides.write().await;
        guard.clear();
        for policy in policies {
            if !policy.is_active {
                continue;
            }
            let parsed_risk = policy.risk_level.as_deref().and_then(ToolRiskLevel::parse);
            if parsed_risk.is_some() || policy.require_approval.is_some() {
                let ov = ToolRiskOverride {
                    risk_level: parsed_risk,
                    require_approval: policy.require_approval,
                };
                // Match by policy.name (tool name) or policy.tool_type if distinct
                guard.insert(policy.name.clone(), ov.clone());
                if !policy.tool_type.is_empty() && policy.tool_type != "mcp" {
                    guard.insert(policy.tool_type.clone(), ov);
                }
            }
        }
    }

    /// Returns the effective `(ToolRiskLevel, requires_hitl)` for a tool,
    /// combining MCP `annotations` with `tool-policies` overrides.
    pub async fn get_tool_risk(&self, name: &str) -> (ToolRiskLevel, bool) {
        let base_risk = if name == WEB_FETCH_TOOL_NAME {
            web_fetch_tool_def().risk_level()
        } else {
            let server_id = self.tool_index.read().await.get(name).cloned();
            if let Some(sid) = server_id {
                let servers_guard = self.servers.read().await;
                servers_guard
                    .get(&sid)
                    .and_then(|reg| reg.tools.iter().find(|t| t.name == name))
                    .map(|t| t.risk_level())
                    .unwrap_or(ToolRiskLevel::ReadOnly)
            } else {
                ToolRiskLevel::ReadOnly
            }
        };

        let overrides = self.tool_risk_overrides.read().await;
        if let Some(ov) = overrides.get(name).or_else(|| overrides.get("*")) {
            let effective_risk = ov.risk_level.unwrap_or(base_risk);
            let requires_hitl = ov
                .require_approval
                .unwrap_or_else(|| effective_risk.requires_hitl());
            return (effective_risk, requires_hitl);
        }

        (base_risk, base_risk.requires_hitl())
    }

    /// Returns the stored MCP annotations for a tool, if any.
    pub async fn get_tool_annotations(&self, name: &str) -> Option<McpToolAnnotations> {
        if name == WEB_FETCH_TOOL_NAME {
            return web_fetch_tool_def().annotations;
        }
        let server_id = self.tool_index.read().await.get(name).cloned()?;
        let servers_guard = self.servers.read().await;
        servers_guard
            .get(&server_id)
            .and_then(|reg| reg.tools.iter().find(|t| t.name == name))
            .and_then(|t| t.annotations.clone())
    }

    /// Synchronise un serveur MCP : s'il est actif, initialise le transport et découvre ses outils.
    /// S'il est inactif, supprime ses outils du registre.
    pub async fn sync_server(&self, server: &McpServer) -> Result<(), PylosError> {
        if server.status != McpServerStatus::Active {
            self.remove_server(&server.id).await;
            return Ok(());
        }

        let transport = match server.effective_transport() {
            Some(t) => t,
            None => {
                warn!(server_id = %server.id, name = %server.name, "Active MCP server has no transport or target_url");
                self.remove_server(&server.id).await;
                return Ok(());
            }
        };

        info!(server_id = %server.id, name = %server.name, transport = ?transport, "Connecting to MCP server");
        let client = match create_mcp_client(&transport) {
            Ok(c) => c,
            Err(e) => {
                error!(server_id = %server.id, name = %server.name, error = %e, "Failed to create MCP client");
                return Err(e);
            }
        };

        if let Err(e) = client.initialize().await {
            error!(server_id = %server.id, name = %server.name, error = %e, "Failed to initialize MCP client");
            return Err(e);
        }

        let mut tools = match client.list_tools().await {
            Ok(t) => t,
            Err(e) => {
                error!(server_id = %server.id, name = %server.name, error = %e, "Failed to list MCP tools");
                return Err(e);
            }
        };

        // Associe le server_id à chaque outil
        for tool in &mut tools {
            tool.server_id = Some(server.id.clone());
        }

        info!(
            server_id = %server.id,
            name = %server.name,
            tool_count = tools.len(),
            "Discovered MCP tools"
        );

        // Mise à jour du registre
        {
            let mut servers_guard = self.servers.write().await;
            let mut index_guard = self.tool_index.write().await;

            // Retirer d'abord les anciens index de ce serveur
            index_guard.retain(|_, s_id| s_id != &server.id);

            for tool in &tools {
                index_guard.insert(tool.name.clone(), server.id.clone());
            }

            servers_guard.insert(
                server.id.clone(),
                RegisteredServer {
                    server: server.clone(),
                    client,
                    tools,
                },
            );
        }

        Ok(())
    }

    /// Enregistre directement un client MCP (utile pour les tests et mock servers - S-MCP-14)
    pub async fn register_client(
        &self,
        server: McpServer,
        client: Arc<dyn McpClient>,
        mut tools: Vec<McpTool>,
    ) {
        let mut servers_guard = self.servers.write().await;
        let mut index_guard = self.tool_index.write().await;

        index_guard.retain(|_, s_id| s_id != &server.id);
        for tool in &mut tools {
            tool.server_id = Some(server.id.clone());
            index_guard.insert(tool.name.clone(), server.id.clone());
        }

        servers_guard.insert(
            server.id.clone(),
            RegisteredServer {
                server,
                client,
                tools,
            },
        );
    }

    /// Supprime un serveur et ses outils du registre
    pub async fn remove_server(&self, server_id: &str) {
        let mut servers_guard = self.servers.write().await;
        let mut index_guard = self.tool_index.write().await;

        servers_guard.remove(server_id);
        index_guard.retain(|_, s_id| s_id != server_id);
    }

    /// Synchronise une liste complète de serveurs MCP
    pub async fn sync_all(&self, servers: &[McpServer]) {
        for server in servers {
            if let Err(e) = self.sync_server(server).await {
                warn!(server_id = %server.id, name = %server.name, error = %e, "Could not sync MCP server");
            }
        }
    }

    /// Liste tous les outils disponibles filtrés selon les autorisations (gouvernance Virtual Key)
    pub async fn list_tools(
        &self,
        allowed_tools: Option<&[String]>,
        denied_tools: Option<&[String]>,
    ) -> Vec<Tool> {
        let mut all_mcp_tools = Vec::new();

        // 1. Outil built-in web_fetch
        all_mcp_tools.push(web_fetch_tool_def());

        // 2. Outils des serveurs MCP enregistrés
        {
            let servers_guard = self.servers.read().await;
            for reg in servers_guard.values() {
                all_mcp_tools.extend(reg.tools.clone());
            }
        }

        // 3. Filtrage gouvernance
        all_mcp_tools
            .into_iter()
            .filter(|tool| is_tool_allowed(&tool.name, allowed_tools, denied_tools))
            .map(Tool::from)
            .collect()
    }

    /// Exécute un outil par son nom (S-MCP-06 / S-MCP-13)
    pub async fn execute_tool(
        &self,
        name: &str,
        arguments: Value,
        allowed_tools: Option<&[String]>,
        denied_tools: Option<&[String]>,
    ) -> Result<McpToolCallResult, PylosError> {
        // 1. Vérification de gouvernance (S-MCP-13)
        if !is_tool_allowed(name, allowed_tools, denied_tools) {
            return Err(PylosError::Unauthorized(format!(
                "Tool '{name}' is not allowed for this virtual key"
            )));
        }

        // 2. Outil built-in : web_fetch
        if name == WEB_FETCH_TOOL_NAME {
            let args: WebFetchArgs = serde_json::from_value(arguments).map_err(|e| {
                PylosError::InvalidRequest(format!("Invalid arguments for web_fetch: {e}"))
            })?;
            return execute_web_fetch(args).await;
        }

        // 3. Résolution du serveur MCP
        let (client, _server_id) = {
            let index_guard = self.tool_index.read().await;
            let server_id = index_guard.get(name).cloned().ok_or_else(|| {
                PylosError::NotFound(format!("Tool '{name}' not found on any active MCP server"))
            })?;

            let servers_guard = self.servers.read().await;
            let reg = servers_guard.get(&server_id).ok_or_else(|| {
                PylosError::NotFound(format!(
                    "MCP server for tool '{name}' is no longer available"
                ))
            })?;

            (reg.client.clone(), server_id)
        };

        // 4. Appel de l'outil
        client.call_tool(name, arguments).await
    }
}

/// Helper de vérification d'autorisation d'un outil
pub fn is_tool_allowed(
    tool_name: &str,
    allowed: Option<&[String]>,
    denied: Option<&[String]>,
) -> bool {
    // Si explicitement refusé -> false
    if let Some(denied_list) = denied {
        if denied_list.iter().any(|d| d == "*" || d == tool_name) {
            return false;
        }
    }

    // Si liste blanche fournie -> doit y figurer
    if let Some(allowed_list) = allowed {
        if !allowed_list.is_empty() {
            return allowed_list.iter().any(|a| a == "*" || a == tool_name);
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_tool_allowed() {
        assert!(is_tool_allowed("web_fetch", None, None));

        let allowed = vec!["web_fetch".to_string(), "echo".to_string()];
        assert!(is_tool_allowed("web_fetch", Some(&allowed), None));
        assert!(!is_tool_allowed("other_tool", Some(&allowed), None));

        let denied = vec!["forbidden_tool".to_string()];
        assert!(!is_tool_allowed("forbidden_tool", None, Some(&denied)));
        assert!(is_tool_allowed("other_tool", None, Some(&denied)));

        // Denied takes precedence over allowed
        let tool1_slice = vec!["tool1".to_string()];
        assert!(!is_tool_allowed(
            "tool1",
            Some(&tool1_slice),
            Some(&tool1_slice)
        ));
    }

    #[test]
    fn test_mcp_tool_risk_classification() {
        let base = McpTool {
            name: "t".to_string(),
            description: None,
            input_schema: serde_json::json!({}),
            server_id: None,
            annotations: None,
        };
        assert_eq!(base.risk_level(), ToolRiskLevel::ReadOnly);

        let mut destructive = base.clone();
        destructive.annotations = Some(McpToolAnnotations {
            read_only_hint: Some(false),
            destructive_hint: Some(true),
            idempotent_hint: Some(false),
        });
        assert_eq!(destructive.risk_level(), ToolRiskLevel::Destructive);
        assert!(destructive.risk_level().requires_hitl());

        let mut mutate = base.clone();
        mutate.annotations = Some(McpToolAnnotations {
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
        });
        assert_eq!(mutate.risk_level(), ToolRiskLevel::Mutate);
        assert!(mutate.risk_level().requires_hitl());

        let mut readonly = base;
        readonly.annotations = Some(McpToolAnnotations {
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
        });
        assert_eq!(readonly.risk_level(), ToolRiskLevel::ReadOnly);
        assert!(!readonly.risk_level().requires_hitl());
    }

    #[tokio::test]
    async fn test_tool_policy_overrides_in_registry() {
        let registry = McpToolRegistry::new();
        // web_fetch defaults to ReadOnly
        assert_eq!(
            registry.get_tool_risk(WEB_FETCH_TOOL_NAME).await,
            (ToolRiskLevel::ReadOnly, false)
        );

        // Override via ToolPolicy
        let policy = ToolPolicy {
            id: "tp-1".to_string(),
            name: WEB_FETCH_TOOL_NAME.to_string(),
            description: None,
            tool_type: "mcp".to_string(),
            allowed_providers: vec![],
            allowed_models: vec![],
            max_tokens_per_call: None,
            max_calls_per_minute: None,
            risk_level: Some("destructive".to_string()),
            require_approval: Some(true),
            is_active: true,
            created_at: 0,
            updated_at: 0,
        };
        registry.sync_tool_policies(&[policy]).await;
        assert_eq!(
            registry.get_tool_risk(WEB_FETCH_TOOL_NAME).await,
            (ToolRiskLevel::Destructive, true)
        );
    }
}
