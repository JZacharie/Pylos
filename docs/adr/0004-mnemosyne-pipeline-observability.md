# ADR 0004 — Mnemosyne Pipeline Observability Integration (#47)

- **Status**: Accepted
- **Date**: 2026-12-04
- **Issue**: [#47](https://github.com/JZacharie/Pylos/issues/47)

## Context

Mnemosyne exposes pipeline execution observability endpoints (`GET /api/pipeline/runs`, `GET /api/pipeline/runs/{id}`, `GET /api/pipeline/stats`, `POST /api/pipeline/retry`), but Pylos had no surface to inspect failed Rust ingestion steps or trigger remediations.

## Decision

1. **Authenticated Admin Proxy (`pylos-server`)**:
   - Pylos exposes `/api/pipeline/health`, `/api/pipeline/runs`, `/api/pipeline/runs/{id}`, `/api/pipeline/stats`, `/api/pipeline/retry`, and `/api/pipeline/runs/{id}/retry` inside `management_routes`, protected by `management_auth_middleware` (admin JWT or `PYLOS_ADMIN_KEY`; Virtual Keys are rejected).
   - Upstream requests use `MNEMOSYNE_URL`, optional `MNEMOSYNE_API_KEY` (Bearer token), and `MNEMOSYNE_TIMEOUT_SECS` (default 15s).
   - Run IDs are validated against path-traversal characters before constructing upstream URLs.
2. **Idempotency & Audit**:
   - `POST /api/pipeline/retry` and `POST /api/pipeline/runs/{id}/retry` honor the `Idempotency-Key` header via a bounded in-memory TTL cache (5 minutes, max 512 entries) and forward the key upstream.
   - Every retry emits a structured `tracing` event (`event = "pipeline_retry"`) with the admin actor, `run_id`, `step`, and `outcome`, and increments `pylos_admin_audit_events_total` and `pylos_pipeline_retries_total`.
3. **Graceful Degradation**:
   - When `MNEMOSYNE_URL` is unset or unreachable, `/api/pipeline/health` returns `200 OK` with `reachable: false` and `status: "unconfigured" | "unreachable"`, while data endpoints return `503 Service Unavailable` with a structured error code (`MNEMOSYNE_UNCONFIGURED` or `MNEMOSYNE_UNAVAILABLE`).
4. **UI (`ui/src/pages/Pipeline.tsx`)**:
   - Master-detail step inspector inspired by `zparse.io` showing KPI stats, run list with mini step progress bars, failure diagnostics (step, message, file), step input/output inspector, and idempotent retry controls.
