import { act, renderHook, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
    SIGNALING_TYPE_CODE_ERROR,
    SIGNALING_TYPE_CODE_ASK_AI_AGENT,
    SIGNALING_TYPE_CODE_CONTROL_EXECUTION,
    SIGNALING_TYPE_CODE_AI_AGENT_CONTEXT_UPDATED,
    SIGNALING_TYPE_CODE_AI_AGENT_OBJECT_CONTEXT_UPDATED,
    SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED,
    SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
    SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
    SIGNALING_TYPE_CODE_SELECT_AI_AGENT_SESSION,
    SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_CONTEXT,
    SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
    SIGNALING_TYPE_CODE_QUERY_COMPUTER_ACTION_TURN,
    SIGNALING_TYPE_CODE_COMPUTER_ACTION_TURN_STATUS,
    SIGNALING_TYPE_CODE_REQUEST_DOCUMENT_PREVIEW_PAGE,
    SIGNALING_TYPE_CODE_DOCUMENT_PREVIEW_PAGE_UPDATED,
} from './constants';
import type { SignalingSubscriber } from './use-desk-signaling';
import { projectPersistedSnapshot, useAiAgentChat } from './use-ai-agent-chat';
import { ownerPendingDirectories } from './agent-decision-receipt';
import { deskErrorCodeEnum } from '@/services/types';
import { fullSnapshotSections } from '@/test-utils/agent-snapshot';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
const toastHarness = vi.hoisted(() => ({ toast: vi.fn() }));
vi.mock('@/hooks/use-toast', () => ({ useToast: () => ({ toast: toastHarness.toast }) }));

const snapshotFields = { controlRevision: 1, inputRevision: 1, mainStopped: false,
    subagents: { subagents: [], parent_session_id: null, subagent_id: null }, ...fullSnapshotSections() };

function stubSnapshotFetch<Args extends unknown[]>(fetchSnapshot: (...args: Args) => unknown) {
    vi.stubGlobal('fetch', (...args: Args) => String(args[0]).includes('/ai-agent-session/requests?')
        ? Promise.resolve({ ok: true, json: async () => ({ success: true, data: { sessionId: 'session', items: [] } }) })
        : fetchSnapshot(...args));
}

function expectRetry(next: unknown[], original: unknown[]) {
    expect(next.slice(0, 3)).toEqual(original.slice(0, 3));
    expect(next[3]).toEqual(expect.any(String));
    expect(next[3]).not.toBe(original[3]);
}

function hostRetryHarness() {
    let listener: SignalingSubscriber | undefined;
    const subscribe = (handler: SignalingSubscriber) => {
        listener = handler;
        return () => { listener = undefined; };
    };
    return { subscribe, retry: async (id: string) => {
        vi.useFakeTimers();
        try {
            stubSnapshotFetch(async () => ({ ok: true, json: async () => ({ data: null }) }));
            act(() => listener?.({ request_id: id, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
                signaling_data: { request_id: id, seq: 0, kind: 'error',
                    error: { message: 'retry', error_code: deskErrorCodeEnum.ACTION_NEED_RETRY, retryable: true } } }));
            await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
        } finally { vi.useRealTimers(); }
    } };
}

