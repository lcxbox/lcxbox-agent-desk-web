import { act, renderHook, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { AiAgentDelegationSnapshot, AiAgentSubAgentSummary, AiAgentSubAgentTask, PermissionRequestDto } from '@/services/types';
import { deskErrorCodeEnum } from '@/services/types';
import { tMock } from '@/test-utils/i18n-mock';
import { useAiAgentSubagents } from './use-ai-agent-subagents';
import type { PersistedSnapshot } from './use-ai-agent-chat';
import { fullSnapshotSections } from '@/test-utils/agent-snapshot';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
const subagent: AiAgentSubAgentSummary = { subagent_id: 'agent-1', child_session_id: 'child-1', name: 'Disk checker',
    device_refs: null, version: 3, unfinished_tasks: 1, active_turn: false, pending_question: false, pending_approval: true,
    waiting_device_ref: null, unread_tasks: 1, created_at: '2026-11-26T00:00:00Z', updated_at: '2026-11-26T00:00:01Z' };
const snapshot: AiAgentDelegationSnapshot = { parent_session_id: null, subagent_id: null, subagents: [subagent] };
const task = (id: string, state: AiAgentSubAgentTask['state'], ended_seq: number | null = null, owner_read = false): AiAgentSubAgentTask => ({
    task_id: id, subagent_id: 'agent-1', title: `Task ${id}`, details: 'Check the free space',
    acceptance_criteria: ['Report the free space'], state, result: state === 'done' ? { summary: '120 GB free', evidence_refs: [] } : null,
    revision: 2, ended_seq, owner_read, created_at: `2026-11-26T00:00:0${id.length}Z`, updated_at: '2026-11-26T00:00:02Z' });
const permission = { requestId: 'child-permission', inputRevision: 1, state: 'pending', items: [] } as unknown as PermissionRequestDto;
const child: PersistedSnapshot = { ...fullSnapshotSections(), sessionId: 'child-1', seq: 2, active: false, requestId: 'child-request',
    inputRevision: 1, controlRevision: 1, mainStopped: false, messages: [], permissionRequests: [permission],
    subagents: { parent_session_id: 'root-1', subagent_id: 'agent-1', subagents: [] } };
const ok = (data: unknown) => ({ ok: true, json: async () => ({ success: true, code: deskErrorCodeEnum.SUCCESS, data }) });
const props = { connection: 'device', conversation: 'owner-conversation', session: 'root-1',
    snapshot, connected: true, onChanged: vi.fn() };

function serve(tasks: AiAgentSubAgentTask[], overrides: (url: string, init?: RequestInit) => unknown = () => undefined) {
    const fetch = vi.fn(async (url: string, init?: RequestInit) => {
        const custom = overrides(url, init);
        if (custom) return custom;
        if (url.includes('/subagents/tasks?')) return ok({ items: tasks, next_cursor: null });
        if (url.endsWith('/subagents/read')) return ok(subagent);
        return ok(child);
    });
    vi.stubGlobal('fetch', fetch);
    return fetch;
}

describe('owner subagent tabs', () => {
    afterEach(() => { vi.unstubAllGlobals(); vi.clearAllMocks(); });

    it('opens a subagent with its own conversation and task list', async () => {
        const fetch = serve([task('a', 'in_progress')]);
        const { result, unmount } = renderHook(() => useAiAgentSubagents(props));
        expect(result.current.subagents).toEqual([subagent]);
        act(() => result.current.open(subagent));
        await waitFor(() => expect(result.current.detail?.permissionRequests).toEqual([permission]));
        expect(result.current.selected?.subagent_id).toBe('agent-1');
        expect(result.current.tasks.map(item => item.task_id)).toEqual(['a']);
        expect(fetch.mock.calls.map(([url]) => url)).toContain(
            '/api/my/ai-agent-session/subagents/tasks?connection=device&session=root-1&subagent_id=agent-1&limit=20&conversation=owner-conversation');
        expect(fetch.mock.calls.map(([url]) => url)).toContain('/api/my/ai-agent-session?connection=device&session=child-1');
        unmount();
    });

    it("rejects a conversation that is not this subagent's", async () => {
        serve([], url => url.startsWith('/api/my/ai-agent-session?')
            ? ok({ ...child, subagents: { parent_session_id: 'another-root', subagent_id: 'agent-1', subagents: [] } }) : undefined);
        const { result, unmount } = renderHook(() => useAiAgentSubagents(props));
        act(() => result.current.open(subagent));
        await waitFor(() => expect(result.current.error).toBe(tMock('pages.aiAgent.subagents.readFailed')));
        expect(result.current.detail).toBeNull();
        unmount();
    });

    it('marks only displayed unread ended tasks read, once', async () => {
        const fetch = serve([task('a', 'done', 4), task('already', 'done', 2, true), task('bb', 'todo')]);
        const { result, unmount } = renderHook(() => useAiAgentSubagents(props));
        act(() => result.current.open(subagent));
        await waitFor(() => expect(fetch.mock.calls.some(([url]) => url.endsWith('/subagents/read'))).toBe(true));
        const reads = fetch.mock.calls.filter(([url]) => url.endsWith('/subagents/read'));
        expect(reads).toHaveLength(1);
        expect(JSON.parse(reads[0][1]!.body as string)).toEqual({ connection: 'device', session: 'root-1',
            conversation: 'owner-conversation', subagent_id: 'agent-1', task_ids: ['a'] });
        await waitFor(() => expect(props.onChanged).toHaveBeenCalled());
        unmount();
    });

    it("cancels a task at its revision and does not cancel an ended one", async () => {
        const fetch = serve([task('a', 'in_progress')], url => url.endsWith('/subagents/tasks/cancel')
            ? ok({ task: { ...task('a', 'cancelled'), revision: 3 }, subagent_stopped: true }) : undefined);
        const { result, unmount } = renderHook(() => useAiAgentSubagents(props));
        act(() => result.current.open(subagent));
        await waitFor(() => expect(result.current.tasks).toHaveLength(1));
        await act(async () => { expect(await result.current.cancelTask(task('done', 'done', 1))).toBe(false); });
        await act(async () => { expect(await result.current.cancelTask(result.current.tasks[0])).toBe(true); });
        const cancel = fetch.mock.calls.find(([url]) => url.endsWith('/subagents/tasks/cancel'));
        expect(JSON.parse(cancel![1]!.body as string)).toMatchObject({ subagent_id: 'agent-1', task_id: 'a', expected_revision: 2 });
        expect(fetch.mock.calls.filter(([url]) => url.endsWith('/subagents/tasks/cancel'))).toHaveLength(1);
        expect(result.current.tasks[0]?.state).toBe('cancelled');
        expect(props.onChanged).toHaveBeenCalled();
        unmount();
    });

    it('caps markRead batches at 50 tasks and rolls back reported IDs on failure', async () => {
        const many = Array.from({ length: 55 }, (_, i) => task(`t-${String(i).padStart(2, '0')}`, 'done', i + 1));
        let failRead = true;
        const fetch = serve(many, url => url.endsWith('/subagents/read')
            ? (failRead ? { ok: true, json: async () => ({ success: false, code: 13, message: 'retry' }) } : ok(subagent))
            : undefined);
        const { result, unmount } = renderHook(() => useAiAgentSubagents(props));
        act(() => result.current.open(subagent));
        await waitFor(() => expect(fetch.mock.calls.some(([url]) => url.endsWith('/subagents/read'))).toBe(true));
        const firstRead = fetch.mock.calls.find(([url]) => url.endsWith('/subagents/read'));
        const firstIds = JSON.parse(firstRead![1]!.body as string).task_ids as string[];
        expect(firstIds).toHaveLength(50);
        failRead = false;
        // Re-opening after failure should allow retrying the same batch.
        await waitFor(() => expect(fetch.mock.calls.filter(([url]) => url.endsWith('/subagents/read'))).toHaveLength(1));
        act(() => { result.current.close(); });
        act(() => { result.current.open(subagent); });
        await waitFor(() => expect(fetch.mock.calls.filter(([url]) => url.endsWith('/subagents/read'))).toHaveLength(2));
        const secondRead = fetch.mock.calls.filter(([url]) => url.endsWith('/subagents/read'))[1];
        expect(JSON.parse(secondRead[1]!.body as string).task_ids).toEqual(firstIds);
        unmount();
    });

    it('deletes the subagent at its version and closes its tab', async () => {
        const fetch = serve([], url => url.endsWith('/subagents/delete') ? ok(true) : undefined);
        const { result, unmount } = renderHook(() => useAiAgentSubagents(props));
        act(() => result.current.open(subagent));
        await waitFor(() => expect(result.current.detail).not.toBeNull());
        await act(async () => { expect(await result.current.deleteSubagent()).toBe(true); });
        const removed = fetch.mock.calls.find(([url]) => url.endsWith('/subagents/delete'));
        expect(JSON.parse(removed![1]!.body as string)).toMatchObject({ subagent_id: 'agent-1', expected_version: 3 });
        expect(result.current.selected).toBeNull();
        unmount();
    });

    it('closes the tab when the server reports the subagent was deleted', async () => {
        serve([], url => url.includes('/subagents/tasks?') ? { ok: true, json: async () => ({ success: false,
            code: deskErrorCodeEnum.AI_AGENT_SUBAGENT_DELETED, message: 'The subagent was deleted' }) } : undefined);
        const { result, unmount } = renderHook(() => useAiAgentSubagents(props));
        act(() => result.current.open(subagent));
        await waitFor(() => expect(result.current.selected).toBeNull());
        expect(result.current.error).toBeNull();
        expect(props.onChanged).toHaveBeenCalled();
        unmount();
    });

    it('closes a tab whose subagent left the snapshot and resets on another conversation', async () => {
        serve([]);
        const { result, rerender, unmount } = renderHook(next => useAiAgentSubagents(next), { initialProps: props });
        act(() => result.current.open(subagent));
        await waitFor(() => expect(result.current.detail).not.toBeNull());
        rerender({ ...props, snapshot: { ...snapshot, subagents: [] } });
        expect(result.current.selected).toBeNull();
        rerender(props);
        act(() => result.current.open(subagent));
        rerender({ ...props, session: 'root-2' });
        expect(result.current.selected).toBeNull();
        unmount();
    });

    it('discards out-of-order child poll responses with a lower seq and resets watermark on switch', async () => {
        vi.useFakeTimers();
        try {
            let resolveStale!: (value: unknown) => void;
            let call = 0;
            const other: AiAgentSubAgentSummary = {
                ...subagent,
                subagent_id: 'agent-2',
                child_session_id: 'child-2',
                name: 'Other checker',
            };
            vi.stubGlobal('fetch', vi.fn(async (url: string) => {
                if (url.includes('/subagents/tasks?')) return ok({ items: [], next_cursor: null });
                if (url.endsWith('/subagents/read')) return ok(subagent);
                if (url.includes('session=child-2')) {
                    return ok({
                        ...child,
                        sessionId: 'child-2',
                        seq: 1,
                        subagents: { parent_session_id: 'root-1', subagent_id: 'agent-2', subagents: [] },
                    });
                }
                call += 1;
                if (call === 1) return ok({ ...child, seq: 5, requestId: 'req-5' });
                if (call === 2) {
                    return new Promise(resolve => { resolveStale = resolve; });
                }
                return ok({ ...child, seq: 8, requestId: 'req-8' });
            }));
            const { result, unmount } = renderHook(() => useAiAgentSubagents({
                ...props,
                snapshot: { ...snapshot, subagents: [subagent, other] },
            }));
            act(() => result.current.open(subagent));
            await act(async () => { await Promise.resolve(); await Promise.resolve(); });
            expect(result.current.detail?.seq).toBe(5);

            // Trigger poll #2 (will stay pending) and poll #3 (resolves immediately at seq 8).
            await act(async () => { vi.advanceTimersByTime(2_000); await Promise.resolve(); });
            await act(async () => { vi.advanceTimersByTime(2_000); await Promise.resolve(); await Promise.resolve(); });
            expect(result.current.detail?.seq).toBe(8);

            // Now resolve poll #2 with a stale seq 6 — must be discarded.
            await act(async () => {
                resolveStale(ok({ ...child, seq: 6, requestId: 'req-6-stale' }));
                await Promise.resolve();
                await Promise.resolve();
            });
            expect(result.current.detail?.seq).toBe(8);
            expect(result.current.detail?.requestId).toBe('req-8');

            // Switching to another subagent resets the watermark and accepts its seq 1.
            act(() => result.current.open(other));
            await act(async () => { await Promise.resolve(); await Promise.resolve(); });
            expect(result.current.detail?.sessionId).toBe('child-2');
            expect(result.current.detail?.seq).toBe(1);
            unmount();
        } finally {
            vi.useRealTimers();
        }
    });
});
