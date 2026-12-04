# Runbook: Mnemosyne Pipeline Observability

## 1. `MNEMOSYNE_UNCONFIGURED` (`status: unconfigured`)
**Means:** `MNEMOSYNE_URL` is not set on the `pylos` backend container.
**First check:** Verify `MNEMOSYNE_URL` in the Deployment environment or Helm values (`mnemosyne.url`).
**Action:** Set `MNEMOSYNE_URL=http://mnemosyne.mnemosyne.svc.cluster.local:8080` (and `MNEMOSYNE_API_KEY` if Mnemosyne requires auth) and roll the deployment.

## 2. `MNEMOSYNE_UNAVAILABLE` (`status: unreachable` / 503)
**Means:** Pylos cannot connect to `MNEMOSYNE_URL` or the request timed out (`MNEMOSYNE_TIMEOUT_SECS`, default 15s).
**First check:**
- `kubectl get pods -n mnemosyne`
- Check Prometheus metric `pylos_pipeline_requests_total{outcome="unreachable"}` and `pylos_pipeline_request_duration_seconds`.
- Verify Kubernetes `NetworkPolicy` allows egress from `pylos` to `mnemosyne:8080`.
**Escalate to:** Platform / Section 9 on-call if Mnemosyne pods are CrashLooping or NetworkPolicy blocks traffic.

## 3. High Pipeline Retry Error Rate
**Means:** Admin retries via `/api/pipeline/retry` are failing upstream (`pylos_pipeline_retries_total{outcome="error"}`).
**First check:** Inspect Pylos structured logs for `event="pipeline_retry" outcome="error"` and check Mnemosyne logs in `mnemosyne` namespace.
**Escalate to:** Mnemosyne maintainer if upstream returns 5xx (`MNEMOSYNE_UPSTREAM_ERROR`).
