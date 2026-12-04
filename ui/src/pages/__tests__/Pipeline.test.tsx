import { describe, it, expect, vi, beforeEach } from 'vitest'
import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import Pipeline from '../Pipeline'
import { pipelineApi } from '../../lib/api'

vi.mock('../../lib/api', () => ({
  pipelineApi: {
    health: vi.fn(),
    stats: vi.fn(),
    runs: vi.fn(),
    run: vi.fn(),
    retry: vi.fn(),
  },
  getErrorMessage: (e: unknown) => String(e),
}))

describe('Pipeline observability page', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  it('renders runs, failure diagnostics, step inspector, and triggers retry', async () => {
    vi.mocked(pipelineApi.health).mockResolvedValue({
      configured: true,
      reachable: true,
      status: 'ok',
      upstream_url: 'http://mnemosyne:8080',
    })
    vi.mocked(pipelineApi.stats).mockResolvedValue({
      total_runs: 42,
      completed_runs: 38,
      failed_runs: 4,
      success_rate: 0.905,
      avg_duration_ms: 650,
    })
    const sampleRun = {
      id: 'run-99',
      pipeline: 'rust-ingest',
      status: 'failed',
      file: 'crates/core/src/lexer.rs',
      duration_ms: 910,
      error: {
        step: 'tokenize',
        message: 'unterminated string literal',
        file: 'crates/core/src/lexer.rs',
      },
      steps: [
        { name: 'ingest', status: 'completed', duration_ms: 110, input: { path: 'lexer.rs' }, output: { bytes: 1024 } },
        { name: 'tokenize', status: 'failed', duration_ms: 800, error_message: 'unterminated string literal', file: 'crates/core/src/lexer.rs' },
      ],
    }
    vi.mocked(pipelineApi.runs).mockResolvedValue({ runs: [sampleRun], total: 1 })
    vi.mocked(pipelineApi.run).mockResolvedValue(sampleRun)
    vi.mocked(pipelineApi.retry).mockResolvedValue({
      status: 'queued',
      run_id: 'run-99',
      step: 'tokenize',
      attempt: 1,
    })

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={qc}>
        <Pipeline />
      </QueryClientProvider>,
    )

    expect(await screen.findByText('Connected')).toBeInTheDocument()
    expect(await screen.findByText('42')).toBeInTheDocument()
    expect(await screen.findByText('unterminated string literal')).toBeInTheDocument()
    expect(await screen.findByText(/File: crates\/core\/src\/lexer\.rs/)).toBeInTheDocument()

    const retryBtn = screen.getByRole('button', { name: /Retry from tokenize/i })
    fireEvent.click(retryBtn)

    await waitFor(() => {
      expect(pipelineApi.retry).toHaveBeenCalledWith({
        run_id: 'run-99',
        step: 'tokenize',
        reason: undefined,
      })
    })
    expect(await screen.findByText(/Retry queued for run run-99/)).toBeInTheDocument()
  })

  it('renders graceful degradation banner when Mnemosyne is unconfigured', async () => {
    vi.mocked(pipelineApi.health).mockResolvedValue({
      configured: false,
      reachable: false,
      status: 'unconfigured',
    })

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={qc}>
        <Pipeline />
      </QueryClientProvider>,
    )

    expect(await screen.findByText('Unconfigured')).toBeInTheDocument()
    expect(await screen.findByText('Mnemosyne integration is not configured')).toBeInTheDocument()
  })
})
