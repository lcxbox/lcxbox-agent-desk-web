import { afterEach, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { SessionCache } from './session-cache';
import { apiFixture, recordFixture } from './test-fixtures';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then((module) => module.reactI18nextMock()));
afterEach(cleanup);

it('keeps a weighted session summary, distinguishes zero from missing and resets pagination on filter changes', async () => {
    const api = apiFixture();
    const anchor = { ...recordFixture(), kind: 'call', loading_mode: 'native' };
    const from = '2026-12-15T00:00:00Z';
    const to = '2026-12-15T01:00:00Z';
    const session = vi.spyOn(api, 'sessionCache').mockImplementation(async (_id, query) => ({
        from, to, partial: true, available_from: from, received_before: to,
        next_cursor: query.cursor ? null : 'page2',
        records: [{ ...anchor, cache_hit_rate: query.cursor ? null : 0, cache_pair_status: query.cursor ? 'missing' : 'paired' }],
        summary: { hit_rate: 0.19, paired: 3, returned: 4, calls: 4, missing: 1, zero_input: 0, estimated_pairs: 0,
            cache_read: '190', total_input: '1000', uncached_input: '810' },
    }));
    render(<QueryClientProvider client={new QueryClient()}><SessionCache scope={['test']} anchor={anchor} api={api}
        from={from} to={to} select={vi.fn()} revoke={vi.fn()}/></QueryClientProvider>);
    expect(session).not.toHaveBeenCalled();
    fireEvent.click(screen.getByText('Session cache hit rate'));
    expect(await screen.findByText('0.00%', { selector: 'strong' })).toBeTruthy();
    expect(screen.getByText('19.00%')).toBeTruthy();
    fireEvent.click(screen.getByText('Next page'));
    expect(await screen.findByText('Missing usage', { selector: 'p' })).toBeTruthy();
    expect(screen.queryByText('0.00%')).toBeNull();
    expect(screen.getByText('19.00%')).toBeTruthy();
    fireEvent.click(screen.getByRole('checkbox', {name: /Native tool loading/}));
    await waitFor(() => expect(session).toHaveBeenLastCalledWith(anchor.id,
        expect.objectContaining({ from, to, loading_mode: 'native', cursor: undefined }), expect.any(AbortSignal)));
});

it('drops the parent selection when the session request loses access', async () => {
    const api = apiFixture();
    vi.spyOn(api, 'sessionCache').mockRejectedValue({ fixtureAccessDenied: true });
    const revoke = vi.fn();
    render(<QueryClientProvider client={new QueryClient()}><SessionCache scope={['test']} anchor={recordFixture()} api={api}
        from="2026-12-15T00:00:00Z" to="2026-12-15T01:00:00Z" select={vi.fn()} revoke={revoke}/></QueryClientProvider>);
    fireEvent.click(screen.getByText('Session cache hit rate'));
    await waitFor(() => expect(revoke).toHaveBeenCalledOnce());
});
