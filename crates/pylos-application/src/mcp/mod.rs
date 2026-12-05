pub mod agent_loop;
pub mod client;
pub mod registry;
pub mod web_fetch;

pub use agent_loop::{
    emit_mcp_audit_and_span, execute_tool_calls_parallel, hash_tool_args, run_agent_loop,
    summarize_tool_args, AgentLoopConfig, PendingApprovalSummary, StreamToolCallAccumulator,
};
pub use client::{
    create_mcp_client, HttpMcpClient, JsonRpcRequest, JsonRpcResponse, McpClient, StdioMcpClient,
};
pub use registry::{is_tool_allowed, McpToolRegistry, ToolRiskOverride};
pub use web_fetch::{execute_web_fetch, web_fetch_tool_def, WebFetchArgs, WEB_FETCH_TOOL_NAME};