describe('useAiAgentChat', () => {
    it('uses ordinary input IDs, binds desktop input to this epoch, and never replays into a new one', async () => {
        const host = hostRetryHarness();
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, request?: string) => request!);
        const source = { controller_connection_id: 'ctrl', connection_epoch: 'old' };
        const { result, rerender } = renderHook(({ desktopSource }) => useAiAgentChat({
            deskId: 'remote', subscribe: host.subscribe, sendMessage, desktopSource,
        }), { initialProps: { desktopSource: source } });
        const submission = { conversation: result.current.ensureConversation(), message: 'client-message',
            desktop: { ...source, execution_scope: 'explain_only' as const, mode_revision: 4, control_revision: 7, frame_ref_id: 'frame-id' } };
        const ask = (ids: string[]) => result.current.start('Describe', 'en', ids, false, null, [], undefined,
            [], [], [], [], null, undefined, [], [], undefined, submission);
        act(() => {
            expect(result.current.start('Without source')).toBe(false);
            expect(ask(['desktop.capture.screen'])).toBe(false);
            expect(ask([])).toBe(true);
        });
        const payload = sendMessage.mock.calls[0][1];
        expect(payload).toMatchObject({ conversation_id: submission.conversation, client_message_id: submission.message,
            desktop: submission.desktop, question: 'Describe' });
        expect(payload).not.toHaveProperty('collaboration');
        expect(JSON.stringify(localStorage)).not.toContain('frame-id');
        rerender({ desktopSource: { ...source, connection_epoch: 'new' } });
        await host.retry(sendMessage.mock.calls[0][3]!);
        expect(sendMessage).toHaveBeenCalledOnce();
        expect(result.current.deliveryState).toBeNull();
        expect(ask([])).toBe(false);
    });

    it('omits the remote input envelope on the standalone page', () => {
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, request?: string) => request!);
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'standalone', subscribe: hostRetryHarness().subscribe, sendMessage,
        }));
        act(() => { expect(result.current.start('Help')).toBe(true); });
        expect(sendMessage.mock.calls[0][1]).not.toHaveProperty('desktop');
    });

    it('submits to a workbench queue without a root chat snapshot and recovers its receipt', async () => {
        let accepted: { clientMessageId: string; requestId: string; state: 'queued' } | undefined;
        const fetchMock = vi.fn(async (_url: string) => ({
            ok: true,
            json: async () => ({ success: true, data: { sessionId: 'workbench-session', items: accepted ? [accepted] : [] } }),
        }));
        vi.stubGlobal('fetch', fetchMock);
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, _request?: string): string => {
            throw new Error('Receipt lost');
        });
        const { result } = renderHook(() => useAiAgentChat({
            deskId: '', initialConversationId: 'workbench-created', conversationStorageScope: 'workbench:created',
            queueOnly: true, targetRefs: ['mac'], subscribe: () => () => undefined, sendMessage,
        }));
        await waitFor(() => expect(fetchMock).toHaveBeenCalled());
        act(() => { expect(result.current.start('Reproduce the issue')).toBe(true); });
        const input = sendMessage.mock.calls[0][1] as { client_message_id: string };
        expect(input).toMatchObject({ conversation_id: 'workbench-created', target_refs: ['mac'] });
        accepted = { clientMessageId: input.client_message_id, requestId: 'durable-request', state: 'queued' };
        await waitFor(() => expect(result.current.deliveryState).toBeNull());
        expect(result.current.acceptedInput?.question).toBe('Reproduce the issue');
        expect(sendMessage).toHaveBeenCalledTimes(1);
        expect(fetchMock.mock.calls.every(([url]) => url.includes('/ai-agent-session/requests?'))).toBe(true);
    });

    it.each(['desk-1', ''])('keeps the unconfirmed input and its original fixed-device output across tab changes (%s)', async deskId => {
        const host = hostRetryHarness();
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, request?: string) => request!)
            .mockImplementationOnce(() => { throw new Error('offline'); });
        const first = { token: 'opaque-token-A', object_kind: 'terminal_output' as const, snapshot_id: 'a' };
        let latest = first;
        const terminalOutput = vi.fn(() => latest);
        const { result } = renderHook(() => useAiAgentChat({ deskId, conversationStorageScope: 'terminal',
            subscribe: host.subscribe, sendMessage, terminalOutput }));
        act(() => { expect(result.current.start('Explain')).toBe(true); });
        const conversation = result.current.conversationId;
        latest = { ...first, token: 'opaque-token-B' };
        for (const newValue of ['another-conversation', null]) {
            act(() => { window.dispatchEvent(new StorageEvent('storage', { key: 'ai-agent-conversation:terminal', newValue })); });
            expect(result.current.conversationId).toBe(conversation);
            expect(result.current.deliveryState).toBe('unconfirmed');
        }
        await host.retry(sendMessage.mock.calls[0][3]!);
        expectRetry(sendMessage.mock.calls[1], sendMessage.mock.calls[0]);
        expect(terminalOutput).toHaveBeenCalledTimes(deskId ? 1 : 0);
        const [type, payload] = sendMessage.mock.calls[0];
        expect(type).toBe(SIGNALING_TYPE_CODE_ASK_AI_AGENT);
        if (deskId) expect(payload).toMatchObject({ question: 'Explain', terminal_output_ref: first });
        else expect(payload).not.toHaveProperty('terminal_output_ref');
        expect(JSON.stringify(localStorage)).not.toContain('opaque-token');
    });

    it('keeps a new temporary conversation selected when another tab selects a saved conversation', () => {
        const sendMessage = vi.fn((_type: number, _payload: unknown) => 'request');
        const { result } = renderHook(() => useAiAgentChat({ deskId: 'temporary-device',
            subscribe: () => () => undefined, sendMessage }));
        act(() => { result.current.reset(true); });
        act(() => { window.dispatchEvent(new StorageEvent('storage', {
            key: 'ai-agent-conversation:temporary-device', newValue: 'saved',
        })); });
        expect(result.current.temporaryConversation).toBe(true);
        act(() => { expect(result.current.start('Temporary question')).toBe(true); });
        const ask = sendMessage.mock.calls.find(([type]) => type === SIGNALING_TYPE_CODE_ASK_AI_AGENT);
        expect(result.current.conversationId).not.toBe('saved');
        expect(ask?.[1]).toMatchObject({ temporary_conversation: true, conversation_id: result.current.conversationId });
    });

    it('freezes issue selections with the original message when delivery is retried', async () => {
        const host = hostRetryHarness();
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, request?: string) => request!)
            .mockImplementationOnce(() => { throw new Error('offline'); });
        const { result } = renderHook(() => useAiAgentChat({ deskId: '', conversationStorageScope: 'personal:issue-sources',
            subscribe: host.subscribe, sendMessage }));
        const issue = { connection_ref: 'forge', owner: 'Org', repository: 'Project', issue_number: 4 };
        act(() => { expect(result.current.start('Read this issue', 'en-US', [], false, null, [issue])).toBe(true); });
        issue.issue_number = 5;
        await host.retry(sendMessage.mock.calls[0][3]!);
        expect(sendMessage.mock.calls[0][1]).toMatchObject({ selected_issues: [{
            connection_ref: 'forge', owner: 'Org', repository: 'Project', issue_number: 4,
        }] });
        expectRetry(sendMessage.mock.calls[1], sendMessage.mock.calls[0]);
    });

    it.each([false, true])('retries a personal request with its original device selection and temporary mode %s', async (temporary) => {
        const host = hostRetryHarness();
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, request?: string) => request!)
            .mockImplementationOnce(() => { throw new Error('offline'); });
        const subscribe = host.subscribe;
        const { result, rerender } = renderHook(({ targets }) => useAiAgentChat({
            deskId: '', conversationStorageScope: 'personal:7', targetRefs: targets, subscribe, sendMessage,
        }), { initialProps: { targets: ['mac', 'linux'] } });
        act(() => { result.current.reset(temporary); });
        act(() => { expect(result.current.start('Compare these devices')).toBe(true); });
        rerender({ targets: ['linux'] });
        await host.retry(sendMessage.mock.calls[0][3]!);
        expect(sendMessage.mock.calls[0][1]).toMatchObject({ target_refs: ['mac', 'linux'], temporary_conversation: temporary });
        expectRetry(sendMessage.mock.calls[1], sendMessage.mock.calls[0]);
    });

    it('samples the sending client timezone per input and freezes it for retries', async () => {
        const host = hostRetryHarness();
        let timezone = 'Asia/Shanghai';
        const options = Intl.DateTimeFormat().resolvedOptions();
        const clock = vi.spyOn(Intl.DateTimeFormat.prototype, 'resolvedOptions')
            .mockImplementation(() => ({ ...options, timeZone: timezone }));
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        let offline = true;
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, request?: string) => {
            if (offline) throw new Error('offline');
            return request!;
        });
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'client-timezone',
            subscribe: host.subscribe, sendMessage }));
        try {
            act(() => { expect(result.current.start('昨天做了什么？')).toBe(true); });
            expect(sendMessage.mock.calls[0][1]).toMatchObject({ client_timezone: 'Asia/Shanghai' });
            timezone = 'America/Los_Angeles';
            offline = false;
            await host.retry(sendMessage.mock.calls[0][3]!);
            expectRetry(sendMessage.mock.calls[1], sendMessage.mock.calls[0]);
            act(() => result.current.reset());
            act(() => { expect(result.current.start('昨天做了什么？')).toBe(true); });
            expect(sendMessage.mock.calls[2][1]).toMatchObject({ client_timezone: 'America/Los_Angeles' });
        } finally { unmount(); clock.mockRestore(); }
    });

    it('does not stack snapshot polls behind a slow response', async () => {
        vi.useFakeTimers();
        const scope = 'slow-snapshot-poll';
        localStorage.setItem(`ai-agent-conversation:${scope}`, 'slow-conversation');
        const pending: Array<(value: unknown) => void> = [];
        const fetchMock = vi.fn(() => new Promise(resolve => { pending.push(resolve); }));
        vi.stubGlobal('fetch', fetchMock);
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: scope,
            subscribe: () => () => undefined, sendMessage: vi.fn(() => 'request') }));
        try {
            const snapshotCalls = () => fetchMock.mock.calls.filter(([url]) =>
                String(url).includes('/api/my/ai-agent-session?')).length;
            await act(async () => { await vi.advanceTimersByTimeAsync(0); });
            const initial = snapshotCalls();
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(snapshotCalls()).toBe(initial + 1);
            await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
            expect(snapshotCalls()).toBe(initial + 1);
            expect(result.current.historyRestoreFailed).toBe(false);
        } finally { unmount(); vi.useRealTimers(); localStorage.removeItem(`ai-agent-conversation:${scope}`); }
    });

    it.each(['saved', 'storage event'])('reports failed %s history restoration and starts a distinct conversation after reset', async (entry) => {
        const scope = `restore-failure-${entry}`;
        const key = `ai-agent-conversation:${scope}`;
        const previous = 'obsolete-conversation';
        if (entry === 'saved') localStorage.setItem(key, previous);
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({
            success: false, code: deskErrorCodeEnum.SYSTEM_ERROR,
            message: 'decode agent session snapshot: unknown field `model_history_exclusions`',
        }) }));
        const sendMessage = vi.fn(() => 'new-request');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: scope,
            subscribe: () => () => undefined, sendMessage }));
        try {
            if (entry === 'storage event') act(() => {
                localStorage.setItem(key, previous);
                window.dispatchEvent(new StorageEvent('storage', { key, newValue: previous }));
            });
            await waitFor(() => expect(result.current.error).toBe('history_restore_failed'));
            expect(result.current.hydrating).toBe(false);
            expect(result.current.messages).toEqual([]);
            expect(result.current.historyRestoreFailed).toBe(true);
            act(() => { expect(result.current.start('must not continue the hidden old conversation')).toBe(false); });
            expect(sendMessage).not.toHaveBeenCalled();
            expect(localStorage.getItem(key)).toBe(previous);
            await act(async () => { expect(await result.current.initializeApprovalConversation(true)).toBe(false); });
            expect(result.current.historyRestoreFailed).toBe(true);
            act(() => { expect(result.current.start('still unavailable after another settings failure')).toBe(false); });
            expect(sendMessage).not.toHaveBeenCalled();
            act(() => result.current.reset());
            expect(result.current.error).toBeNull();
            expect(result.current.historyRestoreFailed).toBe(false);
            expect(localStorage.getItem(key)).toBeNull();
            act(() => { expect(result.current.start('new question')).toBe(true); });
            expect(sendMessage).toHaveBeenCalledTimes(1);
            expect(result.current.conversationId).not.toBe(previous);
            expect(result.current.conversationId).toBe(localStorage.getItem(key));
            expect(sendMessage).toHaveBeenCalledWith(SIGNALING_TYPE_CODE_ASK_AI_AGENT,
                expect.objectContaining({ conversation_id: result.current.conversationId, question: 'new question' }),
                scope, expect.any(String));
        } finally { unmount(); }
    });

    it.each(['queued', 'unconfirmed', 'unavailable', 'switched'])('protects a cached device conversation during a missing snapshot (%s)', async mode => {
        const scope = 'cached-device-' + mode;
        const key = 'ai-agent-conversation:' + scope;
        localStorage.setItem(key, 'original');
        const identityKey = 'ai-agent-pending:' + JSON.stringify([scope, 'original']);
        if (mode === 'unconfirmed') sessionStorage.setItem(identityKey, JSON.stringify([
            { clientMessageId: 'pending', intent: { kind: 'queue' } },
        ]));
        let release!: () => void;
        const waiting = new Promise<void>(resolve => { release = resolve; });
        const queueRead = vi.fn();
        vi.stubGlobal('fetch', vi.fn(async (url: string) => {
            if (url.includes('conversation=newer')) return { ok: true, json: async () => ({ data: {
                ...snapshotFields, sessionId: 'new-session', seq: 1, active: false, messages: [],
            } }) };
            if (!url.includes('/requests?')) return { ok: true, json: async () => ({
                success: false, code: deskErrorCodeEnum.PERMISSION_ERROR, data: null,
            }) };
            queueRead();
            await waiting;
            if (mode === 'unavailable') return { ok: false };
            const items = mode === 'queued' ? [{ requestId: 'queued-id', clientMessageId: 'queued-msg',
                state: 'queued', question: 'Queued before snapshot', acceptedAtMs: 1 }] : [];
            return { ok: true, json: async () => ({ success: true, data: { sessionId: 'session', items } }) };
        }));
        const sendMessage = vi.fn(() => 'request');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: scope,
            subscribe: () => () => undefined, sendMessage }));
        try {
            await waitFor(() => expect(queueRead).toHaveBeenCalled());
            expect(result.current.hydrating).toBe(true);
            act(() => { expect(result.current.start('too early')).toBe(false); });
            if (mode === 'switched') act(() => {
                localStorage.setItem(key, 'newer');
                window.dispatchEvent(new StorageEvent('storage', { key, newValue: 'newer' }));
            });
            await act(async () => { release(); await waiting; });
            await waitFor(() => expect(result.current.hydrating).toBe(false));
            const expected = mode === 'switched' ? 'newer' : 'original';
            expect(localStorage.getItem(key)).toBe(expected);
            expect(result.current.conversationId).toBe(expected);
            expect(result.current.historyRestoreFailed).toBe(mode === 'unavailable');
            if (mode === 'queued') expect(result.current.waitingRequestIds).toContain('queued-id');
            if (mode === 'unconfirmed') {
                expect(result.current.recoveringInput).toBe(false);
                expect(sessionStorage.getItem(identityKey)).toBeNull();
            }
            expect(sendMessage).not.toHaveBeenCalled();
        } finally { unmount(); sessionStorage.removeItem(identityKey); }
    });

    it('blocks a device chat deleted elsewhere without redirecting its visible history', async () => {
        const key = 'ai-agent-conversation:deleted-elsewhere';
        localStorage.setItem(key, 'original');
        const fetcher = vi.fn().mockResolvedValueOnce({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'session', seq: 1, active: false,
            messages: [{ id: 'answer', role: 'assistant', text: 'Original answer' }],
        } }) }).mockResolvedValue({ ok: true, json: async () => ({
            success: false, code: deskErrorCodeEnum.PERMISSION_ERROR, data: null,
        }) });
        vi.stubGlobal('fetch', fetcher);
        const sendMessage = vi.fn(() => 'request');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'deleted-elsewhere',
            subscribe: () => () => undefined, sendMessage }));
        try {
            await waitFor(() => expect(result.current.messages[0]?.text).toBe('Original answer'));
            act(() => result.current.refreshSnapshot());
            await waitFor(() => expect(result.current.historyRestoreFailed).toBe(true));
            expect(result.current.messages[0]?.text).toBe('Original answer');
            act(() => { expect(result.current.start('do not redirect')).toBe(false); });
            expect(sendMessage).not.toHaveBeenCalled();
            act(() => result.current.reset());
            act(() => { expect(result.current.start('new question')).toBe(true); });
            expect(result.current.conversationId).not.toBe('original');
        } finally { unmount(); }
    });

    it('recovers a failed initial restore by retrying the same conversation', async () => {
        localStorage.setItem('ai-agent-conversation:restore-retry', 'previous');
        const fetcher = vi.fn().mockRejectedValueOnce(new Error('Connection interrupted')).mockResolvedValue({
            ok: true, json: async () => ({ data: { ...snapshotFields,
                sessionId: 'previous-session', seq: 1, active: false,
                messages: [{ id: 'answer', role: 'assistant', text: 'Earlier answer' }],
            } }),
        });
        vi.stubGlobal('fetch', fetcher);
        const sendMessage = vi.fn(() => 'request');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'restore-retry',
            subscribe: () => () => undefined, sendMessage }));
        try {
            await waitFor(() => expect(result.current.historyRestoreFailed).toBe(true));
            act(() => result.current.refreshSnapshot());
            await waitFor(() => expect(result.current.messages[0]?.text).toBe('Earlier answer'));
            expect(result.current.historyRestoreFailed).toBe(false);
            expect(result.current.error).toBeNull();
            expect(localStorage.getItem('ai-agent-conversation:restore-retry')).toBe('previous');
            expect(sendMessage).not.toHaveBeenCalled();
            act(() => { expect(result.current.start('continue')).toBe(true); });
            expect(sendMessage).toHaveBeenCalledWith(SIGNALING_TYPE_CODE_ASK_AI_AGENT,
                expect.objectContaining({ conversation_id: 'previous' }), 'restore-retry', expect.any(String));
        } finally { unmount(); }
    });

    it('does not apply a failed old restore after starting a new conversation', async () => {
        localStorage.setItem('ai-agent-conversation:restore-late', 'previous');
        let rejectRestore: (reason: Error) => void = () => undefined;
        vi.stubGlobal('fetch', vi.fn(() => new Promise((_resolve, reject) => { rejectRestore = reject; })));
        const sendMessage = vi.fn(() => 'new-request');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'restore-late',
            subscribe: () => () => undefined, sendMessage }));
        try {
            act(() => result.current.reset());
            act(() => { expect(result.current.start('new question')).toBe(true); });
            await act(async () => rejectRestore(new Error('Old request failed')));
            expect(result.current.error).toBeNull();
            expect(result.current.historyRestoreFailed).toBe(false);
            expect(result.current.messages[0]?.text).toBe('new question');
        } finally { unmount(); }
    });

    it('keeps a newer successful snapshot when the initial restore fails late', async () => {
        localStorage.setItem('ai-agent-conversation:restore-newer', 'previous');
        let rejectRestore: (reason: Error) => void = () => undefined;
        vi.stubGlobal('fetch', vi.fn().mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectRestore = reject; }))
            .mockResolvedValue({ ok: true, json: async () => ({ data: { ...snapshotFields,
                sessionId: 'previous-session', seq: 2, active: false,
                messages: [{ id: 'answer', role: 'assistant', text: 'Current answer' }],
            } }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'restore-newer',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            act(() => result.current.refreshSnapshot());
            await waitFor(() => expect(result.current.messages[0]?.text).toBe('Current answer'));
            await act(async () => rejectRestore(new Error('Old request failed')));
            expect(result.current.error).toBeNull();
            expect(result.current.historyRestoreFailed).toBe(false);
            expect(result.current.messages[0]?.text).toBe('Current answer');
        } finally { unmount(); }
    });

    it('sends a large question unchanged and leaves the draft unacknowledged after server refusal', async () => {
        const text = '正文🙂'.repeat(10000);
        const failure = 'AI Agent question must be 1..=16384 bytes';
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'large-session', seq: 10, active: false,
            messages: [],
        } }) }));
        const sendMessage = vi.fn((type: number, _payload?: unknown) => type === SIGNALING_TYPE_CODE_SELECT_AI_AGENT_SESSION
            ? 'session-request' : 'turn-request');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'large-question', connected: true,
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        try {
            act(() => subscriber?.({ request_id: 'session-request', signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED,
                signaling_data: { revision: 1, target: { target_id: 'desktop', display_name: 'Desktop', foreground: true,
                    remote_desktop_ready: true, terminal_ready: true, file_ready: true, agent_ready: true } },
                response_state: { error_code: 0, message: '' } }));
            act(() => { expect(result.current.start(text)).toBe(true); });
            const sent = sendMessage.mock.calls.find(([type]) => type === SIGNALING_TYPE_CODE_ASK_AI_AGENT);
            expect(sent?.[1]).toMatchObject({ question: text });
            await act(async () => subscriber?.({ request_id: 'turn-request', signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
                signaling_data: { request_id: 'turn-request', seq: 1, kind: 'error', error: { message: failure } } }));
            expect(result.current.error).toBe(failure);
            expect(result.current.acceptedInput).toBeNull();
            expect(result.current.deliveryState).toBeNull();
        } finally { unmount(); }
    });

    it('restores native bound citations from the owner snapshot without sending another turn', async () => {
        localStorage.setItem('ai-agent-conversation:citations-native', 'conversation');
        const citation = {answer_message_id:'answer',answer_revision:1,source_id:'src_h42i',source_revision:2};
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ok:true,json:async()=>({success:true,data:{
            ...snapshotFields,sessionId:'session',seq:1,active:false,messages:[{id:'answer',role:'assistant',text:`Answer 〔来源:${citation.source_id}〕`,
                citations:[citation],citationsIncomplete:true}],
        }})}));
        const sendMessage = vi.fn(() => 'request');
        const {result,unmount} = renderHook(()=>useAiAgentChat({deskId:'citations-native',subscribe:()=>()=>undefined,sendMessage}));
        try {
            await waitFor(()=>expect(result.current.messages.find(message=>message.id==='answer')?.citations).toEqual([citation]));
            expect(result.current.messages.find(message=>message.id==='answer')?.citationsIncomplete).toBe(true);
            expect(sendMessage).not.toHaveBeenCalled();
        } finally { unmount(); }
    });
    it('restores temporary mode from the owner snapshot and clears it for an ordinary new conversation', async () => {
        localStorage.setItem('ai-agent-conversation:temporary-restore', 'conversation');
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'session', seq: 1, active: false, messages: [], temporaryConversation: true,
        } }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'temporary-restore',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            await waitFor(() => expect(result.current.temporaryConversation).toBe(true));
            act(() => { window.dispatchEvent(new StorageEvent('storage', {
                key: 'ai-agent-conversation:temporary-restore', newValue: null,
            })); });
            expect(result.current.conversationId).toBe('conversation');
            expect(result.current.temporaryConversation).toBe(true);
            act(() => { result.current.reset(); });
            expect(result.current.temporaryConversation).toBe(false);
        } finally { unmount(); }
    });
    it('enables approval when configuration becomes ready without a new conversation event', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        let available = false;
        let opened = false;
        const delegation = { delegationId: 'delegation', status: 'active', reviewsUsed: 0, tokensUsed: 0 };
        const fetchMock = vi.fn(async (url: string, _options?: RequestInit) => {
            if (url.endsWith('/approval-delegation/open')) {
                opened = true;
                return { ok: true, json: async () => ({ success: true, data: delegation }) };
            }
            return { ok: true, json: async () => ({ success: true, data: {
                ...snapshotFields, sessionId: 'session', seq: 1, active: false, messages: [],
                approvalModelReadiness: { available, reason: available ? null : 'approval_model_disabled' },
                approvalDelegation: opened ? delegation : null,
            } }) };
        });
        vi.stubGlobal('fetch', fetchMock);
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'desk-1',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            await act(async () => { await Promise.resolve(); });
            expect(result.current.approvalModelReadiness?.available).toBe(false);
            await act(async () => { expect(await result.current.setAutomaticApproval(true)).toBe(false); });
            expect(opened).toBe(false);
            available = true;
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(result.current.approvalModelReadiness?.available).toBe(true);
            await act(async () => { expect(await result.current.setAutomaticApproval(true)).toBe(true); });
            expect(result.current.approvalDelegation?.status).toBe('active');
            expect(fetchMock).toHaveBeenCalledWith('/api/my/ai-agent-session/approval-delegation/open',
                expect.objectContaining({ method: 'POST', body: expect.any(String) }));
            const call = fetchMock.mock.calls.find(([url]) => url.endsWith('/approval-delegation/open'));
            expect(JSON.parse(call?.[1]?.body as string)).toMatchObject({
                conversation: 'conversation-1', session: 'session', expectedInputRevision: 1,
            });
        } finally { unmount(); }
    });
    it.each([
        ['paused', false, false], ['blocked', false, false], ['waiting_user', false, false],
        ['queued', false, true], ['waiting_work', false, true], ['waiting_approval', false, true],
        ['waiting_device', false, true], ['waiting_model', false, true], ['running', false, true],
        ['paused', true, true],
    ])('shows the stop control for %s with background work=%s: %s', async (state, background, expected) => {
        localStorage.setItem('ai-agent-conversation:goal-stop', 'conversation');
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'session', seq: 1, active: false, messages: [],
            goal: { goalId: 'goal', state, stateVersion: 1, goalText: 'Continue' },
            commandTasks: background ? [{ taskId: 'command', callId: 'call', executionGeneration: 'generation', state: 'running', updatedAt: 'now' }] : [],
        } }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'goal-stop',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            await waitFor(() => expect(result.current.goal?.state).toBe(state));
            expect(result.current.canStop).toBe(expected);
        } finally { unmount(); }
    });
    it.each([[true, false], [false, true]])('a running command with runInBackground=%s shows the stop control: %s', async (runInBackground, expected) => {
        localStorage.setItem('ai-agent-conversation:service-stop', 'conversation');
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'session', seq: 1, active: false, messages: [],
            commandTasks: [{ taskId: 'command', callId: 'call', executionGeneration: 'generation', state: 'running',
                updatedAt: 'now', runInBackground }],
        } }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'service-stop',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            await waitFor(() => expect(result.current.commandTasks).toHaveLength(1));
            expect(result.current.canStop).toBe(expected);
        } finally { unmount(); }
    });
    it('clears a disconnected local turn when a newer idle snapshot settles it', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:recovered-stop', 'conversation');
        let subscriber: SignalingSubscriber | null = null;
        let seq = 1;
        vi.stubGlobal('fetch', vi.fn().mockImplementation(async () => ({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'session', seq: seq++, active: false, messages: [],
            goal: { goalId: 'goal', state: 'paused', stateVersion: 1, goalText: 'Continue' },
        } }) })));
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'recovered-stop',
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        try {
            await act(async () => { await Promise.resolve(); });
            act(() => { result.current.start('Continue after recovery'); });
            const requestId = sendMessage.mock.calls.at(-1)![3]!;
            act(() => subscriber?.({ request_id: requestId, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
                signaling_data: { request_id: requestId, seq: 1, kind: 'status', status: 'accepted' } }));
            expect(result.current.canStop).toBe(true);
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(result.current.turnRunning).toBe(false);
            expect(result.current.canStop).toBe(false);
        } finally { unmount(); }
    });
    it('does not let a read started before goal control overwrite its committed state', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        const pending: Array<(value: unknown) => void> = [];
        const goal = { goalId: 'goal', state: 'running', stateVersion: 1, goalText: 'Calculate 6+8' };
        stubSnapshotFetch(vi.fn((url: string) => url.endsWith('/goal/control')
            ? Promise.resolve({ ok: true, json: async () => ({ success: true, data: { ...goal, state: 'paused', stateVersion: 2 } }) })
            : new Promise(resolve => pending.push(resolve))));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'desk-1', subscribe: () => () => undefined, sendMessage: () => 'request' }));
        const response = (seq: number, value: typeof goal) => ({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'session', seq, active: false, messages: [], goal: value,
        } }) });
        await act(async () => { pending[0](response(1, goal)); });
        await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
        let action: Promise<boolean>;
        await act(async () => { action = result.current.controlGoal('pause'); await Promise.resolve(); });
        expect(result.current.goal?.state).toBe('paused');
        expect(pending).toHaveLength(3);
        await act(async () => { pending[1](response(2, goal)); });
        expect(result.current.goal?.state).toBe('paused');
        await act(async () => { pending[2](response(3, { ...goal, state: 'paused', stateVersion: 2 })); await action!; });
        expect(result.current.goal?.stateVersion).toBe(2);
        unmount();
    });
    it.each(['goal-intent', ''])('sends explicit goal intent from entry %s with the completed goal being continued', async (deskId) => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId, targetRefs: ['chosen-device'], subscribe: () => () => undefined, sendMessage,
        }));
        act(() => { expect(result.current.start('Finish the report', 'zh', [], true, 'completed-goal')).toBe(true); });
        expect(sendMessage.mock.calls.at(-1)?.[1]).toMatchObject({
            intent: { kind: 'start_goal', previous_completed_goal_id: 'completed-goal' },
        });
        unmount();
    });
    it.each([[], ['mac', 'linux']])('requires one original device for a personal goal: %j', async (...targets) => {
        const sendMessage = vi.fn();
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: '', subscribe: () => () => undefined, sendMessage, targetRefs: targets as string[],
        }));
        act(() => { expect(result.current.start('Continue investigating', 'en', [], true)).toBe(false); });
        expect(sendMessage).not.toHaveBeenCalled();
        unmount();
    });
    it('ignores host turn frames even with the pending controller request id', async () => {
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: 'host-turn-role',
            subscribe: handler => { subscriber = handler; return () => undefined; },
            sendMessage,
        }));
        try {
            act(() => { result.current.start('Pending controller input'); });
            const request_id = sendMessage.mock.calls[0][3]!;
            for (const signaling_type of [SIGNALING_TYPE_CODE_QUERY_COMPUTER_ACTION_TURN, SIGNALING_TYPE_CODE_COMPUTER_ACTION_TURN_STATUS]) {
                act(() => subscriber?.({ request_id, signaling_type,
                    signaling_data: { seq: 1, kind: 'status', status: 'accepted' } }));
                expect(result.current.deliveryState).toBe('sending');
                expect(result.current.acceptedInput).toBeNull();
            }
            act(() => subscriber?.({ request_id, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
                signaling_data: { request_id, seq: 1, kind: 'status', status: 'accepted' } }));
            expect(result.current.deliveryState).toBeNull();
            expect(result.current.acceptedInput?.question).toBe('Pending controller input');
        } finally { unmount(); }
    });

    it('does not send live desktop metadata as an explicit object attachment', async () => {
        localStorage.setItem('ai-agent-conversation:delivery-kinds', 'conversation');
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'session', seq: 1, active: false, messages: [],
            contextAttachments: [{ id: 'desktop-context', kind: 'interactive_session', capabilityId: 'desktop.ui.inspect',
                providerId: 'desktop.ui', state: 'active', expiresAtUnixMs: 1, createdAtUnixMs: 0, displaySummary: 'desktop' }],
        } }) }));
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'delivery-kinds', subscribe: () => () => undefined, sendMessage }));
        await waitFor(() => expect(result.current.attachments).toHaveLength(1));
        act(() => { expect(result.current.start('Continue', 'zh', ['desktop.ui.inspect'])).toBe(true); });
        const payload = sendMessage.mock.calls.at(-1)?.[1] as Record<string, unknown>;
        expect(payload.selected_attachment_ids).toEqual([]);
        expect(payload.selected_capability_ids).toEqual(['desktop.ui.inspect']);
        unmount();
    });
    it('preserves intake rejection across an old successful snapshot and permits a new send', async () => {
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'session', seq: 10, active: false, messages: [{ id: 'old-answer', role: 'assistant', text: 'Previous success' }],
        } }) }));
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'delivery-reject',
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        act(() => { result.current.start('New requirement'); });
        const original = sendMessage.mock.calls.at(-1)!;
        await act(async () => subscriber?.({ request_id: original[3], signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
            signaling_data: { request_id: original[3], seq: 1, kind: 'error', error: { message: 'selected attachment is unavailable' } } }));
        expect(result.current.error).toBe('selected attachment is unavailable');
        expect(result.current.deliveryState).toBeNull();
        expect(result.current.acceptedInput).toBeNull();
        act(() => result.current.refreshSnapshot());
        expect(sendMessage).toHaveBeenCalledTimes(1);
        act(() => { expect(result.current.start('Corrected requirement')).toBe(true); });
        expect(sendMessage.mock.calls.at(-1)?.[3]).not.toBe(original[3]);
        unmount();
    });
    it('tells the user the device reconnected when a submission is refused for a gone target', async () => {
        toastHarness.toast.mockClear();
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'old-connection',
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        act(() => { result.current.start('What is the status?'); });
        const sent = sendMessage.mock.calls.at(-1)!;
        await act(async () => subscriber?.({ request_id: sent[3], signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
            signaling_data: { request_id: sent[3], seq: 0, kind: 'error',
                error: { message: 'target host is not connected', error_code: deskErrorCodeEnum.REMOTE_DESK_OFFLINE } } }));
        expect(result.current.deliveryState).toBeNull();
        expect(result.current.error).toBeTruthy();
        expect(toastHarness.toast).toHaveBeenCalledWith({ title: 'The device disconnected or reconnected. Your input is kept.' });

        toastHarness.toast.mockClear();
        act(() => { result.current.start('Another question'); });
        const next = sendMessage.mock.calls.at(-1)!;
        await act(async () => subscriber?.({ request_id: next[3], signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
            signaling_data: { request_id: next[3], seq: 0, kind: 'error',
                error: { message: 'invalid', error_code: deskErrorCodeEnum.INVALID_PARAMS } } }));
        expect(toastHarness.toast).not.toHaveBeenCalled();
        unmount();
    });
    it('reports a refused input frame instead of waiting for a receipt', async () => {
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'reconnected-device',
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        act(() => { result.current.start('Restore a.txt'); });
        const sent = sendMessage.mock.calls.at(-1)!;
        await act(async () => subscriber?.({ request_id: 'another-request', signaling_type: SIGNALING_TYPE_CODE_ERROR,
            response_state: { error_code: deskErrorCodeEnum.REMOTE_DESK_OFFLINE, message: 'target host is not connected' } }));
        expect(result.current.deliveryState).toBe('sending');
        await act(async () => subscriber?.({ request_id: sent[3], signaling_type: SIGNALING_TYPE_CODE_ERROR,
            response_state: { error_code: deskErrorCodeEnum.REMOTE_DESK_OFFLINE, message: 'target host is not connected' } }));
        expect(result.current.deliveryState).toBeNull();
        expect(result.current.error).toBe('The device disconnected or reconnected. Reopen its session and send again.');
        act(() => { expect(result.current.start('Restore a.txt')).toBe(true); });
        unmount();
    });
    it('bounds each receipt lookup and retries only the read until cancelled', async () => {
        vi.useFakeTimers();
        const sendMessage = vi.fn(() => { throw new Error('offline'); });
        const reads: AbortSignal[] = [];
        vi.stubGlobal('fetch', vi.fn((url: string, init: RequestInit) => new Promise((_resolve, reject) => {
            if (url.includes('clientMessageId=')) reads.push(init.signal!);
            init.signal?.addEventListener('abort', () => reject(new Error('aborted')));
        })));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'delivery-query-timeout', subscribe: () => () => undefined, sendMessage }));
        try {
            act(() => { result.current.start('Retry after query timeout'); });
            expect(reads).toHaveLength(1);
            await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
            expect(reads[0].aborted).toBe(true);
            expect(result.current.retryingLookup).toBe(true);
            await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
            expect(reads).toHaveLength(2);
            act(() => result.current.stopCheckingInputs());
            expect(reads[1].aborted).toBe(true);
            await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
            expect(reads).toHaveLength(2);
            expect(sendMessage).toHaveBeenCalledTimes(1);
            expect(result.current.deliveryState).toBeNull();
            expect(result.current.acceptedInput).toBeNull();
        } finally { unmount(); vi.useRealTimers(); }
    });
    it('shows a retry state when no server receipt arrives and ignores unrelated receipts', async () => {
        vi.useFakeTimers();
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'delivery-timeout',
            subscribe: handler => { subscriber = handler; return () => undefined; },
            sendMessage: (_type, _data, _to, id) => id!,
        }));
        try {
            act(() => { result.current.start('Retain on timeout'); });
            act(() => subscriber?.({ request_id: 'another-request', signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
                signaling_data: { seq: 1, kind: 'status', status: 'accepted' } }));
            expect(result.current.deliveryState).toBe('sending');
            await act(async () => { await vi.advanceTimersByTimeAsync(15_000); });
            expect(result.current.deliveryState).toBe('unconfirmed');
            expect(result.current.acceptedInput).toBeNull();
            expect(result.current.messages.at(-1)?.text).toBe('Retain on timeout');
        } finally { unmount(); vi.useRealTimers(); }
    });
    it('retains unconfirmed input and retries the exact payload and message ID', async () => {
        const host = hostRetryHarness();
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string): string => {
            if (sendMessage.mock.calls.length === 1) throw new Error('Disconnected');
            return id!;
        });
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'delivery-test',
            subscribe: handler => { subscriber = handler; return host.subscribe(handler); }, sendMessage }));
        act(() => { result.current.reset(true); });
        expect(result.current.temporaryConversation).toBe(true);
        act(() => { expect(result.current.start('Keep this message')).toBe(true); });
        expect(result.current.deliveryState).toBe('unconfirmed');
        expect(result.current.messages.at(-1)?.text).toBe('Keep this message');
        expect(result.current.acceptedInput).toBeNull();
        const original = sendMessage.mock.calls[0];
        expect(original[1]).toMatchObject({ temporary_conversation: true });
        await host.retry(sendMessage.mock.calls[0][3]!);
        expectRetry(sendMessage.mock.calls[1], original);
        expect(result.current.messages.filter(m => m.role === 'user')).toHaveLength(1);
        act(() => subscriber?.({ request_id: original[3], signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
            signaling_data: { request_id: original[3], seq: 1, kind: 'status', status: 'accepted' } }));
        expect(result.current.deliveryState).toBe('sending');
        const retry = sendMessage.mock.calls[1][3]!;
        act(() => subscriber?.({ request_id: retry, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
            signaling_data: { request_id: retry, seq: 1, kind: 'status', status: 'accepted' } }));
        expect(result.current.deliveryState).toBeNull();
        expect(result.current.acceptedInput?.question).toBe('Keep this message');
        unmount();
    });
    describe('host-requested resend', () => {
        const retryEvent = (id: string) => ({ request_id: id, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
            signaling_data: { request_id: id, seq: 0, kind: 'error',
                error: { message: 'retry', error_code: deskErrorCodeEnum.ACTION_NEED_RETRY, retryable: true } } });
        const stubFirstSnapshotMissing = (queued: () => unknown[]) => {
            const fetchMock = vi.fn(async (url: string) => String(url).includes('/ai-agent-session/requests?')
                ? { ok: true, json: async () => ({ success: true, data: { sessionId: 'session', items: queued() } }) }
                : { ok: true, json: async () => ({ success: false, code: deskErrorCodeEnum.PERMISSION_ERROR, data: null }) });
            vi.stubGlobal('fetch', fetchMock);
            return fetchMock;
        };

        it('keeps the input, checks for a receipt and resends it unchanged until the bound, then reports an unknown outcome', async () => {
            vi.useFakeTimers();
            let subscriber: SignalingSubscriber | null = null;
            const fetchMock = stubFirstSnapshotMissing(() => []);
            const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
            const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'need-retry',
                subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
            try {
                act(() => { expect(result.current.start('Log in with <secret:in1>', 'en-US', [], false, null, [], undefined, ['pass word'])).toBe(true); });
                const original = sendMessage.mock.calls[0];
                expect(original[1]).toMatchObject({ question: 'Log in with <secret:in1>', secret_inputs: ['pass word'] });
                expect(result.current.messages.at(-1)?.text).toBe('Log in with <secret:in1>');
                for (const delay of [1_000, 2_000, 4_000, 8_000, 15_000, 15_000, 15_000]) {
                    const sends = sendMessage.mock.calls.length;
                    act(() => subscriber?.(retryEvent(sendMessage.mock.calls.at(-1)![3]!)));
                    expect(result.current.deliveryState).toBe('sending');
                    expect(result.current.error).toBeNull();
                    await act(async () => { await vi.advanceTimersByTimeAsync(delay - 1); });
                    expect(sendMessage).toHaveBeenCalledTimes(sends);
                    fetchMock.mockClear();
                    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
                    // No snapshot exists yet: the queue receipt is checked before resending.
                    expect(fetchMock.mock.calls.some(([url]) => String(url).includes('/ai-agent-session/requests?'))).toBe(true);
                    expect(sendMessage).toHaveBeenCalledTimes(sends + 1);
                    expectRetry(sendMessage.mock.calls.at(-1)!, original);
                }
                act(() => subscriber?.(retryEvent(sendMessage.mock.calls.at(-1)![3]!)));
                await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
                expect(sendMessage).toHaveBeenCalledTimes(8);
                expect(result.current.deliveryState).toBeNull();
                expect(result.current.error).toBe('The send result is unknown. Check the conversation, then send again.');
                expect(result.current.messages.some(message => message.role === 'user')).toBe(false);
                expect(result.current.acceptedInput).toBeNull();
            } finally { unmount(); vi.useRealTimers(); }
        });

        it('does not resend a first message that the queue already accepted', async () => {
            vi.useFakeTimers();
            let subscriber: SignalingSubscriber | null = null;
            let queued: unknown[] = [];
            stubFirstSnapshotMissing(() => queued);
            const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
            const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'need-retry-queued',
                subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
            try {
                act(() => { result.current.start('Check the backups'); });
                const original = sendMessage.mock.calls[0];
                const input = original[1] as { client_message_id: string };
                act(() => subscriber?.(retryEvent(sendMessage.mock.calls.at(-1)![3]!)));
                queued = [{ requestId: 'durable', clientMessageId: input.client_message_id, state: 'queued', acceptedAtMs: 1 }];
                await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
                expect(sendMessage).toHaveBeenCalledTimes(1);
                expect(result.current.deliveryState).toBeNull();
                expect(result.current.acceptedInput?.id).toBe(input.client_message_id);
            } finally { unmount(); vi.useRealTimers(); }
        });

        it('treats the retry code without the retryable flag as an ordinary rejection', async () => {
            let subscriber: SignalingSubscriber | null = null;
            stubFirstSnapshotMissing(() => []);
            const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
            const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'need-retry-final',
                subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
            act(() => { result.current.start('Restart the service'); });
            const id = sendMessage.mock.calls[0][3]!;
            await act(async () => subscriber?.({ request_id: id, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
                signaling_data: { request_id: id, seq: 0, kind: 'error',
                    error: { message: 'stop', error_code: deskErrorCodeEnum.ACTION_NEED_RETRY, retryable: false } } }));
            expect(result.current.deliveryState).toBeNull();
            expect(result.current.error).toBe('stop');
            unmount();
        });
    });
    it('queries the stored message before retrying and does not resend an accepted input', async () => {
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, _id?: string): string => { throw new Error('Receipt lost'); });
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'delivery-stored',
            subscribe: () => () => undefined, sendMessage }));
        act(() => { result.current.start('Already stored'); });
        const payload = sendMessage.mock.calls[0][1] as { client_message_id: string };
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'stored-session', seq: 1, active: false,
            messages: [{ id: payload.client_message_id, role: 'user', text: 'Already stored' }],
        } }) }));
        act(() => result.current.refreshSnapshot());
        await waitFor(() => expect(result.current.acceptedInput?.id).toBe(payload.client_message_id));
        expect(sendMessage).toHaveBeenCalledTimes(1);
        expect(result.current.deliveryState).toBeNull();
        expect(result.current.acceptedInput?.id).toBe(payload.client_message_id);
        unmount();
    });
    it('accepts directory acknowledgements only for the exact response type and conversation request', async () => {
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _data?: unknown, _to?: string) => 'directory-wire');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'directory-ack', connected: true,
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        await waitFor(() => expect(result.current.hydrating).toBe(false));
        act(() => { expect(result.current.updateDirectory({ kind: 'select_directory', path: '/private/tmp/test', purpose: 'test', expected_revision: 0 }, 'timeout')).toBe(true); });
        const request = sendMessage.mock.calls.at(-1)?.[1] as { conversation_id: string; client_request_id: string };
        const ack = { request_id: 'directory-wire', signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_OBJECT_CONTEXT_UPDATED,
            signaling_data: { conversation_id: request.conversation_id, client_request_id: request.client_request_id, changed: true } };
        act(() => subscriber?.({ ...ack, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_CONTEXT_UPDATED }));
        expect(result.current.contextUpdating).toBe(true);
        act(() => subscriber?.({ ...ack, signaling_data: { ...ack.signaling_data, conversation_id: 'another-conversation' } }));
        expect(result.current.contextUpdating).toBe(true);
        act(() => subscriber?.({ ...ack, signaling_data: { ...ack.signaling_data, client_request_id: 'another-request' } }));
        expect(result.current.contextUpdating).toBe(true);
        await act(async () => subscriber?.(ack));
        expect(result.current.contextUpdating).toBe(false);
        unmount();
    });
    it('keeps a directory failure through a valid snapshot until the next directory operation', async () => {
        let subscriber: SignalingSubscriber | null = null;
        const fetchSnapshot = vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) });
        vi.stubGlobal('fetch', fetchSnapshot);
        const sendMessage = vi.fn((_type: number, _data?: unknown, _to?: string) => 'directory-wire');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'directory-privacy', connected: true,
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        await waitFor(() => expect(result.current.hydrating).toBe(false));
        const operation = { kind: 'select_directory' as const, path: '/Users/example/Documents', purpose: 'test', expected_revision: 0 };
        act(() => { expect(result.current.updateDirectory(operation, 'timeout')).toBe(true); });
        const request = sendMessage.mock.calls.at(-1)?.[1] as { conversation_id: string; client_request_id: string };
        const message = 'macOS may be waiting for a permission dialog on the device screen.';
        fetchSnapshot.mockResolvedValue({ ok: true, json: async () => ({ data: { ...snapshotFields,
            sessionId: 'directory-privacy-session', seq: 1, active: false,
            messages: [{ id: 'reply', role: 'assistant', text: 'Earlier assistant reply' }] } }) });
        await act(async () => subscriber?.({ request_id: 'directory-wire', signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_OBJECT_CONTEXT_UPDATED,
            signaling_data: { ...request, changed: false, error: message } }));
        await waitFor(() => expect(result.current.messages.some(m => m.text === 'Earlier assistant reply')).toBe(true));
        expect(result.current.error).toBe(message);
        act(() => { expect(result.current.updateDirectory(operation, 'timeout')).toBe(true); });
        expect(result.current.error).toBeNull();
        unmount();
    });
    it('restores a pending directory proposal as permission required, not a missing-answer error', async () => {
        localStorage.setItem('ai-agent-conversation:pending-directory', 'saved-conversation');
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'saved-conversation', seq: 10, active: false,
            fileScope: { revision: 1, directories: [{ requestId: 'directory-request', canonicalPath: '/private/tmp/test',
                purpose: 'report', state: 'pending', source: 'model_proposal', referenceExpiresAt: '2030-01-01T00:00:00Z' }] },
            messages: [{ id: 'user-1', role: 'user', text: 'create a report' }],
        } }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'pending-directory', connected: true,
            subscribe: () => () => undefined, sendMessage: () => 'select' }));
        await waitFor(() => expect(result.current.status).toBe('permission_required'));
        expect(result.current.error).toBeNull();
        expect(result.current.fileScope.revision).toBe(1);
        unmount();
    });
    it('shows a turn paused on a proposal as awaiting approval, then continuing once decided', async () => {
        localStorage.setItem('ai-agent-conversation:decision-pause', 'paused-conversation');
        const receipt = { id: 'receipt', role: 'tool', toolCallId: 'call-1', toolOk: true,
            text: JSON.stringify({ proposal_id: 'p1', status: 'pending', awaiting_decision: true }) };
        const paused = { ...snapshotFields, sessionId: 'paused-conversation', seq: 10, active: false,
            decisionPause: { kind: 'skill', requestId: 'p1', toolCallId: 'call-1', awaitingOwner: true },
            messages: [{ id: 'user-1', role: 'user', text: 'save this as a skill' },
                { id: 'agent-1', role: 'assistant', text: '', toolCalls: [{ id: 'call-1', name: 'skill_propose', argumentsJson: '{}' }] },
                receipt] };
        let snapshot: Record<string, unknown> = paused;
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => ({ data: snapshot }) })));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'decision-pause', connected: true,
            subscribe: () => () => undefined, sendMessage: () => 'select' }));
        await waitFor(() => expect(result.current.status).toBe('decision_required'));
        expect(result.current.error).toBeNull();
        expect(result.current.decisionPause).toMatchObject({ requestId: 'p1', awaitingOwner: true });
        expect(result.current.tools[0].decision).toEqual({ kind: 'skill', requestId: 'p1', state: 'pending', awaitingOwner: true });
        snapshot = { ...paused, seq: 11, messages: [...paused.messages, { id: 'skill-decision:p1:2', role: 'system_event',
            text: JSON.stringify({ event: 'skill_proposal_decided', proposal_id: 'p1', status: 'approved', decided_by: 'approval_ai', reason: 'Useful' }) }] };
        await act(async () => { await result.current.refreshSnapshot(); });
        await waitFor(() => expect(result.current.status).toBe('resuming'));
        expect(result.current.tools[0].decision).toMatchObject({ state: 'approved', decidedBy: 'approval_ai', reason: 'Useful' });
        unmount();
        localStorage.removeItem('ai-agent-conversation:decision-pause');
    });
    it('routes a selectable directory decision to the live connection of the device recorded in the snapshot', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'account-session', seq: 10, active: false, messages: [],
            fileScope: { revision: 2, directories: [{ requestId: 'original-directory', deviceRef: 'device-a',
                canonicalPath: '/work', purpose: 'report', state: 'approved', source: 'owner_selection', referenceExpiresAt: '' }] },
        } }) }));
        const sendMessage = vi.fn((_type: number, _payload?: unknown, _to?: string) => 'directory-wire');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: '', conversationStorageScope: 'personal:directory',
            initialConversationId: 'account-conversation', connected: true, subscribe: () => () => undefined, sendMessage }));
        await waitFor(() => expect(result.current.fileScope.revision).toBe(2));
        const revoke = { kind: 'revoke_directory' as const, directory_request_id: 'original-directory', expected_revision: 2 };
        // Without a live connection for the device nothing is sent.
        act(() => { expect(result.current.updateDirectory(revoke, 'timeout', 'device-b', () => undefined)).toBe(false); });
        expect(sendMessage).not.toHaveBeenCalledWith(SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
            expect.anything(), expect.anything());
        const connectionFor = (device: string) => ({ 'device-a': 'connection-a' } as Record<string, string>)[device];
        act(() => { expect(result.current.updateDirectory(revoke, 'timeout', 'device-b', connectionFor)).toBe(true); });
        expect(sendMessage).toHaveBeenCalledWith(SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
            expect.objectContaining({ conversation_target: 'selectable_devices', operation: revoke }), 'connection-a');
        unmount();
    });
    it('selects live resources on the requested device and freezes only admitted attachments', async () => {
        const liveAttachment = (deviceRef: string) => ({
            id: `live-${deviceRef}`, deviceRef, kind: 'interactive_session', providerId: 'document.live',
            capabilityId: 'document.live.inspect', displaySummary: 'live document', state: 'active',
            createdAtUnixMs: 1, expiresAtUnixMs: Date.now() + 60_000,
        });
        stubSnapshotFetch(async () => ({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'account-session', seq: 10, active: false, messages: [],
            contextAttachments: ['device-a', 'device-b'].map(liveAttachment),
        } }) }));
        const sendMessage = vi.fn((_type: number, _payload?: unknown, _to?: string, id?: string) => id ?? 'context-wire');
        let subscriber: SignalingSubscriber | null = null;
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: '', conversationStorageScope: 'personal:live',
            initialConversationId: 'account-conversation', targetRefs: ['device-b'], connected: true,
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        await waitFor(() => expect(result.current.attachments).toHaveLength(2));
        act(() => { expect(result.current.updateContext(['document.live.inspect'], 'device-b')).toBe(true); });
        const payload = sendMessage.mock.calls.find(call => call[0] === SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_CONTEXT)?.[1] as
            { conversation_id: string; client_request_id: string };
        expect(sendMessage).toHaveBeenCalledWith(SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_CONTEXT,
            expect.objectContaining({ conversation_target: 'selectable_devices', selected_capability_ids: ['document.live.inspect'] }), 'device-b');
        act(() => subscriber?.({ signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_CONTEXT_UPDATED, request_id: 'context-wire',
            signaling_data: { ...payload, changed: true } }));
        act(() => { expect(result.current.start('Read the open document')).toBe(true); });
        expect(sendMessage).toHaveBeenCalledWith(SIGNALING_TYPE_CODE_ASK_AI_AGENT,
            expect.objectContaining({ target_refs: ['device-b'], selected_capability_ids: [], selected_attachment_ids: ['live-device-b'] }),
            undefined, expect.any(String));
        unmount();
    });
    it('pages each selectable preview on its original device even when preview IDs match', async () => {
        let subscriber: SignalingSubscriber | null = null;
        stubSnapshotFetch(async () => ({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'account-session', seq: 10, active: false, messages: [],
        } }) }));
        const sendMessage = vi.fn((_type: number, _payload?: unknown, _to?: string, id?: string) => id ?? 'page-wire');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: '', conversationStorageScope: 'personal:preview',
            initialConversationId: 'account-conversation', targetRefs: ['device-a', 'device-b'], connected: true,
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        await waitFor(() => expect(result.current.sessionId).toBe('account-session'));
        act(() => { expect(result.current.start('Preview the two documents')).toBe(true); });
        const requestId = sendMessage.mock.calls.find(([type]) => type === SIGNALING_TYPE_CODE_ASK_AI_AGENT)?.[3];
        const frame = { descriptor: { preview_id: 'preview', page_count: 3 }, page: { page: 1 }, preview_data_url: 'data:image/png;base64,AAAA' };
        act(() => {
            ['device-a', 'device-b'].forEach((device, seq) => subscriber?.({ request_id: requestId,
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, signaling_data: {
                    request_id: requestId, seq: seq + 1, kind: 'document_preview', document_preview: frame, document_preview_target_ref: device,
                } }));
        });
        expect(result.current.documentPreviews.map(preview => preview.deviceRef)).toEqual(['device-a', 'device-b']);
        act(() => { expect(result.current.requestDocumentPreviewPage('preview', 2, 'device-b')).toBe(true); });
        expect(sendMessage).toHaveBeenLastCalledWith(SIGNALING_TYPE_CODE_REQUEST_DOCUMENT_PREVIEW_PAGE,
            { conversation_id: 'account-session', conversation_target: 'selectable_devices', preview_id: 'preview', page: 2, spec_version: 1 }, 'device-b');
        act(() => subscriber?.({ request_id: 'page-wire', signaling_type: SIGNALING_TYPE_CODE_DOCUMENT_PREVIEW_PAGE_UPDATED,
            signaling_data: { conversation_id: 'account-session', preview_id: 'preview', page: 2,
                frame: { page: { page: 2 }, preview_data_url: 'data:image/png;base64,BBBB' } },
        }));
        expect(result.current.documentPreviews.map(preview => preview.page.page)).toEqual([1, 2]);
        unmount();
    });
    it.each([
        [undefined, 'model context compression failed: stale_context'],
        [deskErrorCodeEnum.AGENT_SAME_TOOL_REPEAT_LIMIT,
            'This turn reached the tool call limit. Previous results were saved. Send “continue” to resume.'],
        [deskErrorCodeEnum.SCHEDULE_MODEL_BUDGET_EXCEEDED,
            'The scheduled task has insufficient model-token budget remaining. This model request was not sent. Review the task budget before running it again.'],
    ])('restores and localizes durable terminal error code %s in a newly opened page', async (errorCode, expected) => {
        localStorage.setItem('ai-agent-conversation:restore-error', 'saved-conversation');
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'saved-conversation', seq: 10, active: false,
            terminalError: { message: 'model context compression failed: stale_context', error_code: errorCode },
            messages: [{ id: 'user-1', role: 'user', text: 'continue' }],
        } }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'restore-error', connected: true,
            subscribe: () => () => undefined, sendMessage: () => 'select' }));
        await waitFor(() => expect(result.current.error).toBe(expected));
        expect(result.current.status).toBe('error');
        unmount();
    });
    it.each([
        [undefined, 'Context authorization expired.'],
        [deskErrorCodeEnum.SCHEDULE_MODEL_BUDGET_EXCEEDED,
            'The scheduled task has insufficient model-token budget remaining. This model request was not sent. Review the task budget before running it again.'],
    ])('keeps localized turn error code %s after refresh and clears it on a new turn', async (errorCode, expected) => {
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'failed-session', seq: 10, active: false,
            messages: [{ id: 'user-1', role: 'user', text: 'continue' }],
        } }) }));
        const sendMessage = vi.fn((type: number) => type === SIGNALING_TYPE_CODE_SELECT_AI_AGENT_SESSION
            ? 'session-request' : 'turn-request');
        const { result } = renderHook(() => useAiAgentChat({ deskId: 'failed-desk', connected: true,
            subscribe: (handler) => { subscriber = handler; return () => undefined; }, sendMessage }));
        act(() => subscriber?.({ request_id: 'session-request',
            signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED,
            signaling_data: { revision: 1, target: { target_id: 'desktop', display_name: 'Desktop',
                foreground: true, remote_desktop_ready: true, terminal_ready: true, file_ready: true, agent_ready: true } },
            response_state: { error_code: 0, message: '' },
        }));
        act(() => { expect(result.current.start('continue')).toBe(true); });
        await act(async () => subscriber?.({ request_id: 'turn-request',
            signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
            signaling_data: { request_id: 'turn-request', seq: 1, kind: 'error', error: { message: 'Context authorization expired.', error_code: errorCode } },
        }));
        await waitFor(() => expect(result.current.messages.at(-1)?.text).toBe('continue'));
        expect(result.current.deliveryState).toBeNull();
        expect(result.current.error).toBe(expected);
        expect(result.current.status).toBe('error');
        act(() => { expect(result.current.start('another question')).toBe(true); });
        expect(result.current.error).toBeNull();
        act(() => result.current.reset());
        expect(result.current.error).toBeNull();
    });


    it('opens history through its continuation id without sending a cancel or a question', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'old-session', seq: 1, active: false, messages: [],
        } }) }));
        const sendMessage = vi.fn();
        const { result } = renderHook(() => useAiAgentChat({ deskId: 'desk-history',
            subscribe: () => () => undefined, sendMessage }));
        act(() => { expect(result.current.selectConversation('old-conversation')).toBe(true); });
        await waitFor(() => expect(result.current.hydrating).toBe(false));
        expect(fetch).toHaveBeenCalledWith(expect.stringContaining('conversation=old-conversation'), expect.anything());
        expect(localStorage.getItem('ai-agent-conversation:desk-history')).toBe('old-conversation');
        expect(sendMessage).not.toHaveBeenCalled();
    });

    it('opens an attention deep link ahead of the last locally selected conversation', async () => {
        localStorage.setItem('ai-agent-conversation:attention-device', 'previous-conversation');
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'attention-session', seq: 1, active: false, messages: [],
        } }) }));
        const sendMessage = vi.fn();
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: 'current-connection', conversationStorageScope: 'attention-device',
            initialConversationId: 'requested-conversation',
            subscribe: () => () => undefined, sendMessage,
        }));
        await waitFor(() => expect(result.current.hydrating).toBe(false));
        expect(fetch).toHaveBeenCalledWith(
            expect.stringContaining('conversation=requested-conversation'), expect.anything(),
        );
        expect(sendMessage).not.toHaveBeenCalled();
        unmount();
    });

    it('switches and creates conversations while a previous turn keeps running', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'other', requestId: 'remote-turn', seq: 1, active: true, messages: [],
        } }) }));
        const sendMessage = vi.fn().mockReturnValue('original-turn');
        const { result } = renderHook(() => useAiAgentChat({ deskId: 'parallel', subscribe: () => () => undefined, sendMessage }));
        act(() => { result.current.start('original question'); });
        act(() => { expect(result.current.selectConversation('other')).toBe(true); });
        await waitFor(() => expect(result.current.hydrating).toBe(false));
        expect(result.current.turnRunning).toBe(true);
        expect(sendMessage).toHaveBeenCalledTimes(1);
        act(() => { result.current.reset(); });
        expect(result.current.turnRunning).toBe(false);
        expect(sendMessage).toHaveBeenCalledTimes(1);
        act(() => { result.current.start('new question'); });
        expect(sendMessage).toHaveBeenCalledTimes(2);
        act(() => { result.current.forgetConversation('other'); });
        expect(result.current.messages[0].text).toBe('new question');
    });

    beforeEach(() => localStorage.clear());
    afterEach(() => {
        vi.useRealTimers();
        vi.unstubAllGlobals();
    });

    it('selects the only AI Agent desktop session before enabling turns', async () => {
        let subscriber: SignalingSubscriber | null = null;
        const sendMessage = vi.fn((type: number) => type ===
            SIGNALING_TYPE_CODE_SELECT_AI_AGENT_SESSION
            ? 'session-request-1'
            : 'agent-request-1');
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            connected: true,
            subscribe: (handler) => {
                subscriber = handler;
                return () => { subscriber = null; };
            },
            sendMessage,
        }));

        await waitFor(() => expect(sendMessage).toHaveBeenCalledWith(
            SIGNALING_TYPE_CODE_SELECT_AI_AGENT_SESSION,
            {},
            'desk-1',
        ));
        expect(result.current.sessionTargetReady).toBe(false);
        expect(result.current.start('too early')).toBe(false);

        act(() => {
            subscriber?.({
                request_id: 'session-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED,
                signaling_data: {
                    revision: 3,
                    target: {
                        target_id: 'target-a',
                        display_name: 'Desktop A',
                        session_type: 'wayland',
                        seat: 'seat0',
                        foreground: true,
                        remote_desktop_ready: true,
                        terminal_ready: true,
                        file_ready: true,
                        agent_ready: true,
                    },
                },
                response_state: { error_code: 0, message: '' },
            });
        });

        expect(result.current.sessionTargetReady).toBe(true);
        expect(result.current.sessionTarget?.target_id).toBe('target-a');
        expect(result.current.start('continue')).toBe(true);
    });

    it('requires an explicit AI Agent target when the host returns many', async () => {
        let subscriber: SignalingSubscriber | null = null;
        const sendMessage = vi.fn((type: number) => type ===
            SIGNALING_TYPE_CODE_SELECT_AI_AGENT_SESSION
            ? 'session-request-1'
            : 'agent-request-1');
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            connected: true,
            subscribe: (handler) => {
                subscriber = handler;
                return () => { subscriber = null; };
            },
            sendMessage,
        }));
        await waitFor(() => expect(sendMessage).toHaveBeenCalledTimes(1));

        act(() => {
            subscriber?.({
                request_id: 'session-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED,
                signaling_data: {
                    revision: 2,
                    targets: [{
                        target_id: 'target-a',
                        display_name: 'Desktop A',
                        foreground: true,
                        remote_desktop_ready: true,
                        terminal_ready: true,
                        file_ready: true,
                        agent_ready: true,
                    }, {
                        target_id: 'target-b',
                        display_name: 'Desktop B',
                        foreground: false,
                        remote_desktop_ready: true,
                        terminal_ready: true,
                        file_ready: true,
                        agent_ready: true,
                    }],
                },
                response_state: { error_code: 109, message: 'selection required' },
            });
        });

        expect(result.current.sessionTargetReady).toBe(false);
        expect(result.current.sessionTargets.map((target) => target.target_id)).toEqual([
            'target-a',
            'target-b',
        ]);
        act(() => {
            expect(result.current.selectSessionTarget('target-b')).toBe(true);
        });
        expect(sendMessage).toHaveBeenLastCalledWith(
            SIGNALING_TYPE_CODE_SELECT_AI_AGENT_SESSION,
            { session_target_id: 'target-b' },
            'desk-1',
        );
    });

    it('restores browser-safe attachment metadata with the durable conversation', async () => {
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        vi.stubGlobal('fetch', vi.fn(async () => ({
            ok: true,
            json: async () => ({
                data: {
                    ...snapshotFields,
                    sessionId: 'session-1',
                    seq: 1,
                    messages: [],
                    contextAttachments: [{
                        id: 'attachment-1',
                        kind: 'interactive_session',
                        providerId: 'desktop.ui',
                        capabilityId: 'desktop.ui.inspect',
                        displaySummary: 'current interactive session',
                        createdAtUnixMs: 100,
                        expiresAtUnixMs: 200,
                        state: 'stale',
                        staleReason: 'worker_respawned',
                    }],
                },
            }),
        })));
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage: () => 'request',
        }));

        await waitFor(() => expect(result.current.hydrating).toBe(false));
        expect(result.current.attachments).toEqual([
            expect.objectContaining({
                capabilityId: 'desktop.ui.inspect',
                state: 'stale',
                staleReason: 'worker_respawned',
            }),
        ]);
    });

    it.each([['execution failed: command timed out after 240000 ms', 'failed', 'failed'], ['exit_code=0\n12G /example', 'completed', 'ok']])('shows a durable command receipt without waiting for an AI answer: %s', async (output, toolStatus, expected) => {
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        vi.stubGlobal('fetch', vi.fn(async () => ({
            ok: true,
            json: async () => ({ data: {
                ...snapshotFields,
                sessionId: 'session-1', seq: 34, active: false,
                messages: [
                    { id: 'call', role: 'assistant', text: '', toolCalls: [{ id: 'command-1', name: 'command_run', argumentsJson: '{}' }] },
                    { id: 'running', role: 'tool', toolCallId: 'command-1', backgroundTaskId: 'exec-1', toolStatus: 'running', text: '{"status":"background_running"}' },
                    { id: 'waiting', role: 'assistant', text: 'Waiting for the background command.' },
                    { id: 'finished', role: 'untrusted_output', toolCallId: 'command-1', backgroundTaskId: 'exec-1', toolStatus, text: output },
                ],
            } }),
        })));
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1', subscribe: () => () => undefined, sendMessage: () => 'request',
        }));
        await waitFor(() => expect(result.current.hydrating).toBe(false));
        expect(result.current.messages).toEqual([
            expect.objectContaining({ id: 'tool-call-command-1', role: 'tool_call', toolCallId: 'command-1' }),
            { id: 'waiting', role: 'assistant', text: 'Waiting for the background command.' },
            { id: 'finished', role: 'tool_result', toolCallId: 'command-1', text: output },
        ]);
        expect(result.current.tools[0].status).toBe(expected);
        expect(result.current.status).toBe('done');
    });

    it.each([
        ['file_update_text', 'text_file_mutation'], ['file_delete_text', 'text_file_mutation'],
        ['file_create_text', 'text_create'], ['file_restore_changes', 'restore_changes'],
    ])('renders a successful %s recovery receipt outside the folded tool payload', async (name, kind) => {
        const recovery = { recovery_id: 'b'.repeat(64), created_at_unix_ms: 1000, expires_at_unix_ms: 2000, cleanup_pending: false };
        const values = {
            text_file_mutation: { operation: name === 'file_update_text' ? 'update' : 'delete', verified: true,
                original_file_name: 'notes.txt', original_size_bytes: 3, original_sha256: 'a'.repeat(64), updated_file: null, recovery },
            text_create: { artifact: { file_name: 'notes.txt', size_bytes: 3, digest_sha256: 'a'.repeat(64) }, recovery },
            restore_changes: { results: [{ root: { kind: 'cwd', path: '/project' }, authorization_source: 'command_policy',
                rel_path: 'notes.txt', outcome: 'conflict' }], file_changes: { snapshot: { state: 'skipped', reason: 'storage_unavailable' },
                recovery_id: null, started_at_unix_ms: 1, finished_at_unix_ms: 2, roots: [], changes: [], truncated: false } },
        };
        const output = JSON.stringify({ result: 'verified', output: { kind, value: values[kind as keyof typeof values] } });
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'session-1', seq: 34, active: false, messages: [
                { id: 'call', role: 'assistant', text: '', toolCalls: [{ id: 'file-1', name, argumentsJson: '{}' }] },
                { id: 'finished', role: 'tool', toolCallId: 'file-1', toolStatus: 'completed', text: output },
            ],
        } }) })));
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1', subscribe: () => () => undefined, sendMessage: () => 'request',
        }));
        await waitFor(() => expect(result.current.hydrating).toBe(false));
        expect(result.current.messages).toEqual([
            expect.objectContaining({ role: 'tool_call', toolCallId: 'file-1' }),
            { id: 'finished', role: 'tool_result', toolCallId: 'file-1', text: output },
        ]);
        expect(result.current.tools[0].status).toBe('ok');
    });

    it('attaches only the opaque owner-selected window reference', () => {
        const sendMessage = vi.fn(() => 'window-request-1');
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage,
        }));
        const objectRef = {
            token: 'opaque-window',
            snapshot_id: 'worker-1:7',
            object_kind: 'window' as const,
        };

        act(() => {
            expect(result.current.attachWindow(objectRef, 'Calculator')).toBe(true);
        });
        expect(sendMessage).toHaveBeenLastCalledWith(
            SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
            expect.objectContaining({
                conversation_target: 'fixed_device',
                operation: {
                    kind: 'attach_window',
                    object_ref: objectRef,
                    display_summary: 'Calculator',
                },
            }),
            'desk-1',
        );
        const payload = sendMessage.mock.calls.at(-1)?.[1] as Record<string, unknown>;
        expect(JSON.stringify(payload)).not.toMatch(/handle|process_id|coordinate/);
    });

    it('shows context compression only until the stream moves on', async () => {
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        const sendMessage = vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id!);
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'compressing',
            subscribe: handler => { subscriber = handler; return () => undefined; }, sendMessage }));
        try {
            act(() => { result.current.start('Long task'); });
            const request_id = sendMessage.mock.calls[0][3]!;
            const emit = (seq: number, data: Record<string, unknown>) => act(() => subscriber?.({ request_id,
                signaling_type: data.status === 'accepted' ? SIGNALING_TYPE_CODE_AI_AGENT_UPDATED : SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, signaling_data: { request_id, seq, ...data } }));
            emit(1, { kind: 'status', status: 'accepted' });
            expect(result.current.contextCompressing).toBe(false);
            emit(2, { kind: 'status', status: 'context_compressing', checkpoint_generation: 1 });
            expect(result.current.contextCompressing).toBe(true);
            emit(3, { kind: 'partial', partial_summary: 'continuing' });
            expect(result.current.contextCompressing).toBe(false);
            emit(4, { kind: 'status', status: 'context_compressing', checkpoint_generation: 2 });
            expect(result.current.contextCompressing).toBe(true);
            emit(5, { kind: 'error', error: { message: 'compression failed' } });
            expect(result.current.contextCompressing).toBe(false);
        } finally { unmount(); }
    });

    it('loads earlier pages until a summarized source message is present', async () => {
        localStorage.setItem('ai-agent-conversation:desk-reveal', 'conversation-1');
        const page = (seq: number, ids: string[], cursor?: string) => ({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'session-1', seq, active: false,
            messages: ids.map(id => ({ id, role: 'user', text: id })),
            messagePage: { hasMore: !!cursor, nextBeforeMessageId: cursor ?? null, limit: 100 },
            contextAttachments: [],
        } }) });
        const fetchMock = vi.fn()
            .mockResolvedValueOnce(page(7, ['m5', 'm6'], 'm5'))
            .mockResolvedValueOnce(page(7, ['m3', 'm4'], 'm3'))
            .mockResolvedValueOnce(page(7, ['m1', 'm2']));
        stubSnapshotFetch(fetchMock);
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-reveal', subscribe: () => () => undefined, sendMessage: () => 'request' }));
        await waitFor(() => expect(result.current.hydrating).toBe(false));
        let found = false;
        await act(async () => { found = await result.current.revealMessage('m1'); });
        expect(found).toBe(true);
        expect(fetchMock.mock.calls[1]?.[0]).toContain('message_before=m5');
        expect(fetchMock.mock.calls[2]?.[0]).toContain('message_before=m3');
        expect(result.current.messages.map(message => message.id)).toEqual(['m1', 'm2', 'm3', 'm4', 'm5', 'm6']);
        await act(async () => { found = await result.current.revealMessage('missing'); });
        expect(found).toBe(false);
        expect(fetchMock).toHaveBeenCalledTimes(3);
    });

    it('prepends an older page only for the same durable snapshot', async () => {
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        const fetchMock = vi.fn()
            .mockResolvedValueOnce({
                ok: true,
                json: async () => ({ data: {
                    ...snapshotFields,
                    sessionId: 'session-1',
                    seq: 7,
                    active: false,
                    messages: [
                        { id: 'm2', role: 'user', text: 'newer question' },
                        { id: 'm3', role: 'assistant', text: 'newer answer' },
                    ],
                    messagePage: { hasMore: true, nextBeforeMessageId: 'm2', limit: 100 },
                    contextAttachments: [],
                } }),
            })
            .mockResolvedValueOnce({
                ok: true,
                json: async () => ({ data: {
                    ...snapshotFields,
                    sessionId: 'session-1',
                    seq: 7,
                    active: false,
                    messages: [
                        { id: 'm1', role: 'assistant', text: 'older answer' },
                        { id: 'm2', role: 'user', text: 'newer question' },
                    ],
                    messagePage: { hasMore: false, limit: 100 },
                    contextAttachments: [],
                } }),
            });
        stubSnapshotFetch(fetchMock);
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage: () => 'request',
        }));

        await waitFor(() => expect(result.current.hydrating).toBe(false));
        expect(result.current.hasMoreMessages).toBe(true);
        await act(async () => { await result.current.loadOlderMessages(); });

        expect(fetchMock.mock.calls[1]?.[0]).toContain('message_before=m2');
        expect(result.current.messages.map((message) => message.id)).toEqual(['m1', 'm2', 'm3']);
        expect(result.current.hasMoreMessages).toBe(false);
    });

    it('keeps expanded history and its cursor across live snapshot refreshes', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        const response = (seq: number, ids: string[], hasMore: boolean, cursor?: string) => ({
            ok: true,
            json: async () => ({ data: {
                ...snapshotFields,
                sessionId: 'session-1', seq, active: false,
                messages: ids.map(id => ({ id, role: 'assistant', text: `${id} at ${seq}` })),
                messagePage: { hasMore, nextBeforeMessageId: cursor },
            } }),
        });
        const fetchMock = vi.fn()
            .mockResolvedValueOnce(response(7, ['m3', 'm4'], true, 'm3'))
            .mockResolvedValueOnce(response(7, ['m2', 'm3'], true, 'm2'))
            .mockResolvedValueOnce(response(8, ['m4', 'm5'], true, 'm4'))
            .mockResolvedValueOnce(response(8, ['m1', 'm2'], false))
            .mockResolvedValue(response(9, ['m4', 'm5'], true, 'm4'));
        stubSnapshotFetch(fetchMock);
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1', subscribe: () => () => undefined, sendMessage: () => 'request',
        }));
        await act(async () => { await Promise.resolve(); });
        await act(async () => { await result.current.loadOlderMessages(); });
        await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
        expect(result.current.messages.map(message => message.id)).toEqual(['m2', 'm3', 'm4', 'm5']);
        expect(result.current.messages.find(message => message.id === 'm4')?.text).toBe('m4 at 8');
        await act(async () => { await result.current.loadOlderMessages(); });
        expect(fetchMock.mock.calls[3]?.[0]).toContain('message_before=m2');
        await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
        expect(result.current.messages.map(message => message.id)).toEqual(['m1', 'm2', 'm3', 'm4', 'm5']);
        expect(result.current.hasMoreMessages).toBe(false);
        unmount();
    });

    it.each([false, true])('handles a pending history page when conversation changes: %s', async (switchConversation) => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        const response = (sessionId: string, seq: number, ids: string[]) => ({
            ok: true,
            json: async () => ({ data: {
                ...snapshotFields, sessionId, seq, active: false,
                messages: ids.map(id => ({ id, role: 'assistant', text: `${id} at ${seq}` })),
                messagePage: { hasMore: true, nextBeforeMessageId: ids[0] },
            } }),
        });
        let resolveOlder!: (value: ReturnType<typeof response>) => void;
        const fetchMock = vi.fn()
            .mockResolvedValueOnce(response('session-1', 7, ['m2']))
            .mockImplementationOnce(() => new Promise(resolve => { resolveOlder = resolve; }))
            .mockResolvedValue(response(switchConversation ? 'session-2' : 'session-1', 8, ['m2', 'm3']));
        stubSnapshotFetch(fetchMock);
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1', subscribe: () => () => undefined, sendMessage: () => 'request',
        }));
        await act(async () => { await Promise.resolve(); });
        let loading!: Promise<void>;
        act(() => { loading = result.current.loadOlderMessages(); });
        if (switchConversation) {
            await act(async () => { expect(result.current.selectConversation('conversation-2')).toBe(true); });
        } else {
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
        }
        await act(async () => {
            resolveOlder(response('session-1', 7, ['m1', 'm2']));
            await loading;
        });
        expect(result.current.messages.map(message => message.id)).toEqual(
            switchConversation ? ['m2', 'm3'] : ['m1', 'm2', 'm3'],
        );
        expect(result.current.messages.find(message => message.id === 'm2')?.text).toBe('m2 at 8');
        expect(result.current.loadingOlderMessages).toBe(false);
        unmount();
    });

    it('ignores an older durable snapshot that resolves after a newer one', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        const pending: Array<(response: {
            ok: boolean;
            json: () => Promise<unknown>;
        }) => void> = [];
        stubSnapshotFetch(vi.fn(() => new Promise((resolve) => pending.push(resolve))));
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage: () => 'request',
        }));

        await act(async () => {
            await Promise.resolve();
        });
        expect(pending).toHaveLength(1);
        await act(async () => {
            await vi.advanceTimersByTimeAsync(2_000);
        });
        expect(pending).toHaveLength(2);

        await act(async () => {
            pending[1]({
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'session-1',
                        seq: 12,
                        active: false,
                        messages: [{ id: 'answer-12', role: 'assistant', text: 'newest answer' }],
                        contextNotices: [{ id: 'new-notice', turnId: 'new-turn', kind: 'compacted' }],
                        contextAttachments: [],
                        backgroundTasks: [{
                            taskId: 'task-1',
                            callId: 'call-1',
                            providerId: 'browser.control',
                            capabilityId: 'browser.control.semantic',
                            toolName: 'browser_snapshot_page',
                            effect: 'read_device',
                            state: 'succeeded',
                            progressSequence: 12,
                            supportsCancel: false,
                            updatedAt: '2026-08-31T00:00:12Z',
                        }],
                    },
                }),
            });
            await Promise.resolve();
            await Promise.resolve();
        });
        expect(result.current.messages.at(-1)?.text).toBe('newest answer');
        expect(result.current.backgroundTasks[0]?.state).toBe('succeeded');

        await act(async () => {
            pending[0]({
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'session-1',
                        seq: 11,
                        active: true,
                        messages: [{ id: 'answer-11', role: 'assistant', text: 'older answer' }],
                        contextNotices: [{ id: 'old-notice', turnId: 'old-turn', kind: 'restricted' }],
                        contextAttachments: [],
                        backgroundTasks: [{
                            taskId: 'task-1',
                            callId: 'call-1',
                            providerId: 'browser.control',
                            capabilityId: 'browser.control.semantic',
                            toolName: 'browser_snapshot_page',
                            effect: 'read_device',
                            state: 'running',
                            progressSequence: 11,
                            supportsCancel: false,
                            updatedAt: '2026-08-31T00:00:11Z',
                        }],
                    },
                }),
            });
            await Promise.resolve();
            await Promise.resolve();
        });

        expect(result.current.messages.at(-1)?.text).toBe('newest answer');
        expect(result.current.backgroundTasks[0]?.state).toBe('succeeded');
        expect(result.current.running).toBe(false);
        expect(result.current.contextNotices.map(notice => notice.id)).toEqual(['new-notice']);
    });

    it('ignores a tied goal snapshot that resolves after a later request', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        const pending: Array<(response: {
            ok: boolean;
            json: () => Promise<unknown>;
        }) => void> = [];
        stubSnapshotFetch(vi.fn(() => new Promise((resolve) => pending.push(resolve))));
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage: () => 'request',
        }));

        await act(async () => {
            await Promise.resolve();
        });
        expect(pending).toHaveLength(1);
        await act(async () => {
            await vi.advanceTimersByTimeAsync(2_000);
        });
        expect(pending).toHaveLength(2);

        await act(async () => {
            pending[1]({
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'session-1',
                        seq: 12,
                        active: false,
                        messages: [{ id: 'answer-12', role: 'assistant', text: 'newest answer' }],
                        contextNotices: [{ id: 'new-notice', turnId: 'new-turn', kind: 'compacted' }],
                        contextAttachments: [],
                        backgroundTasks: [{
                            taskId: 'task-1',
                            callId: 'call-1',
                            providerId: 'browser.control',
                            capabilityId: 'browser.control.semantic',
                            toolName: 'browser_snapshot_page',
                            effect: 'read_device',
                            state: 'succeeded',
                            progressSequence: 12,
                            supportsCancel: false,
                            updatedAt: '2026-08-31T00:00:12Z',
                        }],
                    },
                }),
            });
            await Promise.resolve();
            await Promise.resolve();
        });
        expect(result.current.messages.at(-1)?.text).toBe('newest answer');
        expect(result.current.backgroundTasks[0]?.state).toBe('succeeded');

        await act(async () => {
            pending[0]({
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'session-1',
                        seq: 12,
                        active: true,
                        goal: { goalId: 'obsolete', state: 'running', goalText: 'Old goal' },
                        messages: [{ id: 'answer-11', role: 'assistant', text: 'older answer' }],
                        contextNotices: [{ id: 'old-notice', turnId: 'old-turn', kind: 'restricted' }],
                        contextAttachments: [],
                        backgroundTasks: [{
                            taskId: 'task-1',
                            callId: 'call-1',
                            providerId: 'browser.control',
                            capabilityId: 'browser.control.semantic',
                            toolName: 'browser_snapshot_page',
                            effect: 'read_device',
                            state: 'running',
                            progressSequence: 11,
                            supportsCancel: false,
                            updatedAt: '2026-08-31T00:00:11Z',
                        }],
                    },
                }),
            });
            await Promise.resolve();
            await Promise.resolve();
        });

        expect(result.current.messages.at(-1)?.text).toBe('newest answer');
        expect(result.current.backgroundTasks[0]?.state).toBe('succeeded');
        expect(result.current.running).toBe(false);
        expect(result.current.goal).toBeNull();
        expect(result.current.contextNotices.map(notice => notice.id)).toEqual(['new-notice']);
    });

    it('isolates an old request after the selected conversation changes', async () => {
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        const pending: Array<(response: {
            ok: boolean;
            json: () => Promise<unknown>;
        }) => void> = [];
        stubSnapshotFetch(vi.fn(() => new Promise((resolve) => pending.push(resolve))));
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage: () => 'request',
        }));

        await act(async () => {
            await Promise.resolve();
        });
        expect(pending).toHaveLength(1);

        await act(async () => {
            window.dispatchEvent(new StorageEvent('storage', {
                key: 'ai-agent-conversation:desk-1',
                newValue: 'conversation-2',
            }));
            await Promise.resolve();
        });
        expect(pending).toHaveLength(2);

        await act(async () => {
            pending[1]({
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'session-2',
                        seq: 1,
                        active: false,
                        messages: [{ id: 'new', role: 'assistant', text: 'new conversation' }],
                        contextAttachments: [],
                    },
                }),
            });
            await Promise.resolve();
            await Promise.resolve();
        });
        expect(result.current.messages.at(-1)?.text).toBe('new conversation');

        await act(async () => {
            pending[0]({
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'session-1',
                        seq: 99,
                        active: false,
                        messages: [{ id: 'old', role: 'assistant', text: 'old conversation' }],
                        contextAttachments: [],
                    },
                }),
            });
            await Promise.resolve();
            await Promise.resolve();
        });
        expect(result.current.messages.at(-1)?.text).toBe('new conversation');
    });

    it('lets a later request move the watermark to a replacement server session', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        const pending: Array<(response: {
            ok: boolean;
            json: () => Promise<unknown>;
        }) => void> = [];
        stubSnapshotFetch(vi.fn(() => new Promise((resolve) => pending.push(resolve))));
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage: () => 'request',
        }));

        await act(async () => {
            await Promise.resolve();
            await vi.advanceTimersByTimeAsync(2_000);
        });
        expect(pending).toHaveLength(2);

        await act(async () => {
            pending[0]({
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'expired-session',
                        seq: 40,
                        active: false,
                        messages: [{ id: 'old', role: 'assistant', text: 'expired session' }],
                        contextAttachments: [],
                    },
                }),
            });
            await Promise.resolve();
            await Promise.resolve();
        });
        expect(result.current.messages.at(-1)?.text).toBe('expired session');

        await act(async () => {
            pending[1]({
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'replacement-session',
                        seq: 1,
                        active: false,
                        messages: [{ id: 'new', role: 'assistant', text: 'replacement session' }],
                        contextAttachments: [],
                    },
                }),
            });
            await Promise.resolve();
            await Promise.resolve();
        });
        expect(result.current.messages.at(-1)?.text).toBe('replacement session');
    });

    it('discovers another tab conversation and polls its durable completion', async () => {
        vi.useFakeTimers();
        let snapshot = {
            ...snapshotFields,
            sessionId: 'session-1',
            seq: 1,
            active: true,
            messages: [{ id: 'user-1', role: 'user', text: 'shared request' }],
            contextAttachments: [],
            backgroundTasks: [{
                taskId: 'task-1',
                callId: 'call-1',
                providerId: 'document.live',
                capabilityId: 'document.live.inspect',
                toolName: 'inspect_excel_selection',
                effect: 'read_device',
                state: 'running',
                progressSequence: 2,
                supportsCancel: true,
                updatedAt: '2026-08-26T00:00:00Z',
            }],
        };
        vi.stubGlobal('fetch', vi.fn(async () => ({
            ok: true,
            json: async () => ({ data: snapshot }),
        })));
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage: () => 'request',
        }));

        await act(async () => {
            window.dispatchEvent(new StorageEvent('storage', {
                key: 'ai-agent-conversation:desk-1',
                newValue: 'shared-conversation',
            }));
            await Promise.resolve();
            await Promise.resolve();
        });
        expect(result.current.running).toBe(true);
        expect(result.current.messages.at(-1)?.text).toBe('shared request');
        expect(result.current.backgroundTasks).toEqual([
            expect.objectContaining({ taskId: 'task-1', state: 'running', progressSequence: 2 }),
        ]);

        snapshot = {
            active: false,
            ...snapshotFields,
            sessionId: 'session-1',
            seq: 2,
            messages: [
                { id: 'user-1', role: 'user', text: 'shared request' },
                { id: 'agent-1', role: 'assistant', text: 'shared answer' },
            ],
            contextAttachments: [],
            backgroundTasks: [{
                taskId: 'task-1',
                callId: 'call-1',
                providerId: 'document.live',
                capabilityId: 'document.live.inspect',
                toolName: 'inspect_excel_selection',
                effect: 'read_device',
                state: 'succeeded',
                progressSequence: 3,
                supportsCancel: true,
                updatedAt: '2026-08-26T00:00:02Z',
                terminalAt: '2026-08-26T00:00:02Z',
            }],
        };
        await act(async () => {
            await vi.advanceTimersByTimeAsync(2_000);
        });
        expect(result.current.running).toBe(false);
        expect(result.current.status).toBe('done');
        expect(result.current.messages.at(-1)?.text).toBe('shared answer');
        expect(result.current.backgroundTasks).toEqual([
            expect.objectContaining({ taskId: 'task-1', state: 'succeeded', progressSequence: 3 }),
        ]);
    });

    it('keeps two mounted pages on one durable snapshot and closing one does not cancel the run', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:device-1', 'shared-conversation');
        let snapshot = {
            ...snapshotFields,
            sessionId: 'session-1',
            seq: 1,
            active: true,
            latestInputSeq: 3,
            handledInputSeq: 2,
            messages: [{ id: 'user-1', role: 'user', text: 'shared request' }],
            contextAttachments: [],
            permissionRequests: [],
            backgroundTasks: [{
                taskId: 'task-1',
                callId: 'call-1',
                providerId: 'browser.control',
                capabilityId: 'browser.control.semantic',
                toolName: 'browser_fill_form',
                effect: 'mutate_application',
                state: 'running',
                progressSequence: 4,
                supportsCancel: true,
                updatedAt: '2026-08-29T00:00:00Z',
            }],
            capabilityGrants: [{
                grantId: 'grant-1',
                providerId: 'browser.control',
                capabilityId: 'browser.control.semantic',
                toolName: 'browser_fill_form',
                riskTier: 'r2',
                resourceScope: ['browser-extension-surface'],
                operationScope: ['mutate_application'],
                remainingUses: 1,
                expiresAtUnixMs: 999,
                revokedAtUnixMs: null,
            }],
            unresolvedOutcome: null,
        };
        vi.stubGlobal('fetch', vi.fn(async () => ({
            ok: true,
            json: async () => ({ data: snapshot }),
        })));
        const firstSend = vi.fn(() => 'first-request');
        const secondSend = vi.fn(() => 'second-request');
        const first = renderHook(() => useAiAgentChat({
            deskId: 'connection-1',
            conversationStorageScope: 'device-1',
            subscribe: () => () => undefined,
            sendMessage: firstSend,
        }));
        const second = renderHook(() => useAiAgentChat({
            deskId: 'connection-1',
            conversationStorageScope: 'device-1',
            subscribe: () => () => undefined,
            sendMessage: secondSend,
        }));
        await act(async () => {
            await Promise.resolve();
            await Promise.resolve();
        });

        expect(first.result.current.messages).toEqual(second.result.current.messages);
        expect(first.result.current.backgroundTasks).toEqual(second.result.current.backgroundTasks);
        expect(first.result.current.capabilityGrants).toEqual(second.result.current.capabilityGrants);
        expect(first.result.current.pendingInputCount).toBe(1);
        expect(second.result.current.pendingInputCount).toBe(1);

        first.unmount();
        snapshot = {
            ...snapshot,
            seq: 2,
            active: false,
            handledInputSeq: 3,
            messages: [
                snapshot.messages[0],
                { id: 'agent-1', role: 'assistant', text: 'shared answer' },
            ],
            backgroundTasks: [{
                ...snapshot.backgroundTasks[0],
                state: 'succeeded',
                progressSequence: 5,
                terminalAt: '2026-08-29T00:00:02Z',
            }],
        };
        await act(async () => {
            await vi.advanceTimersByTimeAsync(2_000);
        });

        expect(firstSend).not.toHaveBeenCalled();
        expect(secondSend).not.toHaveBeenCalled();
        expect(second.result.current.running).toBe(false);
        expect(second.result.current.status).toBe('done');
        expect(second.result.current.messages.at(-1)?.text).toBe('shared answer');
        expect(second.result.current.pendingInputCount).toBe(0);
        expect(second.result.current.backgroundTasks[0]).toEqual(
            expect.objectContaining({ state: 'succeeded', progressSequence: 5 }),
        );
    });

    it('persists context independently and blocks a turn until the ack arrives', async () => {
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn(async () => ({
            ok: true,
            json: async () => ({
                data: {
                    ...snapshotFields,
                    sessionId: 'session-1',
                    seq: 1,
                    active: false,
                    messages: [],
                    contextAttachments: [{
                        id: 'attachment-1',
                        kind: 'interactive_session',
                        providerId: 'desktop.session',
                        capabilityId: 'desktop.session.inspect',
                        displaySummary: 'current interactive session',
                        createdAtUnixMs: 100,
                        expiresAtUnixMs: 200,
                        state: 'active',
                    }],
                },
            }),
        })));
        const sendMessage = vi.fn((type: number) => type ===
            SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_CONTEXT
            ? 'context-request-1'
            : 'agent-request-1');
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: (handler) => {
                subscriber = handler;
                return () => { subscriber = null; };
            },
            sendMessage,
        }));

        act(() => {
            expect(result.current.updateContext(['desktop.session.inspect'])).toBe(true);
        });
        expect(result.current.contextUpdating).toBe(true);
        expect(result.current.start('must wait')).toBe(false);
        expect(sendMessage).toHaveBeenCalledWith(
            SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_CONTEXT,
            expect.objectContaining({
                client_request_id: expect.any(String),
                selected_capability_ids: ['desktop.session.inspect'],
            }),
            'desk-1',
        );

        act(() => {
            subscriber?.({
                request_id: 'context-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_CONTEXT_UPDATED,
                signaling_data: { changed: true },
            });
        });
        await waitFor(() => expect(result.current.contextUpdating).toBe(false));
        await waitFor(() => expect(result.current.attachments).toEqual([
            expect.objectContaining({ capabilityId: 'desktop.session.inspect', state: 'active' }),
        ]));
        act(() => {
            expect(result.current.start('now continue')).toBe(true);
        });
    });

    it('detaches object context explicitly and sends only persisted attachment ids', async () => {
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn(async () => ({
            ok: true,
            json: async () => ({
                data: {
                    ...snapshotFields,
                    sessionId: 'session-1',
                    seq: 1,
                    active: false,
                    messages: [],
                    contextAttachments: [{
                        id: 'file-attachment-1',
                        kind: 'file',
                        providerId: 'file.workspace',
                        capabilityId: 'file.metadata.read',
                        displaySummary: 'selected.txt',
                        createdAtUnixMs: 100,
                        expiresAtUnixMs: Date.now() + 60_000,
                        state: 'active',
                    }],
                },
            }),
        })));
        const sendMessage = vi.fn((type: number) => type ===
            SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT
            ? 'object-context-request-1'
            : 'agent-request-1');
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: (handler) => {
                subscriber = handler;
                return () => { subscriber = null; };
            },
            sendMessage,
        }));

        await waitFor(() => expect(result.current.attachments).toHaveLength(1));
        act(() => {
            expect(result.current.detachAttachment('file-attachment-1')).toBe(true);
        });
        expect(sendMessage).toHaveBeenCalledWith(
            SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
            expect.objectContaining({
                conversation_id: 'conversation-1',
                operation: { kind: 'detach', attachment_id: 'file-attachment-1' },
            }),
            'desk-1',
        );
        act(() => {
            subscriber?.({
                request_id: 'object-context-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_OBJECT_CONTEXT_UPDATED,
                signaling_data: { changed: true },
            });
        });
        await waitFor(() => expect(result.current.contextUpdating).toBe(false));

        act(() => {
            expect(result.current.start('Read the selected metadata.')).toBe(true);
        });
        expect(sendMessage).toHaveBeenLastCalledWith(
            SIGNALING_TYPE_CODE_ASK_AI_AGENT,
            expect.objectContaining({ selected_attachment_ids: ['file-attachment-1'] }),
            'desk-1',
            expect.any(String),
        );
    });

    it('reads the saved preview and answer after the stream signals completion', async () => {
        let subscriber: SignalingSubscriber | null = null;
        const subscribe = (handler: SignalingSubscriber) => {
            subscriber = handler;
            return () => { subscriber = null; };
        };
        const sendMessage = vi.fn((_type: number, _payload: { client_message_id: string }) => 'agent-request-1');
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe,
            sendMessage,
        }));

        act(() => {
            expect(result.current.start(
                'Inspect Word and prepare a focus preview.',
                'en-US',
                ['desktop.ui.inspect'],
            )).toBe(true);
        });
        expect(sendMessage).toHaveBeenCalledWith(
            SIGNALING_TYPE_CODE_ASK_AI_AGENT,
            expect.objectContaining({
                question: 'Inspect Word and prepare a focus preview.',
                locale: 'en-US',
                selected_capability_ids: ['desktop.ui.inspect'],
            }),
            'desk-1',
            expect.any(String),
        );

        const draft = {
            schema_version: 1,
            adapter: { kind: 'windows_uia', version: 'a4-windows-uia-read/v1' },
            risk: 'low',
            reversible: true,
            data_egress: false,
            actions: [{
                target: {
                    token: 'opaque',
                    snapshot_id: 'snapshot-1',
                    object_kind: 'ui_element',
                },
                action: { adapter: 'ui', action: { kind: 'focus' } },
                before_summary: 'Document surface is not focused.',
                after_intent: 'Focus the document surface.',
                verification: 'Inspect focus state again.',
            }],
        };
        const input = sendMessage.mock.calls[0][1];
        stubSnapshotFetch(vi.fn(async () => ({ ok: true, json: async () => ({ data: {
            ...snapshotFields, sessionId: 'preview-session', requestId: 'agent-request-1', seq: 3, active: false,
            messages: [
                { id: input.client_message_id, role: 'user', text: 'Inspect Word and prepare a focus preview.' },
                { id: 'reasoning', role: 'assistant', text: '', reasoning: 'Preview the change first.', toolCalls: [
                    { id: 'draft-1', name: 'desktop_preview_action', argumentsJson: JSON.stringify(draft) },
                ] },
                { id: 'preview-output', role: 'tool', text: JSON.stringify(draft), toolCallId: 'draft-1', toolOk: true },
                { id: 'saved-answer', role: 'assistant', text: 'I prepared a focus preview. Nothing was executed.' },
            ],
        } }) })));
        await act(async () => {
            subscriber?.({
                request_id: 'agent-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
                signaling_data: {
                    request_id: 'agent-request-1',
                    seq: 0,
                    kind: 'status',
                    status: 'accepted',
                },
            });
            subscriber?.({
                request_id: 'agent-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                signaling_data: {
                    request_id: 'agent-request-1',
                    seq: 1,
                    kind: 'tool_started',
                    tool_name: 'desktop_preview_action',
                    tool_call_id: 'draft-1',
                    tool_arguments_json: JSON.stringify(draft),
                },
            });
            subscriber?.({
                request_id: 'agent-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                signaling_data: {
                    request_id: 'agent-request-1',
                    seq: 2,
                    kind: 'tool_finished',
                    tool_call_id: 'draft-1',
                    tool_ok: true,
                    tool_output: JSON.stringify(draft),
                },
            });
            subscriber?.({
                request_id: 'agent-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                signaling_data: {
                    request_id: 'agent-request-1',
                    seq: 3,
                    kind: 'answer',
                    answer: 'I prepared a focus preview. Nothing was executed.',
                },
            });
        });

        expect(result.current.messages.map(message => message.id)).toEqual([
            input.client_message_id, 'reasoning', 'tool-call-draft-1', 'saved-answer',
        ]);
        expect(result.current.tools.find(tool => tool.callId === 'draft-1')).toMatchObject({
            name: 'desktop_preview_action', argumentsJson: JSON.stringify(draft), output: JSON.stringify(draft), status: 'ok',
        });
        expect(result.current.draft?.actions).toHaveLength(1);
        expect(result.current.messages.at(-1)?.text).toContain('Nothing was executed');
        expect(result.current.running).toBe(false);
        expect(result.current.status).toBe('done');
    });

    it('deduplicates visual evidence and keeps its live preview out of transcript state', () => {
        let subscriber: SignalingSubscriber | null = null;
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: (handler) => {
                subscriber = handler;
                return () => { subscriber = null; };
            },
            sendMessage: () => 'agent-request-1',
        }));
        act(() => { expect(result.current.start('Look at the screen.')).toBe(true); });
        const evidence = {
            schema_version: 1,
            evidence_id: 'evidence-1',
            conversation_id: 'conversation-1',
            focus_input_revision: 1,
            turn_id: 'turn-1',
            tool_call_id: 'call-1',
            frame_id: 'frame-1',
            phase: 'observation' as const,
            status: 'available' as const,
            captured_at_unix_ms: 1,
            expires_at_unix_ms: 2,
            device_id: 'desk-1',
            content: null,
            digest_sha256: 'a'.repeat(64),
            size_bytes: 3,
            media_type: 'image/png',
            preview_data_url: 'data:image/png;base64,AQID',
        };
        act(() => {
            subscriber?.({
                request_id: 'agent-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                signaling_data: {
                    request_id: 'agent-request-1', seq: 0, kind: 'visual_evidence',
                    visual_evidence: evidence,
                },
            });
            subscriber?.({
                request_id: 'agent-request-1',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                signaling_data: {
                    request_id: 'agent-request-1', seq: 1, kind: 'visual_evidence',
                    visual_evidence: {
                        ...evidence, status: 'not_retained', preview_data_url: null,
                    },
                },
            });
        });
        expect(result.current.visualEvidence).toHaveLength(1);
        expect(result.current.visualEvidence[0]?.preview_data_url).toBe(evidence.preview_data_url);
        expect(result.current.messages).toHaveLength(1);
        expect(result.current.messages[0]?.text).toBe('Look at the screen.');
        act(() => { result.current.reset(); });
        expect(result.current.visualEvidence).toEqual([]);
    });

    it('ignores a stale agent stream', () => {
        let subscriber: SignalingSubscriber | null = null;
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: (handler) => {
                subscriber = handler;
                return () => { subscriber = null; };
            },
            sendMessage: () => 'current',
        }));
        act(() => { result.current.start('Inspect the current UI.'); });
        act(() => {
            subscriber?.({
                request_id: 'stale',
                signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                signaling_data: {
                    request_id: 'stale',
                    seq: 99,
                    kind: 'answer',
                    answer: 'stale answer',
                },
            });
        });
        expect(result.current.messages.some((message) => message.text === 'stale answer')).toBe(false);
        expect(result.current.running).toBe(true);
    });

    it('restores ordered tool calls including tool-only turns, errors, and missing results', async () => {
        localStorage.setItem('ai-agent-conversation:tool-records', 'saved-conversation');
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'saved-conversation', seq: 3, active: false, messages: [
                { id: 'user', role: 'user', text: 'check' },
                { id: 'calls', role: 'assistant', text: '', toolCalls: [
                    { id: 'a', name: 'desktop_inspect_ui', argumentsJson: '{"query":{"name":"Calendar"}}' },
                    { id: 'b', name: 'load_tool_details', argumentsJson: '{}' },
                ] },
                { id: 'result', role: 'tool', toolCallId: 'a', toolStatus: 'failed', text: 'tool error: permission required' },
                { id: 'answer', role: 'assistant', text: 'stopped' },
            ],
        } }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'tool-records',
            subscribe: () => () => undefined, sendMessage: () => 'unused' }));
        await waitFor(() => expect(result.current.messages).toHaveLength(4));
        expect(result.current.messages.map(message => message.id)).toEqual(['user', 'tool-call-a', 'tool-call-b', 'answer']);
        expect(result.current.tools[0]).toMatchObject({ name: 'desktop_inspect_ui', status: 'failed', output: 'tool error: permission required' });
        expect(result.current.tools[1].output).toBeNull();
        unmount();
    });

    it('restores reasoning on tool-only agent messages and final answers', async () => {
        localStorage.setItem('ai-agent-conversation:reasoning', 'saved-conversation');
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'saved-conversation', seq: 3, active: false, messages: [
                { id: 'user', role: 'user', text: 'check', reasoning: 'ignore' },
                { id: 'thinking', role: 'assistant', text: '', reasoning: 'Inspect first.' },
                { id: 'answer', role: 'assistant', text: 'all good', reasoning: 'Evidence is sufficient.' },
            ],
        } }) }));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'reasoning',
            subscribe: () => () => undefined, sendMessage: () => 'unused' }));
        await waitFor(() => expect(result.current.messages).toHaveLength(3));
        expect(result.current.messages.map(message => message.reasoning)).toEqual([undefined, 'Inspect first.', 'Evidence is sufficient.']);
        expect(result.current.messages[2].text).toBe('all good');
        unmount();
    });

    it('restores command tasks and cancels only the selected original generation', async () => {
        localStorage.setItem('ai-agent-conversation:task-list', 'saved-conversation');
        const tasks = [
            { taskId: 'command-1', callId: 'call-1', executionGeneration: 'generation-1', state: 'running', updatedAt: '2026-09-08T00:00:00Z', result: null, resultTruncated: false },
            { taskId: 'command-2', callId: 'call-2', executionGeneration: 'generation-2', state: 'succeeded', updatedAt: '2026-09-08T00:00:00Z', result: 'original output', resultTruncated: false },
        ];
        const fetchMock = vi.fn().mockImplementation(async (url: string) => ({ ok: true, json: async () => url.endsWith('/command/cancel') ? ({ code: deskErrorCodeEnum.SUCCESS, data: true }) : ({ data: {
            ...snapshotFields,
            sessionId: 'saved-conversation', seq: 10, active: false, messages: [], commandTasks: tasks,
        } }) }));
        vi.stubGlobal('fetch', fetchMock);
        const sendMessage = vi.fn().mockReturnValue('control-request');
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'task-list',
            subscribe: () => () => undefined, sendMessage }));
        await waitFor(() => expect(result.current.commandTasks).toHaveLength(2));
        await act(async () => result.current.cancelTask('command', 'command-1'));
        const cancellations = fetchMock.mock.calls.filter(([url]) => url.endsWith('/command/cancel'));
        expect(cancellations).toHaveLength(1);
        expect(JSON.parse(cancellations[0][1].body)).toEqual({ connection: 'task-list', session: 'saved-conversation', exec_request_id: 'command-1', execution_generation: 'generation-1' });
        expect(result.current.commandTasks[0].state).toBe('running');
        expect(result.current.commandTasks[1].result).toBe('original output');
        await act(async () => { await expect(result.current.cancelTask('command', 'command-2')).rejects.toThrow(); });
        expect(fetchMock.mock.calls.filter(([url]) => url.endsWith('/command/cancel'))).toHaveLength(1);
        expect(sendMessage).not.toHaveBeenCalled();
        unmount();
    });

    it('streams the stable queued request while another submission awaits acknowledgement', async () => {
        let subscriber: SignalingSubscriber | null = null;
        let finished = false;
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
        vi.stubGlobal('fetch', vi.fn(async (url: string) => ({ ok: true, json: async () => finished && !url.includes('/requests?')
            ? { data: { ...snapshotFields, sessionId: 'root', requestId: 'request-a', seq: 2, active: false, messages: [
                { id: (sendMessage.mock.calls[0][1] as { client_message_id: string }).client_message_id, role: 'user', text: 'A' },
                { id: 'answer-a', role: 'assistant', text: 'A done' },
            ] } }
            : { success: false, code: deskErrorCodeEnum.PERMISSION_ERROR, data: null },
        })));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: '', connected: true,
            subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; }, sendMessage }));
        const deliver = (requestId: string, data: Record<string, unknown>) => subscriber?.({
            request_id: requestId, signaling_type: data.status === 'queued' ? SIGNALING_TYPE_CODE_AI_AGENT_UPDATED : SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: requestId, ...data },
        });
        const receipt = (submission: string, request: string) => deliver(submission, { seq: 1,
            kind: 'status', status: 'queued', main_request_id: request, main_request_session_id: 'root' });
        try {
            act(() => { expect(result.current.start('A')).toBe(true); });
            act(() => receipt(sendMessage.mock.calls[0][3]!, 'request-a'));
            act(() => {
                deliver('request-a', { seq: 0, kind: 'turn_started' });
                deliver('request-a', { seq: 1, kind: 'partial', partial_summary: 'Part ' });
            });
            act(() => { expect(result.current.start('B')).toBe(true); });
            act(() => deliver('request-a', { seq: 2, kind: 'partial', partial_summary: 'one' }));
            expect(result.current.partial).toBe('Part one');
            expect(result.current.deliveryState).toBe('sending');
            finished = true;
            await act(async () => deliver('request-a', { seq: 3, kind: 'answer', answer: 'A done' }));
            expect(result.current.deliveryState).toBe('sending');
            expect(result.current.messages.map(message => message.text)).toEqual(['A', 'A done']);
            expect(result.current.queuedMessages).toEqual([{ id: expect.any(String), text: 'B', requestId: null, state: null }]);
            act(() => receipt(sendMessage.mock.calls[1][3]!, 'request-b'));
            act(() => {
                deliver('request-a', { seq: 4, kind: 'partial', partial_summary: 'late' });
                deliver('request-b', { seq: 1, kind: 'status', status: 'accepted' });
                deliver('request-b', { seq: 2, kind: 'partial', partial_summary: 'B only' });
            });
            expect(result.current.partial).toBe('B only');
            expect(result.current.acceptedInput?.question).toBe('B');
        } finally { unmount(); }
    });

    it('keeps a queued stream through a pre-claim snapshot and shows the approval continuation live', async () => {
        let subscriber: SignalingSubscriber | null = null;
        let finished = false;
        const fetchMock = vi.fn(async (url: string, _options?: RequestInit) => ({
            ok: true, json: async () => ({ success: true, data: url.includes('/requests?')
                ? { sessionId: 'root', items: [] }
                : { ...snapshotFields, sessionId: 'root', seq: finished ? 2 : 1, active: false,
                    requestId: finished ? 'resume' : undefined, mainRequests: [],
                    messages: finished ? [{ id: 'saved-report', role: 'assistant', text: 'Disk report ready' }] : [] } }),
        }));
        vi.stubGlobal('fetch', fetchMock);
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
        const { result } = renderHook(() => useAiAgentChat({ deskId: '', connected: true,
            subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; }, sendMessage }));
        const deliver = (id: string, data: Record<string, unknown>) => subscriber?.({
            request_id: id, signaling_type: data.status === 'queued' ? SIGNALING_TYPE_CODE_AI_AGENT_UPDATED : SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: id, ...data },
        });
        act(() => { expect(result.current.start('Check disk space')).toBe(true); });
        act(() => {
            deliver(sendMessage.mock.calls[0][3]!, { kind: 'status', status: 'queued', seq: 1,
                main_request_id: 'parent', main_request_session_id: 'root' });
            deliver('parent', { kind: 'turn_started', seq: 2 });
        });
        await waitFor(() => expect(result.current.sessionId).toBe('root'));
        expect(fetchMock.mock.calls.some(([url, options]) =>
            url.includes('/ai-agent-session?') && options?.cache === 'no-store')).toBe(true);
        act(() => {
            deliver('parent', { kind: 'partial', seq: 3, partial_summary: 'Checking' });
        });
        expect(result.current.partial).toBe('Checking');
        act(() => deliver('parent', { kind: 'permission_required', seq: 4 }));
        act(() => {
            deliver('foreign', { kind: 'turn_started', seq: 0, main_request_id: 'parent', main_request_session_id: 'other' });
            deliver('foreign', { kind: 'partial', seq: 1, partial_summary: 'Foreign' });
            deliver('resume', { kind: 'turn_started', seq: 0, main_request_id: 'parent', main_request_session_id: 'root' });
            deliver('resume', { kind: 'partial', seq: 1, partial_summary: 'Approved command' });
        });
        expect(result.current.partial).toBe('Approved command');
        finished = true;
        await act(async () => deliver('resume', { kind: 'answer', seq: 2, answer: 'Disk report ready' }));
        expect(result.current.messages.at(-1)).toMatchObject({ id: 'saved-report', text: 'Disk report ready' });
    });

    it('follows the durable request after the intake status of a queued submission', async () => {
        let subscriber: SignalingSubscriber | null = null;
        vi.stubGlobal('fetch', vi.fn(async (url: string) => ({
            ok: true, json: async () => ({ success: true, data: url.includes('/requests?')
                ? { sessionId: 'root', items: [] }
                : { ...snapshotFields, sessionId: 'root', seq: 1, active: false, messages: [] } }),
        })));
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: '', connected: true,
            targetRefs: ['mac', 'linux'], subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; }, sendMessage }));
        const deliver = (id: string, event: Record<string, unknown>) => subscriber?.({
            request_id: id, signaling_type: event.status === 'queued' ? SIGNALING_TYPE_CODE_AI_AGENT_UPDATED : SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: id, ...event },
        });
        try {
            act(() => { expect(result.current.start('Check both devices')).toBe(true); });
            const submission = sendMessage.mock.calls[0][3]!;
            // The server reports intake under the submission id before queueing.
            await act(async () => {
                deliver(submission, { kind: 'status', status: 'accepting', seq: 0 });
                deliver(submission, { kind: 'status', status: 'queued', seq: 1,
                    main_request_id: 'parent', main_request_session_id: 'root' });
                deliver('parent', { kind: 'status', status: 'accepting', seq: 0 });
                deliver('parent', { kind: 'status', status: 'accepted', seq: 1 });
                deliver('parent', { kind: 'partial', seq: 2, partial_summary: 'Checking' });
            });
            expect(result.current.turnRunning).toBe(true);
            expect(result.current.partial).toBe('Checking');
            await act(async () => deliver('parent', { kind: 'answer', seq: 3, answer: 'Both checks complete' }));
            expect(result.current.turnRunning).toBe(false);
            expect(result.current.canStop).toBe(false);
            expect(result.current.running).toBe(false);
        } finally { unmount(); }
    });

    it('recovers a completed approval continuation when only the queued turn start arrived', async () => {
        vi.useFakeTimers();
        let subscriber: SignalingSubscriber | null = null;
        let finished = false;
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
        vi.stubGlobal('fetch', vi.fn(async (url: string) => ({
            ok: true, json: async () => {
                const input = sendMessage.mock.calls[0]?.[1] as { client_message_id: string };
                const receipt = { requestId: 'parent', clientMessageId: input.client_message_id,
                    state: 'activated', inputRevision: 1, acceptedAtMs: 1 };
                return { data: url.includes('/requests?') ? { sessionId: 'root', items: [receipt] } : {
                    ...snapshotFields, sessionId: 'root', seq: finished ? 4 : 1, active: false,
                    requestId: finished ? 'permission-resume' : undefined, latestInputSeq: 1,
                    handledInputSeq: finished ? 1 : 0, mainRequests: [receipt],
                    messages: [{ id: input.client_message_id, role: 'user', text: 'Check both devices' },
                        ...(finished ? [{ id: 'answer', role: 'assistant', text: 'Both checks complete' }] : [])],
                } };
            },
        })));
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: '', connected: true,
            targetRefs: ['mac', 'linux'], subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; }, sendMessage }));
        const deliver = (id: string, event: Record<string, unknown>) => subscriber?.({
            request_id: id, signaling_type: event.status === 'queued' ? SIGNALING_TYPE_CODE_AI_AGENT_UPDATED : SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: id, ...event },
        });
        try {
            act(() => { expect(result.current.start('Check both devices')).toBe(true); });
            await act(async () => {
                deliver(sendMessage.mock.calls[0][3]!, { kind: 'status', status: 'queued', seq: 1,
                    main_request_id: 'parent', main_request_session_id: 'root' });
                deliver('parent', { kind: 'turn_started', seq: 2 });
            });
            expect(result.current.turnRunning).toBe(true);
            expect(result.current.deliveryState).toBeNull();

            finished = true;
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(result.current.running).toBe(false);
            expect(result.current.status).toBe('done');
            expect(result.current.messages.at(-1)?.text).toBe('Both checks complete');

            act(() => {
                deliver('permission-resume', { kind: 'turn_started', seq: 0,
                    main_request_id: 'parent', main_request_session_id: 'root' });
                deliver('permission-resume', { kind: 'partial', seq: 1, partial_summary: 'Late progress' });
            });
            expect(result.current.running).toBe(false);
            expect(result.current.partial).toBe('');
            expect(result.current.messages.at(-1)?.text).toBe('Both checks complete');
        } finally { unmount(); }
    });

    it('converges two pages on the same saved timeline during approval and after missed events', async () => {
        vi.useFakeTimers();
        let subscriber: SignalingSubscriber | undefined;
        const sendMessage = vi.fn();
        const receipt = { requestId: 'parent', clientMessageId: 'input', state: 'activated', inputRevision: 1, acceptedAtMs: 1 };
        const permission = { requestId: 'approval', inputRevision: 1, state: 'pending', items: [{ itemId: 'review' }] };
        const user = { id: 'input', role: 'user', text: 'Check disk space' };
        // The model calls the command directly; the call waits for approval.
        const proposal = { id: 'proposal', role: 'assistant', text: '', reasoning: 'Run the command.', toolCalls: [
            { id: 'review', name: 'command_run', argumentsJson: '{"command":"df -h"}' },
        ] };
        const exec = { id: 'exec', role: 'assistant', text: '', reasoning: 'Run the approved command.', toolCalls: [
            { id: 'disk', name: 'command_run', argumentsJson: '{"command":"df -h"}' },
        ] };
        const resultMessage = { id: 'output', role: 'tool', toolCallId: 'disk', toolOk: true, text: 'exit_code=0\nFree space: 41 GB' };
        const approved = { ...permission, state: 'approved', decision: { source: 'ai_approval', items: [] } };
        const base = { ...snapshotFields, sessionId: 'root', latestInputSeq: 1, mainRequests: [receipt] };
        let snapshot = { ...base, seq: 1, active: true, requestId: 'parent', handledInputSeq: 0,
            messages: [user], permissionRequests: [] as (typeof approved | typeof permission)[] };
        vi.stubGlobal('fetch', vi.fn(async (url: string) => ({
            ok: true, json: async () => ({ data: url.includes('/requests?') ? { sessionId: 'root', items: [receipt] } : snapshot }),
        })));
        const original = renderHook(() => useAiAgentChat({ deskId: '', initialConversationId: 'shared-chat',
            subscribe: handler => { subscriber = handler; return () => { subscriber = undefined; }; }, sendMessage }));
        const reopened = renderHook(() => useAiAgentChat({ deskId: '', initialConversationId: 'shared-chat',
            subscribe: () => () => undefined, sendMessage }));
        const deliver = (id: string, seq: number, event: Record<string, unknown>) => subscriber?.({
            request_id: id, signaling_type: event.status === 'queued' ? SIGNALING_TYPE_CODE_AI_AGENT_UPDATED : SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: id, seq, ...event },
        });
        const poll = () => act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
        const expectSameTimeline = (ids: string[]) => {
            expect(original.result.current.messages.map(message => message.id)).toEqual(ids);
            expect(original.result.current.messages).toEqual(reopened.result.current.messages);
            expect(original.result.current.tools).toEqual(reopened.result.current.tools);
            expect(original.result.current.turnRunning).toBe(reopened.result.current.turnRunning);
        };
        try {
            await poll();
            act(() => deliver('parent', 1, { kind: 'partial', partial_summary: 'Checking' }));
            expect(original.result.current.partial).toBe('Checking');
            await act(async () => deliver('parent', 2, { kind: 'tool_started', tool_name: 'command_run', tool_call_id: 'review' }));
            expectSameTimeline(['input']);

            snapshot = { ...snapshot, seq: 2, active: false, handledInputSeq: 1,
                messages: [user, proposal], permissionRequests: [permission] };
            await poll();
            expectSameTimeline(['input', 'proposal', 'tool-call-review']);
            expect(original.result.current.status).toBe('permission_required');
            expect(original.result.current.tools[0].permissionReview?.state).toBe('pending');

            snapshot = { ...snapshot, seq: 3, active: true, requestId: 'resume',
                messages: [...snapshot.messages, exec], permissionRequests: [approved] };
            await poll();
            expectSameTimeline(['input', 'proposal', 'tool-call-review', 'exec', 'tool-call-disk']);
            expect(original.result.current.tools[1].output).toBeNull();
            act(() => {
                deliver('parent', 3, { kind: 'turn_started' });
                deliver('resume', 1, { kind: 'partial', partial_summary: 'Summarizing' });
            });
            expect(original.result.current.partial).toBe('Summarizing');

            snapshot = { ...snapshot, seq: 4, messages: [...snapshot.messages, resultMessage] };
            await poll();
            expectSameTimeline(['input', 'proposal', 'tool-call-review', 'exec', 'tool-call-disk', 'output']);
            expect(original.result.current.tools[1]).toMatchObject({ output: resultMessage.text, status: 'ok' });
            expect(original.result.current.turnRunning).toBe(true);

            snapshot = { ...snapshot, seq: 5, active: false, messages: [...snapshot.messages,
                { id: 'answer', role: 'assistant', text: 'Summarizing disk usage.' }] };
            await poll();
            expectSameTimeline(['input', 'proposal', 'tool-call-review', 'exec', 'tool-call-disk', 'output', 'answer']);
            expect(original.result.current.turnRunning).toBe(false);
            expect(original.result.current.partial).toBe('');
            expect(original.result.current.status).toBe('done');
        } finally {
            original.unmount();
            reopened.unmount();
        }
    });

    it('accepts B and C while A runs, and cancels only the selected queued request', async () => {
        let subscriber: SignalingSubscriber | null = null;
        const items: { requestId: string; clientMessageId: string; state: 'queued'; acceptedAtMs: number }[] = [];
        const fetchMock = vi.fn(async (url: string, options?: RequestInit) => {
            if (url.endsWith('/requests/cancel')) {
                const { requestId } = JSON.parse(String(options?.body));
                items.splice(items.findIndex(item => item.requestId === requestId), 1);
                return { ok: true, json: async () => ({ success: true }) };
            }
            return {
                ok: true,
                json: async () => ({ success: true, data: url.includes('/requests?')
                    ? { sessionId: 'original-session', items: [...items] }
                    : { ...snapshotFields, sessionId: 'original-session', seq: 1, active: true,
                        requestId: 'a', messages: [{ id: 'message-a', role: 'user', text: 'A' }] } }),
            };
        });
        vi.stubGlobal('fetch', fetchMock);
        const sendMessage = vi.fn((_type: number, _payload: { client_message_id: string }, _to?: string, id?: string) => id!);
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'queue-test',
            initialConversationId: 'queue-conversation',
            subscribe: handler => {
                subscriber = handler;
                return () => { subscriber = null; };
            },
            sendMessage: sendMessage as Parameters<typeof useAiAgentChat>[0]['sendMessage'],
        }));
        await waitFor(() => expect(result.current.turnRunning).toBe(true));
        for (const [index, question] of ['B', 'C'].entries()) {
            act(() => {
                expect(result.current.start(question)).toBe(true);
                expect(result.current.start('No receipt yet')).toBe(false);
            });
            const [, payload, , requestId] = sendMessage.mock.calls[index];
            items.push({ requestId: question, clientMessageId: payload.client_message_id,
                state: 'queued', acceptedAtMs: index });
            act(() => subscriber?.({
                request_id: requestId!, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
                signaling_data: { request_id: requestId!, seq: 1, kind: 'status', status: 'queued',
                    main_request_id: question, main_request_session_id: 'original-session' },
            }));
            await waitFor(() => expect(result.current.queuedMessages.map(item => [item.requestId, item.text, item.state]))
                .toEqual(items.map(item => [item.requestId, item.requestId, 'queued'])));
            expect(result.current.deliveryState).toBeNull();
            expect(result.current.turnRunning).toBe(true);
        }
        await act(async () => { await result.current.cancelQueuedRequest('B'); });
        expect(result.current.queuedMessages.map(item => item.requestId)).toEqual(['C']);
        expect(result.current.messages.map(message => message.text)).toEqual(['A']);
        expect(result.current.turnRunning).toBe(true);
    });

    it('continues the stopped queue using the observed control revision', async () => {
        let stopped = true;
        const fetchMock = vi.fn(async (url: string, options?: RequestInit) => {
            if (url.endsWith('/requests/resume')) {
                expect(JSON.parse(String(options?.body))).toEqual({ session: 'original-session', expectedControlRevision: 2 });
                stopped = false;
                return { ok: true, json: async () => ({ success: true, data: { controlRevision: 3 } }) };
            }
            return { ok: true, json: async () => ({ success: true, data: {
                ...snapshotFields, sessionId: 'original-session', seq: stopped ? 5 : 6,
                controlRevision: stopped ? 2 : 3, mainStopped: stopped, active: false, messages: [],
                mainRequests: [{ requestId: 'b', clientMessageId: 'message-b', state: 'queued', acceptedAtMs: 1, question: 'B' }],
            } }) };
        });
        vi.stubGlobal('fetch', fetchMock);
        const sendMessage = vi.fn(() => 'unneeded');
        const { result } = renderHook(() => useAiAgentChat({ deskId: 'resume-test', initialConversationId: 'resume-conversation',
            sendMessage, subscribe: () => () => undefined }));
        await waitFor(() => expect(result.current.mainStopped).toBe(true));
        await act(async () => { await result.current.resumeQueue(); });
        expect(result.current.mainStopped).toBe(false);
        expect(result.current.queuedMessages).toEqual([{ id: 'message-b', text: 'B', requestId: 'b', state: 'queued' }]);
        expect(fetchMock.mock.calls.filter(([url]) => url.endsWith('/requests/resume'))).toHaveLength(1);
        expect(sendMessage).not.toHaveBeenCalled();
    });

    it('hydrates a durable permission request and posts one complete mixed decision', async () => {
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        let state = 'pending';
        const request = {
            schemaVersion: 1,
            requestId: 'permission-1',
            inputRevision: 3,
            state,
            createdAt: '2026-08-26T00:00:00Z',
            items: [{
                itemId: 'inspect',
                providerId: 'desktop.session',
                toolName: 'desktop_inspect_session',
                expectedEffect: 'read_device',
                resourceScope: ['target:device-1'],
                operationScope: ['observe'],
                exportDestinations: [],
                suggestedMaxUses: 1,
                reason: 'Inspect the current target',
            }, {
                itemId: 'inspect-ui',
                providerId: 'desktop.ui',
                toolName: 'desktop_inspect_ui',
                expectedEffect: 'read_device',
                resourceScope: ['target:device-1'],
                operationScope: ['observe-ui'],
                exportDestinations: [],
                suggestedMaxUses: 1,
                reason: 'Inspect the current UI tree',
            }],
        };
        const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            if (String(input).endsWith('/permission-decision')) {
                const body = JSON.parse(String(init?.body));
                expect(body).toEqual({
                    connection: 'desk-1',
                    conversation: 'conversation-1',
                    requestId: 'permission-1',
                    items: [{
                        itemId: 'inspect',
                        decision: 'approve',
                        resourceScope: [],
                        operationScope: ['observe'],
                        exportDestinations: [],
                        maxUses: 1,
                    }, {
                        itemId: 'inspect-ui',
                        decision: 'deny',
                    }],
                });
                state = 'partially_approved';
                return { ok: true, json: async () => ({ success: true, data: { state } }) };
            }
            return {
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'session-1',
                        seq: state === 'pending' ? 1 : 2,
                        active: false,
                        inputRevision: 3,
                        messages: [{ id: 'user-1', role: 'user', text: 'inspect it' }],
                        permissionRequests: [{ ...request, state }],
                        contextAttachments: [],
                    },
                }),
            };
        });
        vi.stubGlobal('fetch', fetchMock);
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage: () => 'request',
        }));

        await waitFor(() => expect(result.current.permissionRequests[0]?.state).toBe('pending'));
        expect(result.current.status).toBe('permission_required');
        await act(async () => {
            expect(await result.current.decidePermissionItems(
                result.current.permissionRequests[0],
                [{
                    itemId: 'inspect',
                    decision: 'approve',
                    resourceScope: [],
                    operationScope: ['observe'],
                    exportDestinations: [],
                    maxUses: 1,
                }, {
                    itemId: 'inspect-ui',
                    decision: 'deny',
                }],
            )).toBe(true);
        });
        await waitFor(() => expect(result.current.permissionRequests[0]?.state).toBe('partially_approved'));
        expect(result.current.status).toBe('done');
        expect(result.current.error).toBeNull();
        expect(fetchMock).toHaveBeenCalledWith(
            '/api/my/ai-agent-session/permission-decision',
            expect.objectContaining({ method: 'POST' }),
        );
        // A card that is no longer pending explains why it cannot be decided.
        await act(async () => {
            expect(await result.current.decidePermissionItems(
                { ...request, state: 'pending' } as never,
                [{ itemId: 'inspect', decision: 'deny' }, { itemId: 'inspect-ui', decision: 'deny' }],
            )).toBe(false);
        });
        expect(result.current.error).toBe(
            'This approval cannot be submitted now: the conversation changed or the agent is still working. Refresh and try again.');
        expect(fetchMock.mock.calls.filter(([url]) => String(url).endsWith('/permission-decision'))).toHaveLength(1);
    });

    it('shows and revokes a durable capability grant without dispatching a tool', async () => {
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        let revokedAtUnixMs: number | null = null;
        const grant = {
            grantId: 'grant-1',
            providerId: 'desktop.session',
            capabilityId: 'desktop.session.inspect',
            toolName: 'desktop_inspect_session',
            riskTier: 'r0',
            resourceScope: ['target:device-1'],
            operationScope: ['observe'],
            remainingUses: 1,
            expiresAtUnixMs: Date.now() + 60_000,
            revokedAtUnixMs,
            revokedReason: null,
        };
        const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            if (String(input).endsWith('/capability-grant/revoke')) {
                expect(JSON.parse(String(init?.body))).toEqual({
                    connection: 'desk-1',
                    conversation: 'conversation-1',
                    grantId: 'grant-1',
                    reason: 'revoked_by_owner',
                });
                revokedAtUnixMs = Date.now();
                return {
                    ok: true,
                    json: async () => ({
                        success: true,
                        data: { ...grant, revokedAtUnixMs, revokedReason: 'revoked_by_owner' },
                    }),
                };
            }
            return {
                ok: true,
                json: async () => ({
                    data: {
                        ...snapshotFields,
                        sessionId: 'session-1',
                        seq: revokedAtUnixMs ? 2 : 1,
                        active: false,
                        messages: [],
                        contextAttachments: [],
                        capabilityGrants: [{
                            ...grant,
                            revokedAtUnixMs,
                            revokedReason: revokedAtUnixMs ? 'revoked_by_owner' : null,
                        }],
                    },
                }),
            };
        });
        vi.stubGlobal('fetch', fetchMock);
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1',
            subscribe: () => () => undefined,
            sendMessage: () => 'request',
        }));

        await waitFor(() => expect(result.current.capabilityGrants).toHaveLength(1));
        await act(async () => {
            expect(await result.current.revokeCapabilityGrant('grant-1')).toBe(true);
        });
        await waitFor(() => expect(
            result.current.capabilityGrants[0]?.revokedReason,
        ).toBe('revoked_by_owner'));
        expect(fetchMock).toHaveBeenCalledWith(
            '/api/my/ai-agent-session/capability-grant/revoke',
            expect.objectContaining({ method: 'POST' }),
        );
    });

    it('does not require user disposition after an inconclusive action', async () => {
        localStorage.setItem('ai-agent-conversation:desk-1', 'conversation-1');
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => ({ data: {
            ...snapshotFields,
            sessionId: 'session-1', seq: 1, active: false,
            messages: [{ id: 'result-1', role: 'assistant', text: 'Read the current UI before continuing.' }],
            contextAttachments: [],
        } }) })));
        const { result } = renderHook(() => useAiAgentChat({
            deskId: 'desk-1', subscribe: () => () => undefined, sendMessage: () => 'request',
        }));
        await waitFor(() => expect(result.current.status).toBe('done'));
        expect(result.current.running).toBe(false);
        expect('disposeUnknownOutcome' in result.current).toBe(false);
    });
});

