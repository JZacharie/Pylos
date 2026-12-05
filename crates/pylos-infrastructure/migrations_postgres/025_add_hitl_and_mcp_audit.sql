-- HITL Tool Approvals, Immutable MCP Audit Trail, and Tool Policy Risk Overrides (#252)

ALTER TABLE tool_policies ADD COLUMN IF NOT EXISTS risk_level TEXT;
ALTER TABLE tool_policies ADD COLUMN IF NOT EXISTS require_approval INTEGER;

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
    created_at       BIGINT NOT NULL,
    updated_at       BIGINT NOT NULL,
    expires_at       BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_mcp_tool_approvals_status
    ON mcp_tool_approvals(status);
CREATE INDEX IF NOT EXISTS idx_mcp_tool_approvals_token
    ON mcp_tool_approvals(approval_token);

CREATE TABLE IF NOT EXISTS mcp_audit_logs (
    id           TEXT PRIMARY KEY,
    actor        TEXT NOT NULL,
    tool_name    TEXT NOT NULL,
    args_hash    TEXT NOT NULL,
    decision     TEXT NOT NULL,
    approval_id  TEXT,
    workflow_id  TEXT,
    bolt_id      TEXT,
    latency_ms   BIGINT NOT NULL,
    status       TEXT NOT NULL,
    created_at   BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_mcp_audit_logs_tool_name
    ON mcp_audit_logs(tool_name);
CREATE INDEX IF NOT EXISTS idx_mcp_audit_logs_actor
    ON mcp_audit_logs(actor);
CREATE INDEX IF NOT EXISTS idx_mcp_audit_logs_created_at
    ON mcp_audit_logs(created_at DESC);
