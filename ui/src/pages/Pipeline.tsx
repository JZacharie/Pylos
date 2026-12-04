import { useState, useMemo } from 'react'
import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import {
  pipelineApi,
  getErrorMessage,
  type PipelineRun,
  type PipelineStep,
} from '../lib/api'
import {
  Workflow,
  RefreshCw,
  CheckCircle2,
  XCircle,
  Clock,
  Loader2,
  RotateCcw,
  Search,
  FileCode2,
  AlertTriangle,
  ChevronRight,
  Activity,
  Gauge,
  WifiOff,
} from 'lucide-react'

const STATUS_FILTERS = [
  { label: 'All', value: '' },
  { label: 'Failed', value: 'failed' },
  { label: 'Running', value: 'running' },
  { label: 'Completed', value: 'completed' },
  { label: 'Pending', value: 'pending' },
]

function normalizeStatus(status?: string): string {
  return (status || 'unknown').toLowerCase()
}

function statusBadge(status?: string) {
  const s = normalizeStatus(status)
  if (s === 'completed' || s === 'success' || s === 'ok') {
    return {
      cls: 'bg-emerald-500/15 text-emerald-400 border-emerald-500/30',
      dot: 'bg-emerald-400',
      Icon: CheckCircle2,
    }
  }
  if (s === 'failed' || s === 'error') {
    return {
      cls: 'bg-red-500/15 text-red-400 border-red-500/30',
      dot: 'bg-red-400',
      Icon: XCircle,
    }
  }
  if (s === 'running' || s === 'retrying' || s === 'in_progress') {
    return {
      cls: 'bg-blue-500/15 text-blue-400 border-blue-500/30',
      dot: 'bg-blue-400 animate-pulse',
      Icon: Loader2,
    }
  }
  return {
    cls: 'bg-zinc-500/15 text-zinc-400 border-zinc-500/30',
    dot: 'bg-zinc-400',
    Icon: Clock,
  }
}

function formatDuration(ms?: number): string {
  if (ms === undefined || ms === null) return '—'
  if (ms < 1000) return `${Math.round(ms)}ms`
  return `${(ms / 1000).toFixed(2)}s`
}

function formatJson(val: unknown): string {
  if (val === undefined || val === null) return '—'
  if (typeof val === 'string') return val
  try {
    return JSON.stringify(val, null, 2)
  } catch {
    return String(val)
  }
}