it.each([
    ['file_artifact', 'presentation_update_copy', 'copy.pptx'],
    ['file_artifact', 'spreadsheet_update_copy', 'copy.xlsx'],
    ['file_artifact', 'document_replace_copy_body', `${'a'.repeat(250)}.DOCX`],
])('restores %s from %s as a visible file result after refresh', async (kind, tool, fileName) => {
    localStorage.setItem('ai-agent-conversation:copy-device', 'copy-conversation');
    const value = { file_name: fileName, size_bytes: 123, digest_sha256: 'a'.repeat(64) };
    const text = JSON.stringify({ result: 'verified', output: { kind, value } });
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => ({ data: {
        ...snapshotFields,
        sessionId: 'server-session', seq: 1, active: false,
        messages: [
            { id: 'assistant', role: 'assistant', text: '', toolCalls: [{ id: 'copy-call', name: tool, argumentsJson: '{}' }] },
            { id: 'copy-result', role: 'tool', toolCallId: 'copy-call', toolStatus: 'completed', text },
        ],
    } }) })));
    const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'copy-device', subscribe: () => () => {}, sendMessage: () => 'request' }));
    try {
        await waitFor(() => expect(result.current.messages.find(message => message.id === 'copy-result')).toMatchObject({ role: 'tool_result', text }));
        expect(result.current.tools[0]).toMatchObject({ callId: 'copy-call', status: 'ok', output: text });
        expect(result.current.messages.filter(message => message.id === 'copy-result')).toHaveLength(1);
    } finally {
        unmount();
        localStorage.removeItem('ai-agent-conversation:copy-device');
        vi.unstubAllGlobals();
    }
});

