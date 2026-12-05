import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { MemoryRouter } from 'react-router-dom';
import { PeriodicResumeReceipts } from './periodic-receipt';
import { formatTime } from './time';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
afterEach(cleanup);
const id = '12345678-1234-1234-1234-123456789abc';
const receipt = { schedule_id: id, kind: 'conversation_resume', state: 'active', awaiting_decision: false,
    rule: { kind: 'interval', every_seconds: 7200, anchor_at: '2026-12-01T00:05:00Z' }, until: { max_runs: 3, end_at: '2026-12-02T00:00:00Z' },
    next_run_at_utc_ms: Date.parse('2026-12-01T00:05:00Z') };
const tool = { callId: 'call', name: 'request_scheduled_task', status: 'ok' as const, argumentsJson: '{}', output: JSON.stringify(receipt) };

it('shows the creation rule of an enabled periodic resume once and links to the conversation tasks', () => {
    const { rerender } = render(<MemoryRouter><PeriodicResumeReceipts tools={[tool, { ...tool, callId: 'again' }]} /></MemoryRouter>);
    const zone = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
    expect(screen.getAllByRole('article')).toHaveLength(1);
    expect(screen.getByText('Recurring conversation timer enabled')).toBeInTheDocument();
    expect(screen.getByText('Every 2 hours')).toBeInTheDocument();
    expect(screen.getByText('At most 3 runs')).toBeInTheDocument();
    expect(screen.getByText(`Ends: ${formatTime('2026-12-02T00:00:00Z', zone, 'en-US')}`)).toBeInTheDocument();
    expect(screen.getByText(`First run: ${formatTime('2026-12-01T00:05:00Z', zone, 'en-US')}`)).toBeInTheDocument();
    expect(screen.getByRole('link', { name: 'View task' })).toHaveAttribute('href', '/schedules?kind=conversation_resume');
    // The receipt stays after later turns replace the tool list.
    rerender(<MemoryRouter><PeriodicResumeReceipts tools={[]} /></MemoryRouter>);
    expect(screen.getAllByRole('article')).toHaveLength(1);
});

it('renders nothing for one-shot timers and proposals', () => {
    const { until: _, ...once } = receipt;
    render(<MemoryRouter><PeriodicResumeReceipts tools={[{ ...tool, output: JSON.stringify({ ...once, rule: { kind: 'once', at: '2026-12-01T00:05:00Z' } }) },
        { ...tool, output: JSON.stringify({ ...receipt, kind: 'fresh_task', state: 'pending_review', awaiting_decision: true }) }]} /></MemoryRouter>);
    expect(screen.queryByRole('article')).toBeNull();
});
