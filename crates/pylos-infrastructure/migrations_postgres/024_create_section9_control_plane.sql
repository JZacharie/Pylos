-- Section 9 Control Plane persistence: CEL routing rules, agent key allocations, GPU piloting policy (#251)

CREATE TABLE IF NOT EXISTS cel_rules (
    name        TEXT PRIMARY KEY,
    expression  TEXT NOT NULL,
    target      TEXT NOT NULL,
    priority    INTEGER NOT NULL,
    enabled     BOOLEAN NOT NULL DEFAULT TRUE,
    updated_at  BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_key_allocations (
    agent_id             TEXT PRIMARY KEY,
    virtual_key_id       TEXT NOT NULL,
    virtual_key          TEXT NOT NULL,
    sensitivity_level    TEXT NOT NULL,
    monthly_token_budget BIGINT NOT NULL,
    tokens_used          BIGINT NOT NULL DEFAULT 0,
    allowed_models       TEXT NOT NULL DEFAULT '[]',
    updated_at           BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_agent_key_allocations_vk_id
    ON agent_key_allocations(virtual_key_id);

CREATE TABLE IF NOT EXISTS gpu_model_policy (
    id                        TEXT PRIMARY KEY,
    min_free_vram_gb          DOUBLE PRECISION NOT NULL,
    max_cloud_escalation_rate DOUBLE PRECISION NOT NULL,
    max_local_latency_ms      BIGINT NOT NULL,
    candidate_upgrade_model   TEXT NOT NULL,
    fallback_compact_model    TEXT NOT NULL,
    auto_gitops_pr            BOOLEAN NOT NULL DEFAULT TRUE,
    updated_at                BIGINT NOT NULL
);