it('projects a failed native action with the reason bound to its work record', async () => {
    localStorage.setItem('ai-agent-conversation:reason-device', 'reason-conversation');
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => ({ data: {
        ...snapshotFields,
        sessionId: 'server-session', seq: 1, active: false, actionPermissionReasons: { '44': 'Create the approved calendar event', '45': 'Unrelated reason' },
        messages: [
            { id: 'assistant', role: 'assistant', text: '', toolCalls: [{ id: 'call', name: 'desktop_run_ui_actions', argumentsJson: '{}' }] },
            { id: 'result', role: 'tool', toolCallId: 'call', toolStatus: 'failed', text: JSON.stringify({ work_id: '44', result: 'definitely_not_started', message: 'target missing' }) },
        ],
    } }) })));
    const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'reason-device', subscribe: () => () => {}, sendMessage: () => 'request' }));
    await waitFor(() => expect(result.current.messages.find(message => message.id === 'result')?.permissionReason).toBe('Create the approved calendar event'));
    expect(result.current.tools[0]).toMatchObject({ status: 'failed', permissionReason: 'Create the approved calendar event' });
    unmount();
    localStorage.removeItem('ai-agent-conversation:reason-device');
    vi.unstubAllGlobals();
});

it('distinguishes returned historical results from explicit tool errors', async () => {
    localStorage.setItem('ai-agent-conversation:tool-status-device', 'tool-status-conversation');
    const calls = [
        { id: 'read', name: 'desktop_inspect_ui', text: '{"ReadContext":{"DesktopUiInspect":{}}}' },
        { id: 'confirmed', name: 'desktop_inspect_ui', text: '{"ReadContext":{}}', toolOk: true },
        { id: 'rejected', name: 'desktop_inspect_ui', text: '{"message":"request rejected"}', toolOk: false },
        { id: 'error', name: 'desktop_inspect_ui', text: '{"status":"error","message":"device unavailable"}' },
        { id: 'wait-error', name: 'wait_for_command', text: 'wait error: device disconnected' },
    ];
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => ({ data: {
        ...snapshotFields,
        sessionId: 'server-session', seq: 1, active: false,
        messages: [
            { id: 'assistant', role: 'assistant', text: '', toolCalls: calls.map(call => ({ id: call.id, name: call.name, argumentsJson: '{}' })) },
            ...calls.map(call => ({ id: `result-${call.id}`, role: 'tool', toolCallId: call.id, text: call.text,
                toolOk: 'toolOk' in call ? call.toolOk : undefined,
                toolStatus: ['error', 'wait-error'].includes(call.id) ? 'failed' : undefined })),
        ],
    } }) })));
    const { result, unmount } = renderHook(() => useAiAgentChat({
        deskId: 'tool-status-device', subscribe: () => () => {}, sendMessage: () => 'request',
    }));
    try {
        await waitFor(() => expect(result.current.tools).toHaveLength(calls.length));
        expect(Object.fromEntries(result.current.tools.map(tool => [tool.callId, tool.status]))).toEqual({
            read: 'returned', confirmed: 'ok', rejected: 'failed',
            error: 'failed', 'wait-error': 'failed',
        });
    } finally {
        unmount();
        localStorage.removeItem('ai-agent-conversation:tool-status-device');
        vi.unstubAllGlobals();
    }
});

