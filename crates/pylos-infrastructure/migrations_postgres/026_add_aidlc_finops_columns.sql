-- AI-DLC FinOps attribution columns on requests and FinOps envelopes table (#253)
ALTER TABLE requests ADD COLUMN IF NOT EXISTS workflow_id TEXT;
ALTER TABLE requests ADD COLUMN IF NOT EXISTS bolt_id TEXT;
ALTER TABLE requests ADD COLUMN IF NOT EXISTS phase TEXT;

CREATE INDEX IF NOT EXISTS idx_requests_workflow_id ON requests(workflow_id);
CREATE INDEX IF NOT EXISTS idx_requests_bolt_id ON requests(bolt_id);
CREATE INDEX IF NOT EXISTS idx_requests_phase ON requests(phase);

CREATE TABLE IF NOT EXISTS finops_envelopes (
    scope_type        TEXT NOT NULL,
    scope_id          TEXT NOT NULL,
    id                TEXT NOT NULL,
    soft_limit_usd    DOUBLE PRECISION,
    hard_limit_usd    DOUBLE PRECISION NOT NULL,
    current_usage_usd DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    PRIMARY KEY (scope_type, scope_id)
);