export default function Pipeline() {
  const queryClient = useQueryClient()
  const [statusFilter, setStatusFilter] = useState('')
  const [searchQuery, setSearchQuery] = useState('')
  const [selectedRunId, setSelectedRunId] = useState<string | null>(null)
  const [selectedStepName, setSelectedStepName] = useState<string | null>(null)
  const [retryReason, setRetryReason] = useState('')
  const [autoRefresh, setAutoRefresh] = useState(true)
  const [actionBanner, setActionBanner] = useState<{ type: 'success' | 'error'; text: string } | null>(null)

  const healthQuery = useQuery({
    queryKey: ['pipeline-health'],
    queryFn: () => pipelineApi.health(),
    refetchInterval: autoRefresh ? 15_000 : false,
  })

  const isReachable = healthQuery.data?.reachable === true

  const statsQuery = useQuery({
    queryKey: ['pipeline-stats'],
    queryFn: () => pipelineApi.stats(),
    enabled: isReachable,
    refetchInterval: autoRefresh ? 10_000 : false,
  })

  const runsQuery = useQuery({
    queryKey: ['pipeline-runs', statusFilter, searchQuery],
    queryFn: () =>
      pipelineApi.runs({
        status: statusFilter || undefined,
        search: searchQuery.trim() || undefined,
        limit: 50,
      }),
    enabled: isReachable,
    refetchInterval: autoRefresh ? 10_000 : false,
  })

  const runs: PipelineRun[] = useMemo(() => runsQuery.data?.runs ?? [], [runsQuery.data])

  const effectiveRunId = selectedRunId ?? runs[0]?.id ?? null

  const runDetailQuery = useQuery({
    queryKey: ['pipeline-run', effectiveRunId],
    queryFn: () => pipelineApi.run(effectiveRunId as string),
    enabled: isReachable && !!effectiveRunId,
    refetchInterval: autoRefresh ? 10_000 : false,
  })

  const activeRun: PipelineRun | undefined =
    runDetailQuery.data ?? runs.find(r => r.id === effectiveRunId)

  const steps: PipelineStep[] = activeRun?.steps ?? []
  const activeStep: PipelineStep | undefined =
    steps.find(s => s.name === selectedStepName) ??
    steps.find(s => normalizeStatus(s.status) === 'failed') ??
    steps[0]

  const retryMutation = useMutation({
    mutationFn: (vars: { runId: string; step?: string; reason?: string }) =>
      pipelineApi.retry({
        run_id: vars.runId,
        step: vars.step,
        reason: vars.reason?.trim() || undefined,
      }),
    onSuccess: (res) => {
      setActionBanner({
        type: 'success',
        text: `Retry queued for run ${res.run_id}${res.step ? ` (step: ${res.step})` : ''}.`,
      })
      setRetryReason('')
      queryClient.invalidateQueries({ queryKey: ['pipeline-runs'] })
      queryClient.invalidateQueries({ queryKey: ['pipeline-run', res.run_id] })
      queryClient.invalidateQueries({ queryKey: ['pipeline-stats'] })
    },
    onError: (err) => {
      setActionBanner({
        type: 'error',
        text: getErrorMessage(err, 'Failed to trigger pipeline retry'),
      })
    },
  })

  const health = healthQuery.data
  const stats = statsQuery.data
  const successRatePct =
    stats?.success_rate !== undefined
      ? `${(stats.success_rate <= 1 ? stats.success_rate * 100 : stats.success_rate).toFixed(1)}%`
      : '—'

  const failingStep =
    activeRun?.error?.step ||
    steps.find(s => normalizeStatus(s.status) === 'failed')?.name
  const failingMessage =
    activeRun?.error?.message ||
    steps.find(s => normalizeStatus(s.status) === 'failed')?.error_message
  const failingFile =
    activeRun?.error?.file ||
    steps.find(s => normalizeStatus(s.status) === 'failed')?.file ||
    activeRun?.file ||
    activeRun?.file_path

  return (
    <div className="p-6 max-w-7xl mx-auto space-y-6">
      {/* Header */}
      <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
        <div>
          <div className="flex items-center gap-2.5">
            <Workflow className="text-blue-400" size={24} />
            <h1 className="text-2xl font-bold text-white">Mnemosyne Pipeline</h1>
            {health && (
              <span
                className={`text-xs px-2.5 py-0.5 rounded-full border font-medium ${
                  health.reachable
                    ? 'bg-emerald-500/15 text-emerald-400 border-emerald-500/30'
                    : health.configured
                      ? 'bg-amber-500/15 text-amber-400 border-amber-500/30'
                      : 'bg-zinc-500/15 text-zinc-400 border-zinc-500/30'
                }`}
              >
                {health.reachable
                  ? 'Connected'
                  : health.configured
                    ? 'Unreachable'
                    : 'Unconfigured'}
              </span>
            )}
          </div>
          <p className="text-sm text-zinc-400 mt-1">
            Step-by-step execution observability &amp; idempotent remediation for Rust ingestion pipelines.
          </p>
        </div>

        <div className="flex items-center gap-2">
          <button
            type="button"
            onClick={() => setAutoRefresh(v => !v)}
            className={`px-3 py-1.5 rounded-lg text-xs font-medium border transition-colors ${
              autoRefresh
                ? 'bg-blue-500/15 text-blue-300 border-blue-500/30'
                : 'bg-zinc-900 text-zinc-400 border-zinc-800 hover:text-zinc-200'
            }`}
          >
            Auto-refresh: {autoRefresh ? 'ON' : 'OFF'}
          </button>
          <button
            type="button"
            onClick={() => {
              healthQuery.refetch()
              runsQuery.refetch()
              statsQuery.refetch()
              if (effectiveRunId) runDetailQuery.refetch()
            }}
            className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-zinc-900 border border-zinc-800 text-xs text-zinc-300 hover:bg-zinc-800 transition-colors"
          >
            <RefreshCw size={14} />
            Refresh
          </button>
        </div>
      </div>

      {/* Action feedback */}
      {actionBanner && (
        <div
          className={`flex items-center justify-between px-4 py-3 rounded-xl border text-sm ${
            actionBanner.type === 'success'
              ? 'bg-emerald-500/10 border-emerald-500/30 text-emerald-300'
              : 'bg-red-500/10 border-red-500/30 text-red-300'
          }`}
        >
          <span>{actionBanner.text}</span>
          <button
            type="button"
            onClick={() => setActionBanner(null)}
            className="text-xs opacity-75 hover:opacity-100 ml-4"
          >
            Dismiss
          </button>
        </div>
      )}

      {/* Degraded / Unconfigured Banner */}
      {health && !health.reachable && (
        <div className="bg-zinc-900 border border-amber-500/30 rounded-xl p-5 flex items-start gap-4">
          <div className="p-2.5 rounded-lg bg-amber-500/10 text-amber-400 shrink-0">
            <WifiOff size={20} />
          </div>
          <div className="space-y-1">
            <h2 className="text-sm font-semibold text-white">
              {health.configured
                ? 'Mnemosyne pipeline service is unreachable'
                : 'Mnemosyne integration is not configured'}
            </h2>
            <p className="text-xs text-zinc-400">
              {health.configured
                ? `Pylos could not reach ${health.upstream_url}. Verify the Mnemosyne deployment and network policy.`
                : 'Set MNEMOSYNE_URL (and optionally MNEMOSYNE_API_KEY) on the Pylos backend to enable pipeline observability.'}
            </p>
            {health.error && (
              <p className="text-xs font-mono text-amber-300/80 pt-1">{health.error}</p>
            )}
          </div>
        </div>
      )}

      {/* KPI Strip */}
      <div className="grid grid-cols-2 lg:grid-cols-4 gap-4">
        <div className="bg-zinc-900 rounded-xl border border-zinc-800 p-4 flex items-center gap-3">
          <div className="p-2.5 rounded-lg bg-blue-500/10 text-blue-400">
            <Activity size={20} />
          </div>
          <div>
            <div className="text-2xl font-bold text-white">
              {stats?.total_runs !== undefined ? stats.total_runs.toLocaleString() : '—'}
            </div>
            <div className="text-xs text-zinc-500">Total Runs</div>
          </div>
        </div>

        <div className="bg-zinc-900 rounded-xl border border-zinc-800 p-4 flex items-center gap-3">
          <div className="p-2.5 rounded-lg bg-emerald-500/10 text-emerald-400">
            <CheckCircle2 size={20} />
          </div>
          <div>
            <div className="text-2xl font-bold text-white">{successRatePct}</div>
            <div className="text-xs text-zinc-500">Success Rate</div>
          </div>
        </div>

        <div className="bg-zinc-900 rounded-xl border border-zinc-800 p-4 flex items-center gap-3">
          <div className="p-2.5 rounded-lg bg-red-500/10 text-red-400">
            <XCircle size={20} />
          </div>
          <div>
            <div className="text-2xl font-bold text-white">
              {stats?.failed_runs !== undefined ? stats.failed_runs.toLocaleString() : '—'}
            </div>
            <div className="text-xs text-zinc-500">Failed Runs</div>
          </div>
        </div>

        <div className="bg-zinc-900 rounded-xl border border-zinc-800 p-4 flex items-center gap-3">
          <div className="p-2.5 rounded-lg bg-purple-500/10 text-purple-400">
            <Gauge size={20} />
          </div>
          <div>
            <div className="text-2xl font-bold text-white">
              {formatDuration(stats?.avg_duration_ms)}
            </div>
            <div className="text-xs text-zinc-500">Avg Duration</div>
          </div>
        </div>
      </div>

      {/* Master-Detail Workspace (zparse.io inspired) */}
      {isReachable && (
        <div className="grid grid-cols-1 lg:grid-cols-12 gap-6">
          {/* Left: Runs List */}
          <div className="lg:col-span-5 bg-zinc-900 rounded-xl border border-zinc-800 flex flex-col overflow-hidden">
            <div className="p-4 border-b border-zinc-800 space-y-3">
              <div className="relative">
                <Search
                  size={15}
                  className="absolute left-3 top-1/2 -translate-y-1/2 text-zinc-500"
                />
                <input
                  type="text"
                  value={searchQuery}
                  onChange={e => setSearchQuery(e.target.value)}
                  placeholder="Search run ID, file, pipeline..."
                  className="w-full pl-9 pr-3 py-2 bg-zinc-950 border border-zinc-800 rounded-lg text-xs text-zinc-200 placeholder-zinc-500 focus:outline-none focus:border-blue-500"
                />
              </div>
              <div className="flex flex-wrap gap-1.5">
                {STATUS_FILTERS.map(f => (
                  <button
                    key={f.label}
                    type="button"
                    onClick={() => setStatusFilter(f.value)}
                    className={`px-2.5 py-1 rounded-md text-xs font-medium transition-colors ${
                      statusFilter === f.value
                        ? 'bg-blue-600 text-white'
                        : 'bg-zinc-950 text-zinc-400 hover:text-zinc-200 border border-zinc-800'
                    }`}
                  >
                    {f.label}
                  </button>
                ))}
              </div>
            </div>

            <div className="divide-y divide-zinc-800/70 max-h-[600px] overflow-y-auto">
              {runsQuery.isLoading ? (
                <div className="p-8 text-center text-xs text-zinc-500">Loading pipeline runs...</div>
              ) : runs.length === 0 ? (
                <div className="p-8 text-center text-xs text-zinc-500">No pipeline runs found.</div>
              ) : (
                runs.map(run => {
                  const badge = statusBadge(run.status)
                  const isSelected = run.id === effectiveRunId
                  const fileLabel = run.file || run.file_path || run.pipeline || run.pipeline_name || '—'
                  return (
                    <button
                      key={run.id}
                      type="button"
                      onClick={() => {
                        setSelectedRunId(run.id)
                        setSelectedStepName(null)
                      }}
                      className={`w-full text-left p-3.5 transition-colors flex flex-col gap-2 ${
                        isSelected ? 'bg-zinc-800/70' : 'hover:bg-zinc-800/30'
                      }`}
                    >
                      <div className="flex items-center justify-between gap-2">
                        <div className="flex items-center gap-2 min-w-0">
                          <span className={`w-2 h-2 rounded-full shrink-0 ${badge.dot}`} />
                          <span className="font-mono text-xs font-semibold text-white truncate">
                            {run.id}
                          </span>
                        </div>
                        <span className="text-[11px] text-zinc-500 shrink-0">
                          {formatDuration(run.duration_ms)}
                        </span>
                      </div>

                      <div className="text-xs text-zinc-400 truncate flex items-center gap-1.5">
                        <FileCode2 size={13} className="text-zinc-500 shrink-0" />
                        <span className="truncate">{fileLabel}</span>
                      </div>

                      {/* Mini zparse.io step dots */}
                      {run.steps && run.steps.length > 0 && (
                        <div className="flex items-center gap-1 pt-0.5">
                          {run.steps.map((st, idx) => {
                            const stBadge = statusBadge(st.status)
                            return (
                              <span
                                key={`${st.name}-${idx}`}
                                title={`${st.name}: ${st.status}`}
                                className={`h-1.5 flex-1 rounded-full ${stBadge.dot.replace(' animate-pulse', '')}`}
                              />
                            )
                          })}
                        </div>
                      )}
                    </button>
                  )
                })
              )}
            </div>
          </div>

          {/* Right: Run Detail & Step Inspector */}
          <div className="lg:col-span-7 bg-zinc-900 rounded-xl border border-zinc-800 p-5 space-y-5">
            {!activeRun ? (
              <div className="h-64 flex items-center justify-center text-sm text-zinc-500">
                Select a pipeline run to inspect its execution steps.
              </div>
            ) : (
              <>
                {/* Run Detail Header */}
                <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-3 pb-4 border-b border-zinc-800">
                  <div className="space-y-1 min-w-0">
                    <div className="flex items-center gap-2.5 flex-wrap">
                      <span className="font-mono text-base font-bold text-white">
                        {activeRun.id}
                      </span>
                      <span
                        className={`text-xs px-2 py-0.5 rounded-full border font-medium ${
                          statusBadge(activeRun.status).cls
                        }`}
                      >
                        {activeRun.status}
                      </span>
                      {(activeRun.pipeline || activeRun.pipeline_name) && (
                        <span className="text-xs px-2 py-0.5 rounded bg-zinc-800 text-zinc-300">
                          {activeRun.pipeline || activeRun.pipeline_name}
                        </span>
                      )}
                    </div>
                    {(activeRun.file || activeRun.file_path) && (
                      <div className="text-xs font-mono text-zinc-400 truncate">
                        {activeRun.file || activeRun.file_path}
                      </div>
                    )}
                  </div>

                  <button
                    type="button"
                    disabled={retryMutation.isPending}
                    onClick={() =>
                      retryMutation.mutate({
                        runId: activeRun.id,
                        reason: retryReason,
                      })
                    }
                    className="flex items-center gap-1.5 px-3.5 py-2 rounded-lg bg-blue-600 hover:bg-blue-500 disabled:opacity-50 text-white text-xs font-semibold transition-colors shrink-0"
                  >
                    <RotateCcw size={14} />
                    {retryMutation.isPending ? 'Retrying...' : 'Retry Run'}
                  </button>
                </div>

                {/* Failure Diagnostics Box */}
                {(activeRun.error || failingMessage) && (
                  <div className="bg-red-500/10 border border-red-500/30 rounded-xl p-4 space-y-1.5">
                    <div className="flex items-center gap-2 text-xs font-semibold text-red-400">
                      <AlertTriangle size={15} />
                      <span>
                        Failed at step:{' '}
                        <span className="font-mono text-red-300">{failingStep || 'unknown'}</span>
                      </span>
                    </div>
                    {failingMessage && (
                      <div className="text-xs font-mono text-red-200 break-words">
                        {failingMessage}
                      </div>
                    )}
                    {failingFile && (
                      <div className="text-xs font-mono text-red-300/80">
                        File: {failingFile}
                      </div>
                    )}
                  </div>
                )}

                {/* Visual Step Pipeline (zparse.io style) */}
                <div className="space-y-2.5">
                  <h3 className="text-xs font-semibold uppercase tracking-wider text-zinc-400">
                    Execution Steps
                  </h3>
                  {steps.length === 0 ? (
                    <div className="text-xs text-zinc-500 py-3">
                      No step breakdown recorded for this run.
                    </div>
                  ) : (
                    <div className="flex flex-wrap items-center gap-2">
                      {steps.map((step, idx) => {
                        const sb = statusBadge(step.status)
                        const StepIcon = sb.Icon
                        const selected = activeStep?.name === step.name
                        return (
                          <div key={`${step.name}-${idx}`} className="flex items-center gap-2">
                            <button
                              type="button"
                              onClick={() => setSelectedStepName(step.name)}
                              className={`flex items-center gap-2 px-3 py-2 rounded-lg border text-xs transition-all ${
                                selected
                                  ? 'border-blue-500 bg-blue-500/10 text-white'
                                  : 'border-zinc-800 bg-zinc-950 text-zinc-300 hover:border-zinc-700'
                              }`}
                            >
                              <StepIcon size={14} className={sb.cls.split(' ')[1]} />
                              <span className="font-mono font-medium">{step.name}</span>
                              <span className="text-[11px] text-zinc-500">
                                {formatDuration(step.duration_ms)}
                              </span>
                            </button>
                            {idx < steps.length - 1 && (
                              <ChevronRight size={14} className="text-zinc-600 shrink-0" />
                            )}
                          </div>
                        )
                      })}
                    </div>
                  )}
                </div>

                {/* Selected Step Inspector & Targeted Retry */}
                {activeStep && (
                  <div className="bg-zinc-950 rounded-xl border border-zinc-800 p-4 space-y-4">
                    <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-3">
                      <div>
                        <div className="text-xs font-semibold text-white font-mono">
                          Step: {activeStep.name}
                        </div>
                        <div className="text-[11px] text-zinc-500">
                          Status: {activeStep.status} · Duration: {formatDuration(activeStep.duration_ms)}
                        </div>
                      </div>
                      <button
                        type="button"
                        disabled={retryMutation.isPending}
                        onClick={() =>
                          retryMutation.mutate({
                            runId: activeRun.id,
                            step: activeStep.name,
                            reason: retryReason,
                          })
                        }
                        className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-zinc-800 hover:bg-zinc-700 disabled:opacity-50 text-xs text-zinc-200 font-medium transition-colors"
                      >
                        <RotateCcw size={13} />
                        Retry from {activeStep.name}
                      </button>
                    </div>

                    <div>
                      <label className="block text-[11px] text-zinc-500 mb-1">
                        Audit reason (optional)
                      </label>
                      <input
                        type="text"
                        value={retryReason}
                        onChange={e => setRetryReason(e.target.value)}
                        placeholder="e.g. Fixed parser edge case, re-ingesting document"
                        className="w-full px-3 py-1.5 bg-zinc-900 border border-zinc-800 rounded-lg text-xs text-zinc-200 placeholder-zinc-600 focus:outline-none focus:border-blue-500"
                      />
                    </div>

                    <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
                      <div>
                        <div className="text-[11px] font-semibold text-zinc-400 mb-1">Input</div>
                        <pre className="p-2.5 rounded-lg bg-zinc-900 border border-zinc-800 text-[11px] font-mono text-zinc-300 overflow-x-auto max-h-40">
                          {formatJson(activeStep.input)}
                        </pre>
                      </div>
                      <div>
                        <div className="text-[11px] font-semibold text-zinc-400 mb-1">Output</div>
                        <pre className="p-2.5 rounded-lg bg-zinc-900 border border-zinc-800 text-[11px] font-mono text-zinc-300 overflow-x-auto max-h-40">
                          {formatJson(activeStep.output)}
                        </pre>
                      </div>
                    </div>
                  </div>
                )}
              </>
            )}
          </div>
        </div>
      )}
    </div>
  )
}