it('upgrades a returned tool result when a newer snapshot carries its durable outcome', async () => {
    vi.useFakeTimers();
    localStorage.setItem('ai-agent-conversation:outcome-refresh-device', 'outcome-refresh-conversation');
    let toolOk: boolean | undefined;
    let seq = 1;
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => ({ data: {
        ...snapshotFields,
        sessionId: 'server-session', seq, active: false,
        messages: [
            { id: 'assistant', role: 'assistant', text: '', toolCalls: [{ id: 'call', name: 'desktop_inspect_ui', argumentsJson: '{}' }] },
            { id: 'result', role: 'tool', toolCallId: 'call', text: '{"ReadContext":{}}', toolOk },
        ],
    } }) })));
    const { result, unmount } = renderHook(() => useAiAgentChat({
        deskId: 'outcome-refresh-device', subscribe: () => () => {}, sendMessage: () => 'request',
    }));
    try {
        await act(async () => { await Promise.resolve(); });
        expect(result.current.tools[0]?.status).toBe('returned');
        seq = 2;
        toolOk = true;
        await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
        expect(result.current.tools[0]?.status).toBe('ok');
    } finally {
        unmount();
        localStorage.removeItem('ai-agent-conversation:outcome-refresh-device');
        vi.unstubAllGlobals();
        vi.useRealTimers();
    }
});

it('shows a direct call waiting for approval as pending, then its real result', () => {
    const call = { id: 'paused', name: 'desktop_inspect_session', argumentsJson: '{}' };
    const request = { requestId: 'request', inputRevision: 1, state: 'pending', items: [{ itemId: 'paused' }] };
    const waiting = projectPersistedSnapshot({
        messages: [{ id: 'assistant', role: 'assistant', text: '', toolCalls: [call] }],
        permissionRequests: [request],
    } as never);
    expect(waiting.tools[0]).toMatchObject({ callId: 'paused', status: 'running', permissionReview: { state: 'pending' } });

    const done = projectPersistedSnapshot({
        messages: [
            { id: 'assistant', role: 'assistant', text: '', toolCalls: [call] },
            { id: 'result', role: 'tool', toolCallId: 'paused', toolOk: true, text: '{"ReadContext":{}}' },
        ],
        permissionRequests: [{ ...request, state: 'approved' }],
    } as never);
    expect(done.tools[0].status).toBe('ok');
    expect(done.tools[0].permissionReview).toBeUndefined();
});

describe('decision receipts in the persisted snapshot', () => {
    const call = (id: string, name: string) => ({ id: `agent-${id}`, role: 'assistant', text: '', toolCalls: [{ id, name, argumentsJson: '{}' }] });
    const tool = (id: string, receipt: object) => ({ id: `tool-${id}`, role: 'tool', toolCallId: id, toolOk: true, text: JSON.stringify(receipt) });
    const directory = (requestId: string, state: string, decisionActor?: string, decisionReason?: string) => ({ requestId,
        canonicalPath: '/work', purpose: 'report', state, source: 'model_proposal', referenceExpiresAt: '', decisionActor, decisionReason });

    it('derives skill, schedule and directory decisions from their sources', () => {
        const projected = projectPersistedSnapshot({
            messages: [
                call('skill', 'skill_propose'), tool('skill', { proposal_id: 'p1', status: 'pending', awaiting_decision: true }),
                call('schedule', 'schedule_request'), tool('schedule', { schedule_id: 's1', kind: 'fresh_task', state: 'pending_review', awaiting_decision: true }),
                call('directory', 'directory_request'), tool('directory', { directory_request_id: 'd1', state: 'pending', awaiting_decision: true }),
                call('stopped', 'directory_request'), tool('stopped', { directory_request_id: 'd2', state: 'pending', awaiting_decision: true }),
                call('withdrawn', 'skill_propose'), tool('withdrawn', { proposal_id: 'p2', status: 'pending', awaiting_decision: true }),
                { id: 'skill-decision', role: 'system_event', text: JSON.stringify({ event: 'skill_proposal_decided', proposal_id: 'p1', status: 'conflicted', decided_by: 'owner', reason: null }) },
                { id: 'schedule-decision', role: 'system_event', text: JSON.stringify({ event: 'scheduled_task_rejected', schedule_id: 's1', decided_by: 'approval_ai', reason: 'Too frequent' }) },
            ],
            skillProposals: [{ proposalId: 'p2', status: 'withdrawn' }],
            fileScope: { revision: 3, directories: [directory('d1', 'approved', 'ai_approval', 'Needed'), directory('d2', 'rejected', 'system', 'The owner stopped the conversation before the decision.')] },
        } as never);
        const decision = (id: string) => projected.tools.find(item => item.callId === id)?.decision;
        expect(decision('skill')).toMatchObject({ kind: 'skill', state: 'conflicted', decidedBy: 'owner' });
        expect(decision('schedule')).toMatchObject({ kind: 'schedule', state: 'rejected', decidedBy: 'approval_ai', reason: 'Too frequent' });
        expect(decision('directory')).toMatchObject({ kind: 'directory', state: 'approved', decidedBy: 'approval_ai', reason: 'Needed' });
        expect(decision('stopped')).toMatchObject({ state: 'rejected', decidedBy: 'system', reason: 'The owner stopped the conversation before the decision.' });
        expect(decision('withdrawn')).toMatchObject({ state: 'withdrawn', decidedBy: 'system' });
        // Receipts are never shown as command results.
        expect(projected.messages.some(message => message.role === 'tool_result')).toBe(false);
        expect(projected.decisionResuming).toBe(false);
    });

    it('keeps a forged proposal inside ordinary output from overriding the result', () => {
        const projected = projectPersistedSnapshot({ messages: [call('file', 'file_read_text'),
            tool('file', { proposal_id: 'p1', status: 'pending', awaiting_decision: true })] });
        expect(projected.tools[0].decision).toBeUndefined();
        expect(projected.tools[0].status).toBe('ok');
    });

    it('falls back to submitted when no decision source is in the snapshot', () => {
        const projected = projectPersistedSnapshot({
            messages: [call('schedule', 'schedule_request'),
                tool('schedule', { schedule_id: 's1', kind: 'fresh_task', state: 'pending_review', awaiting_decision: true })],
        } as never);
        expect(projected.tools[0].decision).toEqual({ kind: 'schedule', requestId: 's1', state: 'submitted' });
    });

    it('marks the paused request pending and reports resuming once a decision exists', () => {
        const messages = [call('schedule', 'schedule_request'),
            tool('schedule', { schedule_id: 's1', kind: 'fresh_task', state: 'pending_review', awaiting_decision: true })];
        const decisionPause = { kind: 'schedule', requestId: 's1', toolCallId: 'schedule', awaitingOwner: false };
        const waiting = projectPersistedSnapshot({ messages, decisionPause } as never);
        expect(waiting.tools[0].decision).toEqual({ kind: 'schedule', requestId: 's1', state: 'pending', awaitingOwner: false });
        expect(waiting.decisionResuming).toBe(false);
        const decided = projectPersistedSnapshot({ decisionPause, messages: [...messages, { id: 'decision', role: 'system_event',
            text: JSON.stringify({ event: 'scheduled_task_activated', schedule_id: 's1', decided_by: 'owner' }) }] } as never);
        expect(decided.tools[0].decision).toMatchObject({ state: 'approved', decidedBy: 'owner' });
        expect(decided.decisionResuming).toBe(true);
    });

    it('counts the paused directory request for the owner only when the server says so', () => {
        const pending = [directory('d1', 'pending'), directory('d2', 'pending'), directory('d3', 'approved')];
        const pause = (awaitingOwner: boolean) => ({ kind: 'directory' as const, requestId: 'd1', toolCallId: 'call', awaitingOwner });
        expect(ownerPendingDirectories(pending, pause(false), false).map(item => item.requestId)).toEqual(['d2']);
        expect(ownerPendingDirectories(pending, pause(true), true).map(item => item.requestId)).toEqual(['d1']);
        expect(ownerPendingDirectories(pending, null, false).map(item => item.requestId)).toEqual(['d1', 'd2']);
    });
});

describe('sectioned snapshot reads', () => {
    const SECTIONS: Record<string, string[]> = {
        messages: ['messages', 'messagePage'], commandTasks: ['commandTasks'], permissionRequests: ['permissionRequests'],
        capabilityGrants: ['capabilityGrants'], skillProposals: ['skillProposals'],
    };
    const digest = (text: string) => [...text].reduce((hash, char) => Math.imul(hash ^ char.charCodeAt(0), 16777619) >>> 0, 2166136261)
        .toString(16);
    /** A server that leaves out the sections a read says it holds. */
    function sectionServer() {
        const server = {
            state: { ...snapshotFields, sessionId: 'session', seq: 1, active: false,
                messages: [{ id: 'answer', role: 'assistant', text: 'First' }] } as Record<string, unknown>,
            urls: [] as string[],
            responses: [] as Record<string, unknown>[],
            /** Digest sent for an omitted section in the next response, instead of the real one. */
            wrongDigest: null as string | null,
        };
        stubSnapshotFetch(async (url: string) => {
            server.urls.push(url);
            const query = new URL(url, 'http://localhost').searchParams;
            const paged = query.has('message_before') || query.has('message_around');
            const known = new Map((paged ? '' : query.get('known_sections') ?? '').split(',')
                .filter(Boolean).map(pair => pair.split(':') as [string, string]));
            const data: Record<string, unknown> = structuredClone(server.state);
            const sectionDigests: Record<string, string> = {};
            const omittedSections: string[] = [];
            for (const [name, fields] of Object.entries(SECTIONS)) {
                sectionDigests[name] = digest(JSON.stringify(fields.map(field => data[field])));
                if (known.get(name) === sectionDigests[name]) {
                    omittedSections.push(name);
                    for (const field of fields) delete data[field];
                    if (server.wrongDigest) sectionDigests[name] = server.wrongDigest;
                }
            }
            server.wrongDigest = null;
            const body = { ...data, sectionDigests, omittedSections };
            server.responses.push(body);
            return { ok: true, json: async () => ({ success: true, code: deskErrorCodeEnum.SUCCESS, data: body }) };
        });
        return server;
    }
    const snapshotUrls = (urls: string[]) => urls.filter(url => !url.includes('/ai-agent-session/requests?'));
    afterEach(() => { vi.useRealTimers(); });

    it('reads only the changed sections and keeps the unchanged ones as they were', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:sections', 'conversation');
        const server = sectionServer();
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'sections',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            await act(async () => { await vi.advanceTimersByTimeAsync(0); });
            expect(snapshotUrls(server.urls)[0]).not.toContain('known_sections');
            expect(result.current.messages.map(message => message.text)).toEqual(['First']);
            const messages = result.current.messages;
            const tasks = result.current.commandTasks;

            server.state.seq = 2;
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(snapshotUrls(server.urls).at(-1)).toContain('known_sections=');
            expect(server.responses.at(-1)).not.toHaveProperty('messages');
            expect(server.responses.at(-1)!.omittedSections).toHaveLength(5);
            expect(result.current.messages).toBe(messages);
            expect(result.current.commandTasks).toBe(tasks);

            server.state = { ...server.state, seq: 3, messages: [...server.state.messages as unknown[],
                { id: 'later', role: 'assistant', text: 'Second' }] };
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(server.responses.at(-1)!.omittedSections).toEqual(
                ['commandTasks', 'permissionRequests', 'capabilityGrants', 'skillProposals']);
            expect(result.current.messages.map(message => message.text)).toEqual(['First', 'Second']);
            expect(result.current.commandTasks).toBe(tasks);
        } finally { unmount(); }
    });

    it('drops the held sections after a response it cannot complete, then reads everything', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:sections', 'conversation');
        const server = sectionServer();
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'sections',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            await act(async () => { await vi.advanceTimersByTimeAsync(0); });
            server.state.seq = 2;
            server.wrongDigest = 'stale';
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            // The incomplete read is not applied.
            expect(result.current.messages.map(message => message.text)).toEqual(['First']);
            server.state.seq = 3;
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(snapshotUrls(server.urls).at(-1)).not.toContain('known_sections');
            expect(server.responses.at(-1)!.omittedSections).toEqual([]);
            server.state.seq = 4;
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(snapshotUrls(server.urls).at(-1)).toContain('known_sections=');
            expect(result.current.messages.map(message => message.text)).toEqual(['First']);
        } finally { unmount(); }
    });

    it('keeps unchanged core values such as context notices as they were', async () => {
        vi.useFakeTimers();
        localStorage.setItem('ai-agent-conversation:sections', 'conversation');
        const server = sectionServer();
        server.state.contextNotices = [{ id: 'notice', turnId: 'turn', kind: 'compacted' }];
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'sections',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            await act(async () => { await vi.advanceTimersByTimeAsync(0); });
            const notices = result.current.contextNotices;
            expect(notices).toHaveLength(1);
            server.state.seq = 2;
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(result.current.contextNotices).toBe(notices);
            server.state = { ...server.state, seq: 3,
                contextNotices: [{ id: 'notice', turnId: 'turn', kind: 'restricted' }] };
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(result.current.contextNotices[0].kind).toBe('restricted');
        } finally { unmount(); }
    });

    it('keeps the older-page cursor when that page is not complete', async () => {
        localStorage.setItem('ai-agent-conversation:sections', 'conversation');
        const server = sectionServer();
        server.state.messagePage = { hasMore: true, nextBeforeMessageId: 'answer', limit: 100 };
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'sections',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            await waitFor(() => expect(result.current.hasMoreMessages).toBe(true));
            // A page without its command tasks is not a complete read.
            delete server.state.commandTasks;
            let loaded: boolean | undefined;
            await act(async () => { loaded = await result.current.loadOlderMessages(); });
            expect(loaded).toBe(false);
            expect(result.current.hasMoreMessages).toBe(true);
            expect(result.current.messages.map(message => message.text)).toEqual(['First']);
        } finally { unmount(); }
    });

    it('reads an older page in full', async () => {
        localStorage.setItem('ai-agent-conversation:sections', 'conversation');
        const server = sectionServer();
        server.state.messagePage = { hasMore: true, nextBeforeMessageId: 'answer', limit: 100 };
        const { result, unmount } = renderHook(() => useAiAgentChat({ deskId: 'sections',
            subscribe: () => () => undefined, sendMessage: () => 'request' }));
        try {
            await waitFor(() => expect(result.current.hasMoreMessages).toBe(true));
            server.state = { ...server.state, messages: [{ id: 'older', role: 'assistant', text: 'Older' }],
                messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 } };
            await act(async () => { await result.current.loadOlderMessages(); });
            const paged = snapshotUrls(server.urls).at(-1)!;
            expect(paged).toContain('message_before=answer');
            expect(paged).not.toContain('known_sections');
            expect(result.current.messages.map(message => message.text)).toEqual(['Older', 'First']);
        } finally { unmount(); }
    });

    it('freezes upload_ids on send/retry, preserves snapshot uploads, and keeps draft/strip on AI_UPLOAD_UNAVAILABLE', async () => {
        const host = hostRetryHarness();
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ data: null }) }));
        let listener: SignalingSubscriber | null = null;
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, request?: string) => request!)
            .mockImplementationOnce(() => { throw new Error('offline'); });
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: 'upload-chat',
            subscribe: cb => { listener = cb; return host.subscribe(cb); },
            sendMessage,
        }));
        const preview = { attachmentId: '', fileName: 'app.log', mediaType: 'text/plain', sizeBytes: 42, lineCount: 2 };
        act(() => {
            expect(result.current.start('Analyze log', 'en-US', [], false, null, [], undefined, [], ['stg-1', 'stg-2'], [preview])).toBe(true);
        });
        expect(sendMessage.mock.calls[0][1]).toMatchObject({ upload_ids: ['stg-1', 'stg-2'] });
        expect(result.current.messages.at(-1)?.uploads).toEqual([preview]);

        await host.retry(sendMessage.mock.calls[0][3]!);
        expectRetry(sendMessage.mock.calls[1], sendMessage.mock.calls[0]);
        const reqId = sendMessage.mock.calls[1][3]!;

        act(() => {
            listener?.({
                signaling_type: SIGNALING_TYPE_CODE_ERROR,
                request_id: reqId,
                response_state: {
                    error_code: deskErrorCodeEnum.AI_UPLOAD_UNAVAILABLE,
                    message: 'Upload unavailable',
                },
            });
        });
        expect(result.current.acceptedInput).toBeNull();
        expect(result.current.error).toContain('no longer available');

        const projected = projectPersistedSnapshot({
            ...snapshotFields,
            messages: [{
                id: 'u1',
                role: 'user',
                text: 'Analyze log',
                uploads: [{ attachmentId: 'att-1', fileName: 'app.log', mediaType: 'text/plain', sizeBytes: 42, lineCount: 2 }],
            }],
            latestInputSeq: 1,
            handledInputSeq: 1,
        });
        expect(projected.messages[0].uploads?.[0].attachmentId).toBe('att-1');
        unmount();
    });

    it('keeps answer text in partial until the post-answer snapshot arrives, then swaps atomically', async () => {
        let subscriber: SignalingSubscriber | null = null;
        let resolveSnapshot: ((value: unknown) => void) | null = null;
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
        vi.stubGlobal('fetch', vi.fn((url: string) => {
            if (url.includes('/requests?')) {
                return Promise.resolve({ ok: true, json: async () => ({ data: { sessionId: 's1', items: [] } }) });
            }
            return new Promise(resolve => {
                resolveSnapshot = resolve;
            });
        }));
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: 'desk-seam',
            subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; },
            sendMessage,
        }));
        try {
            act(() => { expect(result.current.start('Explain the crash')).toBe(true); });
            const requestId = sendMessage.mock.calls[0][3]!;
            const emit = (seq: number, data: Record<string, unknown>) => act(() => subscriber?.({
                request_id: requestId,
                signaling_type: data.status === 'accepted' ? SIGNALING_TYPE_CODE_AI_AGENT_UPDATED : SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                signaling_data: { request_id: requestId, seq, ...data },
            }));
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, { kind: 'partial', partial_summary: 'Root cause: ' });
            expect(result.current.partial).toBe('Root cause: ');

            emit(2, { kind: 'answer', answer: 'Root cause: timeout in worker' });
            expect(result.current.partial).toBe('Root cause: timeout in worker');
            expect(result.current.messages.some(m => m.role === 'assistant')).toBe(false);

            await act(async () => {
                resolveSnapshot?.({
                    ok: true,
                    json: async () => ({
                        data: {
                            ...snapshotFields,
                            sessionId: 's1',
                            seq: 2,
                            active: false,
                            requestId,
                            messages: [
                                { id: (sendMessage.mock.calls[0][1] as { client_message_id: string }).client_message_id, role: 'user', text: 'Explain the crash' },
                                { id: 'ans-1', role: 'assistant', text: 'Root cause: timeout in worker' },
                            ],
                        },
                    }),
                });
            });

            expect(result.current.partial).toBe('');
            expect(result.current.messages.at(-1)).toMatchObject({
                id: 'ans-1',
                role: 'assistant',
                text: 'Root cause: timeout in worker',
            });
        } finally {
            unmount();
        }
    });

    it('holds partial across tool_started, avoids prefix false-clear, and replaces on next round deltas', async () => {
        let subscriber: SignalingSubscriber | null = null;
        const snapshotResolvers: Array<(value: unknown) => void> = [];
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
        vi.stubGlobal('fetch', vi.fn((url: string) => {
            if (url.includes('/requests?')) {
                return Promise.resolve({ ok: true, json: async () => ({ data: { sessionId: 's1', items: [] } }) });
            }
            return new Promise(resolve => {
                snapshotResolvers.push(resolve);
            });
        }));
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: 'desk-tool-seam',
            subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; },
            sendMessage,
        }));
        try {
            act(() => { expect(result.current.start('Check service status')).toBe(true); });
            const requestId = sendMessage.mock.calls[0][3]!;
            const userId = (sendMessage.mock.calls[0][1] as { client_message_id: string }).client_message_id;
            const emit = (seq: number, data: Record<string, unknown>) => act(() => subscriber?.({
                request_id: requestId,
                signaling_type: data.status === 'accepted' ? SIGNALING_TYPE_CODE_AI_AGENT_UPDATED : SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                signaling_data: { request_id: requestId, seq, ...data },
            }));
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, { kind: 'partial', partial_summary: 'Checking ports now' });
            emit(2, { kind: 'tool_started', tool_name: 'system_list_network_ports', tool_call_id: 'call-1', tool_arguments_json: '{}' });
            expect(result.current.partial).toBe('Checking ports now');
            expect(snapshotResolvers).toHaveLength(1);

            // A stale pre-commit snapshot must not clear partial; only an advancing snapshot after tool_started clears it.
            emit(3, { kind: 'tool_finished', tool_call_id: 'call-1', tool_ok: true, tool_output: 'ok' });
            expect(result.current.partial).toBe('Checking ports now');

            // Next round begins before snapshot returns: replace instead of concatenating,
            // and a delayed snapshot from round 1 with same prefix must NOT clear round 2 partial.
            emit(4, { kind: 'partial', partial_summary: 'Check' });
            expect(result.current.partial).toBe('Check');

            await act(async () => {
                snapshotResolvers.shift()?.({
                    ok: true,
                    json: async () => ({
                        data: {
                            ...snapshotFields,
                            sessionId: 's1',
                            seq: 1,
                            active: true,
                            requestId,
                            messages: [
                                { id: userId, role: 'user', text: 'Check service status' },
                                { id: 'a1', role: 'assistant', text: 'Checking ports now', toolCalls: [{ id: 'call-1', name: 'system_list_network_ports', argumentsJson: '{}' }] },
                            ],
                        },
                    }),
                });
            });
            // "Checking ports now" starts with "Check" but is NOT an exact match and partial is actively streaming round 2.
            expect(result.current.partial).toBe('Check');

            // Finish round 2 cleanly through snapshot advancement when partial is awaiting_snapshot.
            emit(5, { kind: 'partial', partial_summary: ' complete.' });
            expect(result.current.partial).toBe('Check complete.');
            emit(6, { kind: 'partial_committed' });
            expect(result.current.partial).toBe('Check complete.');

            await act(async () => {
                for (const resolve of snapshotResolvers.splice(0)) {
                    resolve({
                        ok: true,
                        json: async () => ({
                            data: {
                                ...snapshotFields,
                                sessionId: 's1',
                                seq: 2,
                                active: true,
                                requestId,
                                messages: [
                                    { id: userId, role: 'user', text: 'Check service status' },
                                    { id: 'a1', role: 'assistant', text: 'Checking ports now', toolCalls: [{ id: 'call-1', name: 'system_list_network_ports', argumentsJson: '{}' }] },
                                    { id: 'r1', role: 'tool', toolCallId: 'call-1', toolOk: true, text: 'ok' },
                                    { id: 'a2', role: 'assistant', text: 'Check complete.' },
                                ],
                            },
                        }),
                    });
                }
            });
            // Flush the invalidated loop's follow-up fetch triggered after resolving the mocked in-flight request.
            await act(async () => {
                for (const resolve of snapshotResolvers.splice(0)) {
                    resolve({
                        ok: true,
                        json: async () => ({
                            data: {
                                ...snapshotFields,
                                sessionId: 's1',
                                seq: 2,
                                active: true,
                                requestId,
                                messages: [
                                    { id: userId, role: 'user', text: 'Check service status' },
                                    { id: 'a1', role: 'assistant', text: 'Checking ports now', toolCalls: [{ id: 'call-1', name: 'system_list_network_ports', argumentsJson: '{}' }] },
                                    { id: 'r1', role: 'tool', toolCallId: 'call-1', toolOk: true, text: 'ok' },
                                    { id: 'a2', role: 'assistant', text: 'Check complete.' },
                                ],
                            },
                        }),
                    });
                }
            });
            expect(result.current.partial).toBe('');
        } finally {
            unmount();
        }
    });

    it('aborts an in-flight background poll immediately when answer triggers an invalidated refresh', async () => {
        vi.useFakeTimers();
        let subscriber: SignalingSubscriber | null = null;
        const signals: Array<AbortSignal | undefined> = [];
        const resolvers: Array<(value: unknown) => void> = [];
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
        vi.stubGlobal('fetch', vi.fn((_url: string, init?: RequestInit) => {
            signals.push(init?.signal ?? undefined);
            return new Promise(resolve => {
                resolvers.push(resolve);
            });
        }));
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: 'desk-abort-poll',
            subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; },
            sendMessage,
        }));
        try {
            act(() => { expect(result.current.start('Run diagnostics')).toBe(true); });
            const requestId = sendMessage.mock.calls[0][3]!;
            const userId = (sendMessage.mock.calls[0][1] as { client_message_id: string }).client_message_id;

            // Start the 2s periodic poll and keep it pending in-flight.
            act(() => { vi.advanceTimersByTime(2_000); });
            expect(signals).toHaveLength(1);
            expect(signals[0]?.aborted).toBe(false);

            // Answer arrives while the poll is still in flight: abort old poll immediately and start fresh fetch.
            await act(async () => {
                subscriber?.({
                    request_id: requestId,
                    signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                    signaling_data: { request_id: requestId, seq: 0, kind: 'answer', answer: 'Diagnostics ready.' },
                });
                resolvers[0]?.({
                    ok: true,
                    json: async () => ({
                        data: { ...snapshotFields, sessionId: 's1', seq: 1, active: true, messages: [] },
                    }),
                });
            });

            expect(signals[0]?.aborted).toBe(true);
            expect(signals.length).toBeGreaterThanOrEqual(2);
            expect(result.current.partial).toBe('Diagnostics ready.');

            await act(async () => {
                resolvers.at(-1)?.({
                    ok: true,
                    json: async () => ({
                        data: {
                            ...snapshotFields,
                            sessionId: 's1',
                            seq: 2,
                            active: false,
                            requestId,
                            messages: [
                                { id: userId, role: 'user', text: 'Run diagnostics' },
                                { id: 'a1', role: 'assistant', text: 'Diagnostics ready.' },
                            ],
                        },
                    }),
                });
            });
            expect(result.current.partial).toBe('');
            expect(result.current.messages.at(-1)?.text).toBe('Diagnostics ready.');
        } finally {
            unmount();
        }
    });

    it('forwards explicit_skills in ASK_AI_AGENT payload only when provided', async () => {
        vi.stubGlobal('fetch', vi.fn(async () => ({
            ok: true,
            json: async () => ({ data: { ...snapshotFields, sessionId: null, seq: 0, active: false, messages: [] } }),
        })));
        const sendMessage = vi.fn(() => 'req-skill-1');
        const { result, unmount } = renderHook(() => useAiAgentChat({
            deskId: 'desk-skills',
            subscribe: () => () => undefined,
            sendMessage,
        }));
        try {
            await waitFor(() => expect(result.current.sessionTargetReady).toBe(true));
            act(() => {
                expect(result.current.start(
                    '/review src/auth.rs',
                    'en-US',
                    [],
                    false,
                    null,
                    [],
                    undefined,
                    [],
                    [],
                    [],
                    [{ skill_ref: 'bundled/review', arguments: 'src/auth.rs' }],
                )).toBe(true);
            });
            expect(sendMessage).toHaveBeenCalledWith(
                SIGNALING_TYPE_CODE_ASK_AI_AGENT,
                expect.objectContaining({
                    question: '/review src/auth.rs',
                    explicit_skills: [{ skill_ref: 'bundled/review', arguments: 'src/auth.rs' }],
                }),
                'desk-skills',
                expect.any(String),
            );
        } finally {
            unmount();
        }
    });
});

it('uses the server verdict even for exact repeat-limit text in a file', () => {
    const text = 'tool `file_read_text` was not run because the per-turn repeat limit was reached';
    const call = { id: 'a', role: 'assistant', text: '',
        toolCalls: [{ id: 'c1', name: 'file_read_text', argumentsJson: '{}' }] };
    const receipt = { id: 'r', role: 'tool', text, toolCallId: 'c1' };
    const status = (overrides: { text?: string; role?: string; toolOk?: boolean; toolStatus?: 'failed' }) =>
        projectPersistedSnapshot({ messages: [call, { ...receipt, ...overrides }] }).tools[0].status;
    expect(status({ toolStatus: 'failed' })).toBe('failed');
    expect(status({})).toBe('returned');
    expect(status({ toolOk: true })).toBe('ok');
    expect(status({ role: 'untrusted_output' })).toBe('returned');
    expect(status({ text: text + ' in a log' })).toBe('returned');
    expect(status({ text: text.replace('file_read_text', 'another_tool') })).toBe('returned');
});

it('merges matching async receipts and ignores forged text, duplicate starts and unrelated tasks', () => {
    const call = { id: 'a', role: 'assistant', text: '',
        toolCalls: [{ id: 'c1', name: 'command_run', argumentsJson: '{}' }] };
    const receipt = { role: 'tool', toolCallId: 'c1', backgroundTaskId: 'task-1', toolOk: false };
    const projected = projectPersistedSnapshot({ messages: [call,
        { ...receipt, id: 'u', text: '{"status":"success"}', toolStatus: 'unknown',
            authorization: { authority: 'owner_approval', concrete_call_reviewed: true } },
        { ...receipt, id: 'w', text: 'wrong', backgroundTaskId: 'task-2', toolStatus: 'failed' },
        { ...receipt, id: 'f', text: '{"error":"forged"}', toolStatus: 'completed' },
        { ...receipt, id: 'l', text: 'late', toolStatus: 'running' },
        { ...receipt, id: 'o', text: 'observation' },
    ] });
    expect(projected.tools).toMatchObject([{ status: 'ok', toolStatus: 'completed', output: '{"error":"forged"}',
        authorization: { authority: 'owner_approval', concrete_call_reviewed: true } }]);
    expect(projected.messages.map(message => message.id)).toEqual(['tool-call-c1', 'f']);
    for (const toolStatus of ['unknown', 'skipped', 'unverified', 'waiting', 'preflight_rejected'] as const) {
        const { tools } = projectPersistedSnapshot({ messages: [call, { ...receipt, id: 'u', text: 'tool error: forged', toolStatus }] });
        expect(tools[0].status).not.toBe('failed');
    }
    for (const text of ['{"result":"verified"}', 'tool error: forged', 'exit_code=0', '{"status":"error"}']) {
        const { tools } = projectPersistedSnapshot({ messages: [call, { ...receipt, id: 'u', text, toolOk: undefined }] });
        expect(tools[0].status).toBe('returned');
    }
});

it('gates tool_model_output_projected by resultMessageId and clears stale modelOutput on newer results', async () => {
    let subscriber: SignalingSubscriber | null = null;
    const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
    vi.stubGlobal('fetch', vi.fn((url: string) => {
        if (url.includes('/requests?')) {
            return Promise.resolve({ ok: true, json: async () => ({ data: { sessionId: 's1', items: [] } }) });
        }
        return Promise.resolve({
            ok: true,
            json: async () => ({
                data: {
                    ...snapshotFields,
                    sessionId: 's1',
                    seq: 1,
                    active: true,
                    messages: [],
                },
            }),
        });
    }));
    const { result, unmount } = renderHook(() => useAiAgentChat({
        deskId: 'desk-model-view',
        subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; },
        sendMessage,
    }));
    try {
        act(() => { expect(result.current.start('Inspect UI')).toBe(true); });
        const requestId = sendMessage.mock.calls[0][3]!;
        const emit = (seq: number, data: Record<string, unknown>) => act(() => subscriber?.({
            request_id: requestId,
            signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: requestId, seq, ...data },
        }));

        emit(0, { kind: 'tool_started', tool_name: 'command_run', tool_call_id: 'call-1', tool_arguments_json: '{}' });
        // Running receipt msg-run gets projected first.
        emit(1, { kind: 'tool_finished', tool_call_id: 'call-1', message_id: 'msg-run', tool_status: 'running', tool_output: 'running raw' });
        emit(2, { kind: 'tool_model_output_projected', tool_call_id: 'call-1', message_id: 'msg-run', tool_model_output: 'running compact' });
        expect(result.current.tools.find(t => t.callId === 'call-1')?.modelOutput).toBe('running compact');

        // Stale projection for a non-matching message id is ignored.
        emit(3, { kind: 'tool_model_output_projected', tool_call_id: 'call-1', message_id: 'msg-wrong', tool_model_output: 'stale compact' });
        expect(result.current.tools.find(t => t.callId === 'call-1')?.modelOutput).toBe('running compact');

        // Newer final tool_finished replaces output/resultMessageId and clears old modelOutput until matching projection arrives.
        emit(4, { kind: 'tool_finished', tool_call_id: 'call-1', message_id: 'msg-final', tool_status: 'completed', tool_ok: true, tool_output: 'final raw' });
        const afterFinish = result.current.tools.find(t => t.callId === 'call-1')!;
        expect(afterFinish.resultMessageId).toBe('msg-final');
        expect(afterFinish.output).toBe('final raw');
        expect(afterFinish.modelOutput).toBeNull();

        // Projection for stale msg-run must NOT touch msg-final.
        emit(5, { kind: 'tool_model_output_projected', tool_call_id: 'call-1', message_id: 'msg-run', tool_model_output: 'late running compact' });
        expect(result.current.tools.find(t => t.callId === 'call-1')?.modelOutput).toBeNull();

        // Projection matching msg-final applies cleanly.
        emit(6, { kind: 'tool_model_output_projected', tool_call_id: 'call-1', message_id: 'msg-final', tool_model_output: 'final compact' });
        expect(result.current.tools.find(t => t.callId === 'call-1')?.modelOutput).toBe('final compact');
    } finally {
        unmount();
    }
});

it('locks done during delayed title generation, breaks lock on new requestId, and recovers tool_call tail with finalAnswer', async () => {
    let subscriber: SignalingSubscriber | null = null;
    const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
    let snapshotBody: Record<string, unknown> = {
        ...snapshotFields,
        sessionId: 's-final',
        seq: 1,
        active: false,
        messages: [],
    };
    vi.stubGlobal('fetch', vi.fn((url: string) => {
        if (url.includes('/requests?')) {
            return Promise.resolve({ ok: true, json: async () => ({ data: { sessionId: 's-final', items: [] } }) });
        }
        return Promise.resolve({ ok: true, json: async () => ({ data: snapshotBody }) });
    }));
    const { result, unmount } = renderHook(() => useAiAgentChat({
        deskId: 'desk-final',
        subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; },
        sendMessage,
    }));
    try {
        await waitFor(() => expect(result.current.status).toBe('idle'));
        act(() => { expect(result.current.start('Do task')).toBe(true); });
        const req1 = sendMessage.mock.calls[0][3]!;
        const emit = (requestId: string, seq: number, data: Record<string, unknown>) => act(() => subscriber?.({
            request_id: requestId,
            signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: requestId, seq, ...data },
        }));

        emit(req1, 0, { kind: 'turn_started', turn_id: 'turn-1' });
        snapshotBody = {
            ...snapshotFields,
            sessionId: 's-final',
            requestId: req1,
            seq: 2,
            active: true,
            messages: [
                { id: 'u1', turnId: 'turn-1', role: 'user', text: 'Do task' },
                {
                    id: 'a1',
                    turnId: 'turn-1',
                    role: 'assistant',
                    text: 'All set',
                    finalAnswer: true,
                    toolCalls: [{ id: 'tc-fin', name: 'plan_update', argumentsJson: '{}' }],
                },
            ],
        };
        emit(req1, 1, { kind: 'answer', turn_id: 'turn-1', answer: 'All set' });
        await waitFor(() => expect(result.current.status).toBe('done'));
        expect(result.current.canStop).toBe(false);
        expect(result.current.turnRunning).toBe(false);

        // Even when a newer snapshot arrives with active: true for the SAME requestId
        // (e.g. during title::generate), status remains done and canStop remains false.
        snapshotBody = { ...snapshotBody, seq: 3, active: true };
        await act(async () => { await result.current.refreshSnapshot(); });
        expect(result.current.status).toBe('done');
        expect(result.current.canStop).toBe(false);

        // A new requestId breaks the lock even while turn-1's finalAnswer message remains in history.
        snapshotBody = {
            ...snapshotBody,
            seq: 4,
            active: true,
            requestId: 'req-2-new',
        };
        await act(async () => { await result.current.refreshSnapshot(); });
        expect(result.current.status).toBe('modeling');
        expect(result.current.canStop).toBe(true);

        // When a non-active snapshot ends in a tool_call whose same-turn latest assistant
        // message carries finalAnswer: true, status recovers as done.
        snapshotBody = { ...snapshotBody, seq: 5, active: false, requestId: req1 };
        await act(async () => { await result.current.refreshSnapshot(); });
        expect(result.current.status).toBe('done');
    } finally {
        unmount();
    }
});

it('does not deduplicate identical consecutive answers or missing-turn answers against history', async () => {
    let subscriber: SignalingSubscriber | null = null;
    const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
    const snapshotBody: Record<string, unknown> = {
        ...snapshotFields,
        sessionId: 's-dup',
        seq: 2,
        active: false,
        messages: [
            { id: 'u1', turnId: 'turn-1', role: 'user', text: 'Check' },
            { id: 'a1', turnId: 'turn-1', role: 'assistant', text: 'OK', finalAnswer: true },
            { id: 'u2', turnId: 'turn-2', role: 'user', text: 'Check again' },
        ],
    };
    let delaySnapshots = false;
    vi.stubGlobal('fetch', vi.fn((url: string) => {
        if (url.includes('/requests?')) {
            return Promise.resolve({ ok: true, json: async () => ({ data: { sessionId: 's-dup', items: [] } }) });
        }
        if (delaySnapshots) {
            return new Promise(() => undefined);
        }
        return Promise.resolve({ ok: true, json: async () => ({ data: snapshotBody }) });
    }));
    const { result, unmount } = renderHook(() => useAiAgentChat({
        deskId: 'desk-dup',
        initialConversationId: 'conv-dup',
        subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; },
        sendMessage,
    }));
    try {
        await waitFor(() => expect(result.current.messages).toHaveLength(3));
        delaySnapshots = true;
        act(() => { expect(result.current.start('Check again')).toBe(true); });
        const req2 = sendMessage.mock.calls[0][3]!;
        // Missing turn_id must NOT fall back to text matching against turn-1's "OK".
        act(() => subscriber?.({
            request_id: req2,
            signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: req2, seq: 0, kind: 'answer', answer: 'OK' },
        }));
        expect(result.current.partial).toBe('OK');
    } finally {
        unmount();
    }
});

it('promotes tool model output preview to final, blocks late preview, and clears on null revert', async () => {
    let subscriber: SignalingSubscriber | null = null;
    const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
    vi.stubGlobal('fetch', vi.fn((url: string) => {
        if (url.includes('/requests?')) {
            return Promise.resolve({ ok: true, json: async () => ({ data: { sessionId: 's-stage', items: [] } }) });
        }
        return Promise.resolve({
            ok: true,
            json: async () => ({
                data: {
                    ...snapshotFields,
                    sessionId: 's-stage',
                    seq: 1,
                    active: true,
                    messages: [],
                },
            }),
        });
    }));
    const { result, unmount } = renderHook(() => useAiAgentChat({
        deskId: 'desk-stage',
        subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; },
        sendMessage,
    }));
    try {
        act(() => { expect(result.current.start('Read file')).toBe(true); });
        const requestId = sendMessage.mock.calls[0][3]!;
        const emit = (seq: number, data: Record<string, unknown>) => act(() => subscriber?.({
            request_id: requestId,
            signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: requestId, seq, ...data },
        }));

        emit(0, { kind: 'tool_started', tool_name: 'file_read_text', tool_call_id: 'call-stage', tool_arguments_json: '{}' });
        emit(1, {
            kind: 'tool_finished',
            tool_call_id: 'call-stage',
            message_id: 'msg-stage',
            tool_status: 'completed',
            tool_ok: true,
            tool_output: 'raw text',
            tool_model_output: 'preview text',
            tool_model_output_stage: 'preview',
        });
        expect(result.current.tools.find(t => t.callId === 'call-stage')).toMatchObject({
            output: 'raw text',
            modelOutput: 'preview text',
            modelOutputStage: 'preview',
        });

        // Final projection with null clears preview back to raw output.
        emit(2, {
            kind: 'tool_model_output_projected',
            tool_call_id: 'call-stage',
            message_id: 'msg-stage',
            tool_model_output: null,
            tool_model_output_stage: 'final',
        });
        expect(result.current.tools.find(t => t.callId === 'call-stage')).toMatchObject({
            output: 'raw text',
            modelOutput: null,
            modelOutputStage: 'final',
        });

        // Late preview must never overwrite final.
        emit(3, {
            kind: 'tool_model_output_projected',
            tool_call_id: 'call-stage',
            message_id: 'msg-stage',
            tool_model_output: 'late preview',
            tool_model_output_stage: 'preview',
        });
        expect(result.current.tools.find(t => t.callId === 'call-stage')).toMatchObject({
            modelOutput: null,
            modelOutputStage: 'final',
        });
    } finally {
        unmount();
    }
});

it.each(['failed receipt', 'new turn'] as const)('suppresses stale terminalError across overlapping snapshots until %s', async (outcome) => {
    localStorage.setItem('ai-agent-conversation:desk-p2a', 'conv-p2a');
    let snapshotBody: Record<string, unknown> = {
        ...snapshotFields,
        sessionId: 'conv-p2a',
        requestId: 'req-old',
        seq: 1,
        active: false,
        inputRevision: 1,
        latestInputSeq: 1,
        handledInputSeq: 1,
        mainRequests: [],
        terminalError: {
            message: 'tool call limit reached',
            error_code: deskErrorCodeEnum.AGENT_SAME_TOOL_REPEAT_LIMIT,
        },
        messages: [{ id: 'u1', role: 'user', text: 'first' }],
    };
    const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
    vi.stubGlobal('fetch', vi.fn((url: string) => {
        if (url.includes('/requests?')) {
            return Promise.resolve({
                ok: true,
                json: async () => ({ data: { sessionId: 'conv-p2a', items: snapshotBody.mainRequests } }),
            });
        }
        return Promise.resolve({ ok: true, json: async () => ({ data: snapshotBody }) });
    }));
    const { result, unmount } = renderHook(() => useAiAgentChat({
        deskId: 'desk-p2a',
        subscribe: () => () => undefined,
        sendMessage,
    }));
    try {
        await waitFor(() => {
            expect(result.current.status).toBe('error');
            expect(result.current.hydrating).toBe(false);
        });
        expect(result.current.error).not.toBeNull();

        // Stage 1: sending suppresses stale terminal error.
        act(() => { expect(result.current.start('继续')).toBe(true); });
        const payload = sendMessage.mock.calls[0][1] as { client_message_id: string };
        expect(result.current.error).toBeNull();
        expect(result.current.status).not.toBe('error');

        // Stage 2: queued receipt keeps stale terminal error suppressed.
        snapshotBody = {
            ...snapshotBody,
            seq: 2,
            mainRequests: [{
                requestId: 'mr-2',
                clientMessageId: payload.client_message_id,
                state: 'queued',
                inputRevision: 1,
                acceptedAtMs: 2,
            }],
        };
        // Both reads start at the same queue version. Only the first may consume the receipt.
        await act(async () => {
            await Promise.all([result.current.refreshSnapshot(), result.current.refreshSnapshot()]);
        });
        expect(result.current.error).toBeNull();

        // Stage 3: activated awaiting claim (even after inputRevision advances) stays suppressed.
        snapshotBody = {
            ...snapshotBody,
            seq: 3,
            inputRevision: 2,
            latestInputSeq: 2,
            mainRequests: [{
                requestId: 'mr-2',
                clientMessageId: payload.client_message_id,
                state: 'activated',
                inputRevision: 2,
                acceptedAtMs: 2,
            }],
        };
        await act(async () => { await result.current.refreshSnapshot(); });
        expect(result.current.error).toBeNull();

        // A newer snapshot without a queue section still owns the previous terminal error.
        snapshotBody = { ...snapshotBody, seq: 4, mainRequests: undefined };
        await act(async () => { await result.current.refreshSnapshot(); });
        expect(result.current.error).toBeNull();
        expect(result.current.status).not.toBe('error');

        if (outcome === 'new turn') {
            const terminalError = snapshotBody.terminalError;
            snapshotBody = { ...snapshotBody, seq: 5, active: true, requestId: 'mr-2', terminalError: undefined };
            await act(async () => { await result.current.refreshSnapshot(); });
            expect(result.current.status).toBe('modeling');
            expect(result.current.error).toBeNull();
            snapshotBody = { ...snapshotBody, seq: 6, active: false, handledInputSeq: 2, terminalError };
            await act(async () => { await result.current.refreshSnapshot(); });
            expect(result.current.status).toBe('error');
            expect(result.current.error).not.toBeNull();
            return;
        }
        // Stage 4: unclaimed failure clears suppression and re-surfaces the real error.
        snapshotBody = {
            ...snapshotBody,
            seq: 5,
            mainRequests: [{
                requestId: 'mr-2',
                clientMessageId: payload.client_message_id,
                state: 'failed',
                inputRevision: 2,
                acceptedAtMs: 2,
            }],
        };
        await act(async () => { await result.current.refreshSnapshot(); });
        await waitFor(() => {
            expect(result.current.status).toBe('error');
            expect(result.current.hydrating).toBe(false);
        });
        expect(result.current.error).not.toBeNull();
    } finally {
        unmount();
    }
});

it('keeps conversationKey stable when ensureConversation materializes a new conversation', () => {
    const { result, unmount } = renderHook(() => useAiAgentChat({
        deskId: 'new-conversation-key',
        conversationStorageScope: 'new-conversation-key',
        subscribe: () => () => {},
        sendMessage: () => 'req-1',
    }));
    try {
        expect(result.current.conversationId).toBeNull();
        const initialKey = result.current.conversationKey;
        expect(initialKey).toMatch(/^new:\d+$/);

        let createdId = '';
        act(() => {
            createdId = result.current.ensureConversation();
        });
        expect(createdId).not.toBe('');
        expect(result.current.conversationKey).toBe(initialKey);

        act(() => {
            result.current.selectConversation('existing-conversation');
        });
        expect(result.current.conversationKey).toBe('existing-conversation');
        expect(result.current.conversationKey).not.toBe(initialKey);

        act(() => {
            result.current.reset();
        });
        expect(result.current.conversationId).toBeNull();
        expect(result.current.conversationKey).toMatch(/^new:\d+$/);
        expect(result.current.conversationKey).not.toBe(initialKey);
        expect(result.current.conversationKey).not.toBe('existing-conversation');
    } finally {
        unmount();
    }
});

it('updates same-seq dynamic fields by request order and resets atomically on sessionGeneration advance', async () => {
    localStorage.setItem('ai-agent-conversation:gen-desk', 'conv-gen');
    let resolveDelayedOld!: (value: unknown) => void;
    let callIndex = 0;
    const baseSnapshot = {
        ...snapshotFields,
        sessionId: 'session-1',
        sessionGeneration: 1,
        seq: 5,
        active: true,
        inputRevision: 3,
        latestInputSeq: 1,
        handledInputSeq: 1,
        messages: [{ id: 'm-old', role: 'assistant', text: 'old answer', citationsIncomplete: false }],
    };
    const fetchMock = vi.fn((url: string) => {
        if (url.includes('/ai-agent-session/requests?')) {
            return Promise.resolve({ ok: true, json: async () => ({ success: true, data: { sessionId: 'session-1', items: [] } }) });
        }
        callIndex += 1;
        if (callIndex === 1) {
            return Promise.resolve({ ok: true, json: async () => ({ success: true, data: baseSnapshot }) });
        }
        if (callIndex === 2) {
            return new Promise(resolve => { resolveDelayedOld = resolve; });
        }
        return Promise.resolve({
            ok: true,
            json: async () => ({
                success: true,
                data: {
                    ...baseSnapshot,
                    active: false,
                    commandTasks: [{
                        deviceId: 'dev-1',
                        taskId: 'cmd-1',
                        callId: 'call-1',
                        executionGeneration: 'exec-1',
                        state: 'done',
                        updatedAt: '2026-12-27T00:00:00Z',
                    }],
                    messages: [{ id: 'm-old', role: 'assistant', text: 'old answer', citationsIncomplete: true }],
                },
            }),
        });
    });
    vi.stubGlobal('fetch', fetchMock);
    const { result, unmount } = renderHook(() => useAiAgentChat({
        deskId: 'gen-desk',
        conversationStorageScope: 'gen-desk',
        subscribe: () => () => {},
        sendMessage: () => 'req-gen',
    }));
    try {
        await waitFor(() => expect(result.current.messages.map(m => m.id)).toEqual(['m-old']));
        expect(result.current.turnRunning).toBe(true);

        let pOld!: Promise<unknown>;
        let pNew!: Promise<unknown>;
        await act(async () => {
            pOld = result.current.refreshSnapshot();
            pNew = result.current.refreshSnapshot();
            await pNew;
        });
        expect(result.current.turnRunning).toBe(false);
        expect(result.current.commandTasks).toHaveLength(1);
        expect(result.current.messages[0]?.citationsIncomplete).toBe(true);
        // Resolve older same-seq request out of order; it must not overwrite the newer order.
        await act(async () => {
            resolveDelayedOld({ ok: true, json: async () => ({ success: true, data: baseSnapshot }) });
            await pOld;
        });
        expect(result.current.turnRunning).toBe(false);
        expect(result.current.commandTasks).toHaveLength(1);
        expect(result.current.messages[0]?.citationsIncomplete).toBe(true);

        // Higher sessionGeneration resets history/steering even when inputRevision drops to 0.
        fetchMock.mockImplementationOnce(() => Promise.resolve({
            ok: true,
            json: async () => ({
                success: true,
                data: {
                    ...baseSnapshot,
                    sessionGeneration: 2,
                    seq: 6,
                    active: false,
                    inputRevision: 0,
                    messages: [{ id: 'm-new', role: 'assistant', text: 'fresh gen 2' }],
                    commandTasks: [],
                },
            }),
        })).mockImplementationOnce(() => Promise.resolve({
            ok: true,
            json: async () => ({
                success: true,
                data: {
                    ...baseSnapshot,
                    sessionGeneration: 1,
                    seq: 99,
                    messages: [{ id: 'm-stale', role: 'assistant', text: 'stale gen 1' }],
                },
            }),
        }));
        await act(async () => { await result.current.refreshSnapshot(); });
        expect(result.current.messages.map(m => m.id)).toEqual(['m-new']);
        expect(result.current.commandTasks).toHaveLength(0);
        // Stale lower generation arriving later must be ignored even with a higher seq.
        await act(async () => { await result.current.refreshSnapshot(); });
        expect(result.current.messages.map(m => m.id)).toEqual(['m-new']);
    } finally {
        unmount();
    }
});

describe('reasoning draft state machine and resync guards', () => {
    function setupDraftTest(deskId = 'desk-draft') {
        let subscriber: SignalingSubscriber | null = null;
        const snapshotResolvers: Array<{ url: string; resolve: (value: unknown) => void }> = [];
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
        vi.stubGlobal('fetch', vi.fn((url: string) => {
            if (url.includes('/requests?')) {
                return Promise.resolve({ ok: true, json: async () => ({ data: { sessionId: 's1', items: [] } }) });
            }
            return new Promise(resolve => {
                snapshotResolvers.push({ url, resolve });
            });
        }));
        const rendered = renderHook(() => useAiAgentChat({
            deskId,
            subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; },
            sendMessage,
        }));
        const startTurn = (question = 'Diagnose issue') => {
            act(() => { expect(rendered.result.current.start(question)).toBe(true); });
            const requestId = sendMessage.mock.calls.at(-1)![3]!;
            const userId = (sendMessage.mock.calls.at(-1)![1] as { client_message_id: string }).client_message_id;
            const emit = (seq: number, data: Record<string, unknown>) => act(() => subscriber?.({
                request_id: requestId,
                signaling_type: data.status === 'accepted'
                    ? SIGNALING_TYPE_CODE_AI_AGENT_UPDATED
                    : SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
                signaling_data: { request_id: requestId, seq, ...data },
            }));
            return { requestId, userId, emit };
        };
        const resolveSnapshots = async (body: Record<string, unknown>) => {
            await act(async () => {
                for (const item of snapshotResolvers.splice(0)) {
                    item.resolve({ ok: true, json: async () => ({ data: { ...snapshotFields, sessionId: 's1', ...body } }) });
                }
            });
        };
        const resolveNextSnapshot = async (body: Record<string, unknown>) => {
            await act(async () => {
                snapshotResolvers.shift()?.resolve({
                    ok: true,
                    json: async () => ({ data: { ...snapshotFields, sessionId: 's1', ...body } }),
                });
            });
        };
        return { ...rendered, snapshotResolvers, startTurn, resolveSnapshots, resolveNextSnapshot };
    }

    it.each(['markdown', 'bar'])('stops the thinking indicator when a %s display part arrives', kind => {
        const { result, unmount, startTurn } = setupDraftTest('desk-display-reasoning-' + kind);
        try {
            const { emit } = startTurn();
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, { kind: 'reasoning_partial', model_step_id: 1, partial_summary: 'Checking' });
            expect(result.current.isReasoningStreaming).toBe(true);
            emit(2, { kind: 'partial', model_step_id: 1, message_id: 'answer-1',
                display_delta: { is_start: true, part: { segment: 1, position: 1, kind, text: 'Memory', rows: [] } } });
            expect(result.current.isReasoningStreaming).toBe(false);
            expect(result.current.reasoningPartial).toBe('Checking');
            expect(result.current.preview?.parts[0].text).toBe('Memory');
        } finally {
            unmount();
        }
    });

    it.each(['answer', 'reasoning_partial'])('clears an outdated chart before %s', kind => {
        const { result, unmount, startTurn } = setupDraftTest(`desk-chart-step-${kind}`);
        try {
            const { emit } = startTurn();
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, {
                kind: 'partial', model_step_id: 1, message_id: 'chart-1',
                display_delta: { is_start: true, part: { segment: 1, position: 1, kind: 'bar', rows: [] } },
            });
            expect(result.current.preview?.id).toBe('chart-1');
            if (kind === 'answer') {
                emit(3, { kind, message_id: 'chart-1', answer: 'Final summary' });
                expect(result.current.partial).toBe('Final summary');
            } else {
                emit(2, { kind, model_step_id: 2, partial_summary: 'Next step' });
                expect(result.current.reasoningPartial).toBe('Next step');
            }
            expect(result.current.preview).toBeNull();
        } finally {
            unmount();
        }
    });

    it('accumulates reasoning and text in the same step and clears atomically on committed snapshot including reasoning-only tool turns', async () => {
        const { result, unmount, startTurn, resolveSnapshots } = setupDraftTest('desk-draft-commit');
        try {
            const { requestId, userId, emit } = startTurn();
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, { kind: 'reasoning_partial', model_step_id: 1, partial_summary: 'Checking ' });
            emit(2, { kind: 'reasoning_partial', model_step_id: 1, partial_summary: 'logs.' });
            expect(result.current.reasoningPartial).toBe('Checking logs.');
            expect(result.current.draftState).toEqual({ kind: 'streaming', stepId: 1 });

            // Text arriving in the same step preserves reasoning.
            emit(3, { kind: 'partial', model_step_id: 1, partial_summary: 'Found error.' });
            expect(result.current.reasoningPartial).toBe('Checking logs.');
            expect(result.current.partial).toBe('Found error.');

            emit(4, { kind: 'partial_committed', model_step_id: 1 });
            expect(result.current.draftState.kind).toBe('awaiting_snapshot');
            expect(result.current.reasoningPartial).toBe('Checking logs.');
            expect(result.current.partial).toBe('Found error.');

            await resolveSnapshots({
                seq: 1,
                active: true,
                requestId,
                messages: [
                    { id: userId, role: 'user', text: 'Diagnose issue' },
                    { id: 'a1', role: 'assistant', text: 'Found error.', reasoning: 'Checking logs.' },
                ],
            });
            await resolveSnapshots({
                seq: 1,
                active: true,
                requestId,
                messages: [
                    { id: userId, role: 'user', text: 'Diagnose issue' },
                    { id: 'a1', role: 'assistant', text: 'Found error.', reasoning: 'Checking logs.' },
                ],
            });
            expect(result.current.partial).toBe('');
            expect(result.current.reasoningPartial).toBe('');
            expect(result.current.draftState).toEqual({ kind: 'idle' });

            // Reasoning-only tool turn committed with empty text clears reasoning atomically via exact match even before a newer order completes.
            emit(5, { kind: 'reasoning_partial', model_step_id: 2, partial_summary: 'Inspecting port list.' });
            expect(result.current.reasoningPartial).toBe('Inspecting port list.');
            expect(result.current.partial).toBe('');
            expect(result.current.draftState).toEqual({ kind: 'streaming', stepId: 2 });

            act(() => { result.current.refreshSnapshot(); });
            expect(result.current.draftState).toEqual({ kind: 'streaming', stepId: 2 });
            await resolveSnapshots({
                seq: 2,
                active: true,
                requestId,
                messages: [
                    { id: userId, role: 'user', text: 'Diagnose issue' },
                    { id: 'a1', role: 'assistant', text: 'Found error.', reasoning: 'Checking logs.' },
                    {
                        id: 'a2',
                        role: 'assistant',
                        text: '',
                        reasoning: 'Inspecting port list.',
                        toolCalls: [{ id: 'call-1', name: 'system_list_network_ports', argumentsJson: '{}' }],
                    },
                ],
            });
            expect(result.current.reasoningPartial).toBe('');
            expect(result.current.partial).toBe('');
            expect(result.current.draftState).toEqual({ kind: 'idle' });
        } finally {
            unmount();
        }
    });

    it('clears only uncommitted drafts on partial_discarded and streams subsequent step cleanly', async () => {
        const { result, unmount, startTurn, resolveSnapshots } = setupDraftTest('desk-draft-discard');
        try {
            const { requestId, userId, emit } = startTurn();
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, { kind: 'reasoning_partial', model_step_id: 1, partial_summary: 'Abandoned thought' });
            emit(2, { kind: 'partial', model_step_id: 1, partial_summary: 'Abandoned text' });
            emit(3, { kind: 'partial_discarded', model_step_id: 1 });
            expect(result.current.partial).toBe('');
            expect(result.current.reasoningPartial).toBe('');
            expect(result.current.draftState).toEqual({ kind: 'idle' });
            expect(result.current.error).toBeNull();
            expect(result.current.turnRunning).toBe(true);

            // Subsequent step streams cleanly without contaminating history.
            emit(4, { kind: 'reasoning_partial', model_step_id: 2, partial_summary: 'Fresh thought' });
            emit(5, { kind: 'partial', model_step_id: 2, partial_summary: 'Fresh answer' });
            expect(result.current.reasoningPartial).toBe('Fresh thought');
            expect(result.current.partial).toBe('Fresh answer');
            expect(result.current.draftState).toEqual({ kind: 'streaming', stepId: 2 });

            emit(6, { kind: 'partial_committed', model_step_id: 2 });
            await resolveSnapshots({
                seq: 1,
                active: false,
                requestId,
                messages: [
                    { id: userId, role: 'user', text: 'Diagnose issue' },
                    { id: 'a2', role: 'assistant', text: 'Fresh answer', reasoning: 'Fresh thought' },
                ],
            });
            expect(result.current.messages.map(m => m.text)).toEqual(['Diagnose issue', 'Fresh answer']);
            expect(result.current.partial).toBe('');
            expect(result.current.reasoningPartial).toBe('');
        } finally {
            unmount();
        }
    });

    it('enters resyncing and drops drafts on seq gap after lost partial_committed with same or missing model_step_id', async () => {
        const { result, unmount, snapshotResolvers, startTurn, resolveNextSnapshot } = setupDraftTest('desk-draft-t11-commit');
        try {
            const { requestId, userId, emit } = startTurn();
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, { kind: 'reasoning_partial', model_step_id: 1, partial_summary: 'Step 1 thought' });
            emit(2, { kind: 'partial', model_step_id: 1, partial_summary: 'Step 1 text' });

            // Simulate dropped seq 3 (partial_committed), then seq 4 partial with same model_step_id.
            emit(4, { kind: 'partial', model_step_id: 1, partial_summary: 'Stale suffix' });
            expect(result.current.partial).toBe('');
            expect(result.current.reasoningPartial).toBe('');
            expect(result.current.draftState).toEqual({ kind: 'resyncing', minStepId: 1 });
            expect(snapshotResolvers.length).toBeGreaterThanOrEqual(1);

            // Subsequent same-step or step-less deltas must stay suppressed while resyncing.
            emit(5, { kind: 'reasoning_partial', partial_summary: 'Must not appear' });
            emit(6, { kind: 'partial', model_step_id: 1, partial_summary: 'Also blocked' });
            expect(result.current.partial).toBe('');
            expect(result.current.reasoningPartial).toBe('');
            expect(result.current.draftState).toEqual({ kind: 'resyncing', minStepId: 1 });

            // Authoritative advancing snapshot exits resyncing.
            await resolveNextSnapshot({
                seq: 1,
                active: true,
                requestId,
                messages: [
                    { id: userId, role: 'user', text: 'Diagnose issue' },
                    { id: 'a1', role: 'assistant', text: 'Step 1 text', reasoning: 'Step 1 thought' },
                ],
            });
            expect(result.current.draftState).toEqual({ kind: 'idle' });
            expect(result.current.partial).toBe('');
            expect(result.current.reasoningPartial).toBe('');
        } finally {
            unmount();
        }
    });

    it('clears old draft and displays only the newer step when a seq gap follows a lost partial_discarded', async () => {
        const { result, unmount, snapshotResolvers, startTurn } = setupDraftTest('desk-draft-t11-discard');
        try {
            const { emit } = startTurn();
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, { kind: 'reasoning_partial', model_step_id: 1, partial_summary: 'Old thought' });
            emit(2, { kind: 'partial', model_step_id: 1, partial_summary: 'Old text' });

            // Dropped seq 3 (partial_discarded for step 1), jumped directly to step 2 partial.
            emit(4, { kind: 'partial', model_step_id: 2, partial_summary: 'New step answer' });
            expect(result.current.partial).toBe('New step answer');
            expect(result.current.reasoningPartial).toBe('');
            expect(result.current.draftState).toEqual({ kind: 'streaming', stepId: 2 });
            expect(snapshotResolvers.length).toBeGreaterThanOrEqual(1);
        } finally {
            unmount();
        }
    });

    it('allows terminal retracted frames to bypass seq gap and resyncing guards', async () => {
        const { result, unmount, startTurn } = setupDraftTest('desk-draft-t11-retracted');
        try {
            const { emit } = startTurn();
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, { kind: 'reasoning_partial', model_step_id: 1, partial_summary: 'Secret draft' });
            emit(2, { kind: 'partial', model_step_id: 1, partial_summary: 'Partial answer' });

            // Force resyncing via seq gap first.
            emit(4, { kind: 'partial', model_step_id: 1, partial_summary: 'Blocked' });
            expect(result.current.draftState).toEqual({ kind: 'resyncing', minStepId: 1 });

            // Terminal retracted with another seq gap must bypass both guards.
            emit(7, { kind: 'retracted', error: { message: 'Turn retracted.' } });
            expect(result.current.partial).toBe('');
            expect(result.current.reasoningPartial).toBe('');
            expect(result.current.draftState).toEqual({ kind: 'idle' });
            expect(result.current.status).toBe('error');
            expect(result.current.turnRunning).toBe(false);
            expect(result.current.error).toBe('Turn retracted.');
        } finally {
            unmount();
        }
    });

    it('clears text and reasoning drafts when polling observes an inactive snapshot after a lost retracted frame', async () => {
        vi.useFakeTimers();
        const { result, unmount, startTurn, resolveSnapshots } = setupDraftTest('desk-draft-t11-lost-retracted');
        try {
            const { userId, emit } = startTurn();
            emit(0, { kind: 'status', status: 'accepted' });
            emit(1, { kind: 'reasoning_partial', model_step_id: 1, partial_summary: 'Lingering thought' });
            emit(2, { kind: 'partial', model_step_id: 1, partial_summary: 'Lingering text' });
            expect(result.current.reasoningPartial).toBe('Lingering thought');
            expect(result.current.partial).toBe('Lingering text');

            // No terminal retracted event arrives; polling resolves an inactive snapshot matching the request.
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            await resolveSnapshots({
                seq: 2,
                active: false,
                requestId: null,
                messages: [{ id: userId, role: 'user', text: 'Diagnose issue' }],
            });
            expect(result.current.partial).toBe('');
            expect(result.current.reasoningPartial).toBe('');
            expect(result.current.draftState).toEqual({ kind: 'idle' });
            expect(result.current.turnRunning).toBe(false);
        } finally {
            unmount();
            vi.useRealTimers();
        }
    });
});

describe('safety retraction and pending safety review', () => {
    const baseDigests = (messagesDigest = 'msg-v1') => ({
        messages: messagesDigest,
        commandTasks: 'cmd-v1',
        permissionRequests: 'perm-v1',
        capabilityGrants: 'grant-v1',
        skillProposals: 'skill-v1',
    });

    function setupSafetyTest(deskId: string) {
        localStorage.setItem(`ai-agent-conversation:${deskId}`, `conv-${deskId}`);
        let subscriber: SignalingSubscriber | null = null;
        const snapshotRequests: Array<{ url: string; resolve: (value: unknown) => void; reject: (reason?: unknown) => void }> = [];
        const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
        vi.stubGlobal('fetch', vi.fn((url: string) => {
            if (url.includes('/requests?')) {
                return Promise.resolve({ ok: true, json: async () => ({ success: true, data: { sessionId: 's1', items: [] } }) });
            }
            return new Promise((resolve, reject) => {
                snapshotRequests.push({ url, resolve, reject });
            });
        }));
        const rendered = renderHook(() => useAiAgentChat({
            deskId,
            subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; },
            sendMessage,
        }));
        const emitFrame = (signaling_type: number, request_id: string, signaling_data: Record<string, unknown>) =>
            act(() => subscriber?.({ request_id, signaling_type, signaling_data }));
        const resolveRequest = async (index: number, body: Record<string, unknown>) => {
            const req = snapshotRequests[index];
            expect(req).toBeDefined();
            await act(async () => {
                req.resolve({ ok: true, json: async () => ({ success: true, data: { ...snapshotFields, sessionId: 's1', ...body } }) });
            });
        };
        const resolveLatest = async (body: Record<string, unknown>) => {
            const req = snapshotRequests.at(-1);
            expect(req).toBeDefined();
            await act(async () => {
                req!.resolve({ ok: true, json: async () => ({ success: true, data: { ...snapshotFields, sessionId: 's1', ...body } }) });
            });
        };
        const cleanup = () => {
            rendered.unmount();
            localStorage.removeItem(`ai-agent-conversation:${deskId}`);
        };
        return { ...rendered, snapshotRequests, sendMessage, emitFrame, resolveRequest, resolveLatest, cleanup };
    }

    it('short-circuits MessageRetracted on a settled request with seq 0, clears the message without touching active drafts, and blocks in-flight stale snapshots', async () => {
        const chat = setupSafetyTest('safety-short-circuit');
        try {
            const citation = { answer_message_id: 'old-msg', answer_revision: 1, source_id: 'src-1', source_revision: 1 };
            await chat.resolveLatest({
                seq: 1,
                active: false,
                requestId: 'old-req',
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['old-msg'],
                safetyRetractionRevision: 0,
                sectionDigests: baseDigests('msg-v1'),
                messages: [{
                    id: 'old-msg',
                    role: 'assistant',
                    text: 'Unsafe original text',
                    reasoning: 'Unsafe reasoning',
                    citations: [citation],
                    citationsIncomplete: true,
                }],
            });
            expect(chat.result.current.pendingSafetyReview).toBe(true);
            expect(chat.result.current.messages[0]?.text).toBe('Unsafe original text');

            // Start a newer turn and stream a draft on model_step_id 2.
            act(() => { expect(chat.result.current.start('Follow-up question')).toBe(true); });
            const newReq = chat.sendMessage.mock.calls.at(-1)![3]!;
            const newUserId = (chat.sendMessage.mock.calls.at(-1)![1] as { client_message_id: string }).client_message_id;
            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_UPDATED, newReq, { request_id: newReq, seq: 0, kind: 'status', status: 'accepted' });
            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, newReq, { request_id: newReq, seq: 1, kind: 'reasoning_partial', model_step_id: 2, partial_summary: 'New thought' });
            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, newReq, { request_id: newReq, seq: 2, kind: 'partial', model_step_id: 2, partial_summary: 'New draft' });
            expect(chat.result.current.partial).toBe('New draft');
            expect(chat.result.current.reasoningPartial).toBe('New thought');
            expect(chat.result.current.draftState).toEqual({ kind: 'streaming', stepId: 2 });

            // Queue a slow snapshot issued before retraction.
            const staleIndex = chat.snapshotRequests.length;
            act(() => { chat.result.current.refreshSnapshot(); });
            expect(chat.snapshotRequests[staleIndex]).toBeDefined();

            // Deliver MessageRetracted for the already-settled request with seq 0.
            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, 'old-req', {
                request_id: 'old-req',
                seq: 0,
                kind: 'message_retracted',
                main_request_session_id: 's1',
                message_id: 'old-msg',
            });

            // Message content cleared in place; active turn draft untouched.
            expect(chat.result.current.messages.find(m => m.id === 'old-msg')).toMatchObject({
                id: 'old-msg',
                text: '',
                reasoning: null,
                citations: undefined,
                citationsIncomplete: undefined,
            });
            expect(chat.result.current.partial).toBe('New draft');
            expect(chat.result.current.reasoningPartial).toBe('New thought');
            expect(chat.result.current.draftState).toEqual({ kind: 'streaming', stepId: 2 });

            // Forced full snapshot refresh must omit known_sections.
            const recoveryIndex = chat.snapshotRequests.length - 1;
            expect(recoveryIndex).toBeGreaterThan(staleIndex);
            expect(chat.snapshotRequests[recoveryIndex].url).not.toContain('known_sections=');

            // Late pre-retraction snapshot must be rejected by snapshotAcceptanceFloor.
            await chat.resolveRequest(staleIndex, {
                seq: 2,
                active: true,
                requestId: newReq,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['old-msg'],
                safetyRetractionRevision: 0,
                messages: [
                    { id: 'old-msg', role: 'assistant', text: 'Unsafe original text', reasoning: 'Unsafe reasoning', citations: [citation] },
                    { id: newUserId, role: 'user', text: 'Follow-up question' },
                ],
            });
            expect(chat.result.current.messages.find(m => m.id === 'old-msg')?.text).toBe('');

            // Authoritative post-retraction snapshot updates placeholder without triggering resyncing or clearing active draft.
            await chat.resolveRequest(recoveryIndex, {
                seq: 2,
                active: true,
                requestId: newReq,
                pendingSafetyReview: false,
                pendingSafetyMessageIds: [],
                safetyRetractionRevision: 1,
                sectionDigests: baseDigests('msg-v2'),
                messages: [
                    { id: 'old-msg', role: 'assistant', text: 'Retracted placeholder', reasoning: null },
                    { id: newUserId, role: 'user', text: 'Follow-up question' },
                ],
            });
            expect(chat.result.current.pendingSafetyReview).toBe(false);
            expect(chat.result.current.messages.find(m => m.id === 'old-msg')).toMatchObject({
                text: 'Retracted placeholder',
                reasoning: null,
                citations: undefined,
            });
            expect(chat.result.current.partial).toBe('New draft');
            expect(chat.result.current.reasoningPartial).toBe('New thought');
            expect(chat.result.current.draftState).toEqual({ kind: 'streaming', stepId: 2 });
        } finally {
            chat.cleanup();
        }
    });

    it('drops in-flight loadOlderMessages on MessageRetracted and safetyRetractionRevision bumps, and refetches when a page returns a higher revision', async () => {
        const chat = setupSafetyTest('safety-older-watermark');
        try {
            await chat.resolveLatest({
                seq: 1,
                active: false,
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-1', limit: 100 },
                messages: [{ id: 'tail-1', role: 'assistant', text: 'Tail message' }],
            });

            // (a) MessageRetracted invalidates in-flight older page load.
            let olderPromise!: Promise<boolean>;
            const olderIndexA = chat.snapshotRequests.length;
            act(() => { olderPromise = chat.result.current.loadOlderMessages(); });
            expect(chat.snapshotRequests[olderIndexA].url).toContain('message_before=cursor-1');
            expect(chat.result.current.loadingOlderMessages).toBe(true);

            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, 'old-req', {
                request_id: 'old-req',
                seq: 0,
                kind: 'message_retracted',
                main_request_session_id: 's1',
                message_id: 'older-secret',
            });
            expect(chat.result.current.loadingOlderMessages).toBe(false);

            await chat.resolveRequest(olderIndexA, {
                seq: 1,
                active: false,
                safetyRetractionRevision: 0,
                messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 },
                messages: [{ id: 'older-secret', role: 'assistant', text: 'Stale unsafe page' }],
            });
            expect(await olderPromise).toBe(false);
            expect(chat.result.current.messages.some(m => m.id === 'older-secret')).toBe(false);

            // Resolve retraction refresh with rev 1.
            await chat.resolveLatest({
                seq: 1,
                active: false,
                safetyRetractionRevision: 1,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-1', limit: 100 },
                messages: [{ id: 'tail-1', role: 'assistant', text: 'Tail message' }],
            });

            // (b) Newer snapshot rev 2 invalidates in-flight older page returning rev 1.
            const olderIndexB = chat.snapshotRequests.length;
            act(() => { olderPromise = chat.result.current.loadOlderMessages(); });
            const newerIndexB = chat.snapshotRequests.length;
            act(() => { chat.result.current.refreshSnapshot(); });
            await chat.resolveRequest(newerIndexB, {
                seq: 1,
                active: false,
                safetyRetractionRevision: 2,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-1', limit: 100 },
                messages: [{ id: 'tail-1', role: 'assistant', text: 'Tail message rev 2' }],
            });
            await chat.resolveRequest(olderIndexB, {
                seq: 1,
                active: false,
                safetyRetractionRevision: 1,
                messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 },
                messages: [{ id: 'older-rev1', role: 'assistant', text: 'Outdated rev 1 page' }],
            });
            expect(await olderPromise).toBe(false);
            expect(chat.result.current.messages.some(m => m.id === 'older-rev1')).toBe(false);
            expect(chat.result.current.loadingOlderMessages).toBe(false);

            // (c) Older page returning a higher safetyRetractionRevision (3 > 2) triggers invalidation and refetch instead of merging.
            const olderIndexC = chat.snapshotRequests.length;
            act(() => { olderPromise = chat.result.current.loadOlderMessages(); });
            await chat.resolveRequest(olderIndexC, {
                seq: 1,
                active: false,
                safetyRetractionRevision: 3,
                messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 },
                messages: [{ id: 'older-rev3', role: 'assistant', text: 'Should trigger refetch' }],
            });
            expect(await olderPromise).toBe(false);
            expect(chat.result.current.messages.some(m => m.id === 'older-rev3')).toBe(false);
            const refetchIndex = chat.snapshotRequests.length - 1;
            expect(refetchIndex).toBeGreaterThan(olderIndexC);
            expect(chat.snapshotRequests[refetchIndex].url).not.toContain('known_sections=');
            expect(chat.snapshotRequests[refetchIndex].url).not.toContain('message_before=');
        } finally {
            chat.cleanup();
        }
    });

    it('accepts same-seq safety metadata updates and citation unlocks without clearing drafts on metadata-only changes, and rejects lower safetyRetractionRevision', async () => {
        const chat = setupSafetyTest('safety-same-seq');
        try {
            const unlockedCitation = { answer_message_id: 'm1', answer_revision: 1, source_id: 'src-9', source_revision: 1 };
            await chat.resolveLatest({
                seq: 3,
                active: false,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['m1'],
                safetyRetractionRevision: 1,
                sectionDigests: baseDigests('msg-v1'),
                messages: [{ id: 'm1', role: 'assistant', text: 'Reviewed answer' }],
            });
            expect(chat.result.current.pendingSafetyReview).toBe(true);
            expect(chat.result.current.messages[0]?.citations).toBeUndefined();

            // Put an active turn in awaiting_snapshot to verify metadata-only updates do not clear the draft.
            act(() => { expect(chat.result.current.start('Next step')).toBe(true); });
            const reqId = chat.sendMessage.mock.calls.at(-1)![3]!;
            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_UPDATED, reqId, { request_id: reqId, seq: 0, kind: 'status', status: 'accepted' });
            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, reqId, { request_id: reqId, seq: 1, kind: 'partial', model_step_id: 1, partial_summary: 'Pending commit' });
            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, reqId, { request_id: reqId, seq: 2, kind: 'partial_committed', model_step_id: 1 });
            expect(chat.result.current.draftState.kind).toBe('awaiting_snapshot');

            // Metadata-only same-seq snapshot with omitted unchanged sections keeps the draft intact.
            const metaIndex = chat.snapshotRequests.length;
            act(() => { chat.result.current.refreshSnapshot(); });
            await chat.resolveRequest(metaIndex, {
                seq: 3,
                active: true,
                requestId: reqId,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['m1', 'm2'],
                safetyRetractionRevision: 1,
                sectionDigests: baseDigests('msg-v1'),
                omittedSections: ['messages', 'commandTasks', 'permissionRequests', 'capabilityGrants', 'skillProposals'],
            });
            expect(chat.result.current.partial).toBe('Pending commit');
            expect(chat.result.current.draftState.kind).toBe('awaiting_snapshot');

            // Same-seq snapshot flipping pendingSafetyReview to false and unlocking citations updates messages.
            const unlockIndex = chat.snapshotRequests.length;
            act(() => { chat.result.current.refreshSnapshot(); });
            await chat.resolveRequest(unlockIndex, {
                seq: 3,
                active: true,
                requestId: reqId,
                pendingSafetyReview: false,
                pendingSafetyMessageIds: [],
                safetyRetractionRevision: 1,
                sectionDigests: baseDigests('msg-v2'),
                messages: [{
                    id: 'm1',
                    role: 'assistant',
                    text: 'Reviewed answer',
                    citations: [unlockedCitation],
                    citationsIncomplete: false,
                }],
            });
            expect(chat.result.current.pendingSafetyReview).toBe(false);
            expect(chat.result.current.messages[0]?.citations).toEqual([unlockedCitation]);
            expect(chat.result.current.messages[0]?.citationsIncomplete).toBe(false);

            // A snapshot with a lower safetyRetractionRevision must be ignored even if seq is higher.
            const staleRevIndex = chat.snapshotRequests.length;
            act(() => { chat.result.current.refreshSnapshot(); });
            await chat.resolveRequest(staleRevIndex, {
                seq: 4,
                active: false,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['m1'],
                safetyRetractionRevision: 0,
                sectionDigests: baseDigests('msg-old'),
                messages: [{ id: 'm1', role: 'assistant', text: 'Reverted old text' }],
            });
            expect(chat.result.current.pendingSafetyReview).toBe(false);
            expect(chat.result.current.messages[0]?.text).toBe('Reviewed answer');
            expect(chat.result.current.messages[0]?.citations).toEqual([unlockedCitation]);
        } finally {
            chat.cleanup();
        }
    });

    it('refreshes disappeared off-page pendingSafetyMessageIds via message_around without overwriting pagination cursors, and falls back to tail refetch when missing', async () => {
        const chat = setupSafetyTest('safety-message-around');
        try {
            await chat.resolveLatest({
                seq: 1,
                active: false,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['old-1', 'old-2'],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-tail', limit: 100 },
                messages: [{ id: 'tail-1', role: 'assistant', text: 'Tail message' }],
            });

            // Expand history so old-1 lives in an older page with cursor-page-2.
            const olderIndex = chat.snapshotRequests.length;
            let olderPromise!: Promise<boolean>;
            act(() => { olderPromise = chat.result.current.loadOlderMessages(); });
            await chat.resolveRequest(olderIndex, {
                seq: 1,
                active: false,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['old-1', 'old-2'],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-page-2', limit: 100 },
                messages: [{ id: 'old-1', role: 'assistant', text: 'Old pending text', reasoning: 'Old reasoning' }],
            });
            expect(await olderPromise).toBe(true);
            expect(chat.result.current.hasMoreMessages).toBe(true);

            // Tail poll clears old-1 from pendingSafetyMessageIds while old-1 is not in the tail page.
            const pollIndex = chat.snapshotRequests.length;
            act(() => { chat.result.current.refreshSnapshot(); });
            await chat.resolveRequest(pollIndex, {
                seq: 1,
                active: false,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['old-2'],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-tail', limit: 100 },
                messages: [{ id: 'tail-1', role: 'assistant', text: 'Tail message' }],
            });

            const aroundIndex = chat.snapshotRequests.length - 1;
            expect(aroundIndex).toBeGreaterThan(pollIndex);
            expect(chat.snapshotRequests[aroundIndex].url).toContain('message_around=old-1');
            expect(chat.snapshotRequests[aroundIndex].url).toContain('message_limit=100');
            expect(chat.snapshotRequests[aroundIndex].url).not.toContain('known_sections=');

            const unlockedCitation = { answer_message_id: 'old-1', answer_revision: 1, source_id: 'src-old', source_revision: 1 };
            await chat.resolveRequest(aroundIndex, {
                seq: 1,
                active: false,
                safetyRetractionRevision: 0,
                // Deliberately return a different page cursor to prove it is ignored.
                messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 },
                messages: [{
                    id: 'old-1',
                    role: 'assistant',
                    text: 'Old updated text',
                    reasoning: null,
                    citations: [unlockedCitation],
                    citationsIncomplete: false,
                }],
            });

            await waitFor(() => expect(chat.result.current.messages.find(m => m.id === 'old-1')?.text).toBe('Old updated text'));
            expect(chat.result.current.messages.find(m => m.id === 'old-1')).toMatchObject({
                text: 'Old updated text',
                reasoning: null,
                citations: [unlockedCitation],
                citationsIncomplete: false,
            });
            expect(chat.result.current.messages.find(m => m.id === 'tail-1')?.text).toBe('Tail message');
            expect(chat.result.current.hasMoreMessages).toBe(true);

            // Next older load must still use cursor-page-2 preserved from the expanded window.
            const nextOlderIndex = chat.snapshotRequests.length;
            act(() => { olderPromise = chat.result.current.loadOlderMessages(); });
            expect(chat.snapshotRequests[nextOlderIndex].url).toContain('message_before=cursor-page-2');
            await chat.resolveRequest(nextOlderIndex, {
                seq: 1,
                active: false,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['old-2'],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 },
                messages: [{ id: 'old-2', role: 'assistant', text: 'Earlier pending message' }],
            });
            expect(await olderPromise).toBe(true);

            // When old-2 disappears and message_around omits it, fall back to collapsed tail refetch.
            const pollIndex2 = chat.snapshotRequests.length;
            act(() => { chat.result.current.refreshSnapshot(); });
            await chat.resolveRequest(pollIndex2, {
                seq: 1,
                active: false,
                pendingSafetyReview: false,
                pendingSafetyMessageIds: [],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-tail', limit: 100 },
                messages: [{ id: 'tail-1', role: 'assistant', text: 'Tail message' }],
            });
            const missingAroundIndex = chat.snapshotRequests.length - 1;
            expect(chat.snapshotRequests[missingAroundIndex].url).toContain('message_around=old-2');
            await chat.resolveRequest(missingAroundIndex, {
                seq: 1,
                active: false,
                safetyRetractionRevision: 0,
                messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 },
                messages: [{ id: 'unrelated', role: 'assistant', text: 'Target gone' }],
            });
            await waitFor(() => expect(chat.snapshotRequests.length).toBeGreaterThan(missingAroundIndex + 1));
            const fallbackIndex = chat.snapshotRequests.length - 1;
            expect(chat.snapshotRequests[fallbackIndex].url).not.toContain('message_around=');
            expect(chat.snapshotRequests[fallbackIndex].url).not.toContain('known_sections=');
            await chat.resolveRequest(fallbackIndex, {
                seq: 1,
                active: false,
                pendingSafetyReview: false,
                pendingSafetyMessageIds: [],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-tail', limit: 100 },
                messages: [{ id: 'tail-1', role: 'assistant', text: 'Tail message' }],
            });
            expect(chat.result.current.hasMoreMessages).toBe(true);
            expect(chat.result.current.messages.map(m => m.id)).toEqual(['tail-1']);
        } finally {
            chat.cleanup();
        }
    });

    it('converges retraction and pendingSafetyReview=false via 2s polling when inactive with no WS push', async () => {
        vi.useFakeTimers();
        const chat = setupSafetyTest('safety-poll-converge');
        try {
            await chat.resolveLatest({
                seq: 1,
                active: false,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['m1'],
                safetyRetractionRevision: 0,
                messages: [{
                    id: 'm1',
                    role: 'assistant',
                    text: 'Pending review text',
                    reasoning: 'Pending reasoning',
                    citations: [{ answer_message_id: 'm1', answer_revision: 1, source_id: 's1', source_revision: 1 }],
                }],
            });
            expect(chat.result.current.turnRunning).toBe(false);
            expect(chat.result.current.pendingSafetyReview).toBe(true);
            expect(chat.result.current.messages[0]?.text).toBe('Pending review text');

            const initialCount = chat.snapshotRequests.length;
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(chat.snapshotRequests.length).toBe(initialCount + 1);

            await chat.resolveLatest({
                seq: 1,
                active: false,
                pendingSafetyReview: false,
                pendingSafetyMessageIds: [],
                safetyRetractionRevision: 1,
                messages: [{
                    id: 'm1',
                    role: 'assistant',
                    text: 'Retracted placeholder',
                    reasoning: null,
                }],
            });
            expect(chat.result.current.pendingSafetyReview).toBe(false);
            expect(chat.result.current.messages[0]).toMatchObject({
                id: 'm1',
                text: 'Retracted placeholder',
                reasoning: null,
                citations: undefined,
            });
        } finally {
            chat.cleanup();
            vi.useRealTimers();
        }
    });

    it('ignores stale or sessionless message_retracted frames while a newly switched conversation initial snapshot is in flight', async () => {
        const chat = setupSafetyTest('safety-switch-in-flight');
        try {
            await chat.resolveLatest({
                seq: 1,
                active: false,
                messages: [{ id: 'old-msg', role: 'assistant', text: 'Old conversation message' }],
            });
            expect(chat.result.current.messages[0]?.text).toBe('Old conversation message');

            act(() => { chat.result.current.selectConversation('conv-new'); });
            const newInitIndex = chat.snapshotRequests.length - 1;
            expect(chat.snapshotRequests[newInitIndex].url).toContain('conversation=conv-new');
            const requestsBeforeEvents = chat.snapshotRequests.length;

            // Old session retraction and missing-session retraction arrive before conv-new finishes loading.
            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, 'old-req', {
                request_id: 'old-req',
                seq: 0,
                kind: 'message_retracted',
                main_request_session_id: 's1',
                message_id: 'old-msg',
            });
            chat.emitFrame(SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, 'missing-req', {
                request_id: 'missing-req',
                seq: 0,
                kind: 'message_retracted',
                message_id: 'old-msg',
            });
            expect(chat.snapshotRequests.length).toBe(requestsBeforeEvents);

            await act(async () => {
                chat.snapshotRequests[newInitIndex].resolve({
                    ok: true,
                    json: async () => ({
                        success: true,
                        data: {
                            ...snapshotFields,
                            sessionId: 's-new',
                            seq: 1,
                            active: false,
                            messages: [{ id: 'new-msg', role: 'assistant', text: 'New conversation message' }],
                        },
                    }),
                });
            });
            expect(chat.result.current.sessionId).toBe('s-new');
            expect(chat.result.current.messages).toMatchObject([
                { id: 'new-msg', text: 'New conversation message' },
            ]);
        } finally {
            chat.cleanup();
        }
    });

    it('keeps the expanded history window when active session seq advances before message_around resolves', async () => {
        const chat = setupSafetyTest('safety-around-seq-advance');
        try {
            await chat.resolveLatest({
                seq: 1,
                active: true,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['old-1'],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-tail', limit: 100 },
                messages: [{ id: 'tail-1', role: 'assistant', text: 'Tail message' }],
            });

            // Expand history so old-1 lives in an older page with cursor-page-2.
            const olderIndex = chat.snapshotRequests.length;
            let olderPromise!: Promise<boolean>;
            act(() => { olderPromise = chat.result.current.loadOlderMessages(); });
            await chat.resolveRequest(olderIndex, {
                seq: 1,
                active: true,
                pendingSafetyReview: true,
                pendingSafetyMessageIds: ['old-1'],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-page-2', limit: 100 },
                messages: [{ id: 'old-1', role: 'assistant', text: 'Old pending text', reasoning: 'Old reasoning' }],
            });
            expect(await olderPromise).toBe(true);

            // Tail poll at seq 2 clears old-1 and starts message_around (expectedMinSeq = 2).
            const pollIndex = chat.snapshotRequests.length;
            act(() => { chat.result.current.refreshSnapshot(); });
            await chat.resolveRequest(pollIndex, {
                seq: 2,
                active: true,
                pendingSafetyReview: false,
                pendingSafetyMessageIds: [],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-tail', limit: 100 },
                messages: [{ id: 'tail-1', role: 'assistant', text: 'Tail message' }],
            });
            const aroundIndex = chat.snapshotRequests.length - 1;
            expect(chat.snapshotRequests[aroundIndex].url).toContain('message_around=old-1');

            // Active session advances seq to 5 before message_around responds.
            const advanceIndex = chat.snapshotRequests.length;
            act(() => { chat.result.current.refreshSnapshot(); });
            await chat.resolveRequest(advanceIndex, {
                seq: 5,
                active: true,
                pendingSafetyReview: false,
                pendingSafetyMessageIds: [],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: true, nextBeforeMessageId: 'cursor-tail', limit: 100 },
                messages: [
                    { id: 'tail-1', role: 'assistant', text: 'Tail message' },
                    { id: 'tail-2', role: 'assistant', text: 'Newer tail message' },
                ],
            });
            const requestsBeforeAroundResolve = chat.snapshotRequests.length;

            // message_around resolves at seq 2 (< currentWatermark.seq 5, >= expectedMinSeq 2).
            const unlockedCitation = { answer_message_id: 'old-1', answer_revision: 1, source_id: 'src-old', source_revision: 1 };
            await chat.resolveRequest(aroundIndex, {
                seq: 2,
                active: true,
                safetyRetractionRevision: 0,
                messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 },
                messages: [{
                    id: 'old-1',
                    role: 'assistant',
                    text: 'Old updated text',
                    reasoning: null,
                    citations: [unlockedCitation],
                    citationsIncomplete: false,
                }],
            });

            await waitFor(() => expect(chat.result.current.messages.find(m => m.id === 'old-1')?.text).toBe('Old updated text'));
            expect(chat.snapshotRequests.length).toBe(requestsBeforeAroundResolve);
            expect(chat.result.current.messages.find(m => m.id === 'old-1')).toMatchObject({
                text: 'Old updated text',
                reasoning: null,
                citations: [unlockedCitation],
                citationsIncomplete: false,
            });
            expect(chat.result.current.messages.find(m => m.id === 'tail-2')?.text).toBe('Newer tail message');

            // Expanded cursor must still be cursor-page-2 (not collapsed to cursor-tail).
            const nextOlderIndex = chat.snapshotRequests.length;
            act(() => { olderPromise = chat.result.current.loadOlderMessages(); });
            expect(chat.snapshotRequests[nextOlderIndex].url).toContain('message_before=cursor-page-2');
            await chat.resolveRequest(nextOlderIndex, {
                seq: 5,
                active: true,
                pendingSafetyReview: false,
                pendingSafetyMessageIds: [],
                safetyRetractionRevision: 0,
                messagePage: { hasMore: false, nextBeforeMessageId: null, limit: 100 },
                messages: [{ id: 'old-0', role: 'assistant', text: 'Earliest message' }],
            });
            expect(await olderPromise).toBe(true);
        } finally {
            chat.cleanup();
        }
    });
});

