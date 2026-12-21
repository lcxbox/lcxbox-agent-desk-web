import { act, fireEvent, render, renderHook, waitFor } from '@testing-library/react';
import { createElement } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { writeAgentDraft } from './agent-draft';
import { AgentFailedRequests } from './agent-failed-requests';

import { SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED, SIGNALING_TYPE_CODE_AI_AGENT_UPDATED } from './constants';
import type { SignalingSubscriber } from './use-desk-signaling';
import { useAiAgentChat } from './use-ai-agent-chat';
import { deskErrorCodeEnum } from '@/services/types';
import { fullSnapshotSections } from '@/test-utils/agent-snapshot';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

const notify = vi.hoisted(() => vi.fn());
vi.mock('@/hooks/use-toast', () => ({ useToast: () => ({ toast: notify }) }));

type Receipt = {
    requestId: string; clientMessageId: string; state: 'queued' | 'activated' | 'cancelled' | 'failed';
    canSteer?: boolean; inputRevision?: number; steerTarget?: object; steeringHeadId?: string;
    acceptedAtMs: number; question?: string | null; failure?: string | null; errorCode?: number;
};
type Snapshot = Record<string, unknown> & { seq: number; messages: unknown[]; mainRequests: Receipt[] };

const subagents = { subagents: [], parent_session_id: null, subagent_id: null };

/** A server whose snapshot and queue list reads can be held to model in-flight responses. */
async function setup(initial: Partial<Snapshot> = {}, options: { queueOnly?: boolean; offline?: boolean; exact?: Receipt[] } = {}) {
    const server = {
        snapshot: { ...fullSnapshotSections(), controlRevision: 1, inputRevision: 1, mainStopped: false, subagents, sessionId: 'root',
            seq: 1, active: false, messages: [], mainRequests: [], ...initial } as Snapshot,
        /** List reads mirror the snapshot receipts unless set. */
        list: null as Receipt[] | null,
        promote: undefined as undefined | ((id: string) => Promise<unknown>),
        exact: options.exact,
        offline: options.offline ?? false,
        holdSnapshots: false,
        holdLists: false,
    };
    const held: Array<() => void> = [];
    const hold = () => new Promise<void>(resolve => held.push(resolve));
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
        if (url.endsWith('/requests/steer')) {
            const data = await server.promote?.(JSON.parse(String(init?.body)).requestId);
            return { ok: true, json: async () => ({ success: !!data, data }) };
        }
        if (url.endsWith('/requests/cancel')) {
            const { requestId } = JSON.parse(String(init?.body)) as { requestId: string };
            server.snapshot.mainRequests = server.snapshot.mainRequests.filter(item => item.requestId !== requestId);
            if (server.list) server.list = server.list.filter(item => item.requestId !== requestId);
            return { ok: true, json: async () => ({ success: true, data: true }) };
        }
        if (url.includes('/requests?')) {
            const exact = /[?&](request|clientMessageId)=/.test(url);
            if (exact && server.offline) throw new Error('offline');
            const items = structuredClone((exact ? server.exact : undefined) ?? server.list ?? server.snapshot.mainRequests);
            if (server.holdLists) await hold();
            return { ok: true, json: async () => ({ success: true, data: { sessionId: 'root', items } }) };
        }
        // A response reflects the server at the moment it was requested.
        const data = structuredClone(server.snapshot);
        if (server.holdSnapshots) await hold();
        return { ok: true, json: async () => ({ success: true, data }) };
    });
    vi.stubGlobal('fetch', fetchMock);
    let subscriber: SignalingSubscriber | null = null;
    const sendMessage = vi.fn((_type: number, _payload: unknown, _to?: string, id?: string) => id!);
    const hook = renderHook(() => useAiAgentChat({ deskId: options.queueOnly ? '' : 'queue-view',
        initialConversationId: 'conversation', queueOnly: options.queueOnly,
        subscribe: handler => { subscriber = handler; return () => { subscriber = null; }; }, sendMessage }));
    const settle = () => act(async () => { for (let i = 0; i < 5; i += 1) await new Promise(resolve => setTimeout(resolve, 0)); });
    if (!options.queueOnly) await waitFor(() => expect(hook.result.current.sessionId).toBe('root'));
    const input = (index: number) => ({
        id: (sendMessage.mock.calls[index][1] as { client_message_id: string }).client_message_id,
        stream: sendMessage.mock.calls[index][3]!,
    });
    const deliver = async (stream: string, event: Record<string, unknown>) => {
        await act(async () => subscriber?.({ request_id: stream, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
            signaling_data: { request_id: stream, ...event } }));
        await settle();
    };
    const progress = async (stream: string, event: Record<string, unknown>) => {
        await act(async () => subscriber?.({ request_id: 'notification-' + event.seq, signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
            signaling_data: { request_id: stream, ...event } }));
        await settle();
    };
    const queued = (index: number, requestId: string, waiting?: boolean) => deliver(input(index).stream, {
        seq: 1, kind: 'status', status: 'queued', main_request_id: requestId, main_request_session_id: 'root',
        ...(waiting === undefined ? {} : { main_request_waiting: waiting }) });
    const refresh = async () => {
        server.snapshot = { ...server.snapshot, seq: server.snapshot.seq + 1 };
        act(() => hook.result.current.refreshSnapshot());
        await settle();
    };
    const release = async () => {
        server.holdSnapshots = false;
        server.holdLists = false;
        held.splice(0).forEach(resolve => resolve());
        await settle();
    };
    const send = (question: string) => act(() => { expect(hook.result.current.start(question)).toBe(true); });
    const view = () => ({
        messages: hook.result.current.messages.filter(message => message.role === 'user').map(message => message.text),
        queued: hook.result.current.queuedMessages.map(item => `${item.text}:${item.state ?? 'sending'}`),
    });
    return { ...hook, server, fetchMock, sendMessage, input, deliver, progress, queued, refresh, release, send, settle, view };
}

const receipt = (requestId: string, clientMessageId: string, state: Receipt['state'], acceptedAtMs: number, question?: string): Receipt =>
    ({ requestId, clientMessageId, state, acceptedAtMs, ...(question === undefined ? {} : { question }) });

afterEach(() => { vi.unstubAllGlobals(); sessionStorage.clear(); notify.mockClear(); vi.useRealTimers(); });

describe('agent queued messages', () => {
    it('keeps an idle send at the end of the conversation until it is saved', async () => {
        const chat = await setup({ messages: [{ id: 'earlier', role: 'user', text: 'Earlier' }] });
        try {
            chat.send('Check the disk');
            const { id } = chat.input(0);
            expect(chat.view()).toEqual({ messages: ['Earlier', 'Check the disk'], queued: [] });
            chat.server.snapshot.mainRequests = [receipt('r1', id, 'queued', 1, 'Check the disk')];
            await chat.queued(0, 'r1', false);
            expect(chat.view()).toEqual({ messages: ['Earlier', 'Check the disk'], queued: [] });
            chat.server.snapshot.mainRequests = [receipt('r1', id, 'activated', 1, 'Check the disk')];
            await chat.refresh();
            expect(chat.view()).toEqual({ messages: ['Earlier', 'Check the disk'], queued: [] });
            chat.server.snapshot = { ...chat.server.snapshot, active: true, requestId: 'r1', mainRequests: [],
                messages: [...chat.server.snapshot.messages, { id, role: 'user', text: 'Check the disk' }] };
            await chat.refresh();
            expect(chat.view()).toEqual({ messages: ['Earlier', 'Check the disk'], queued: [] });
            expect(chat.result.current.messages.filter(message => message.id === id)).toHaveLength(1);
        } finally { chat.unmount(); }
    });

    it.each([
        ['an earlier queued request', { mainRequests: [receipt('other', 'elsewhere', 'queued', 1, 'Earlier input')] }],
        ['a stopped conversation', { mainStopped: true }],
        ['a pending permission request', { permissionRequests: [{ requestId: 'p', inputRevision: 1, state: 'pending', items: [] }] }],
        ['a decision pause', { decisionPause: { kind: 'skill', requestId: 'p1', toolCallId: 'call-1', awaitingOwner: true } }],
        ['a running turn', { active: true, requestId: 'running' }],
    ])('places a send behind %s in the queue area', async (_case, initial) => {
        const chat = await setup(initial as Partial<Snapshot>);
        try {
            chat.send('Next step');
            expect(chat.view().messages).not.toContain('Next step');
            expect(chat.view().queued.at(-1)).toBe('Next step:sending');
        } finally { chat.unmount(); }
    });

    it('moves a send once when the server reports a different placement', async () => {
        const chat = await setup();
        try {
            chat.send('Guessed idle');
            chat.server.snapshot.mainRequests = [receipt('r1', chat.input(0).id, 'queued', 1, 'Guessed idle')];
            await chat.queued(0, 'r1', true);
            expect(chat.view()).toEqual({ messages: [], queued: ['Guessed idle:queued'] });
        } finally { chat.unmount(); }
        const stopped = await setup({ mainStopped: true });
        try {
            stopped.send('Guessed busy');
            expect(stopped.view()).toEqual({ messages: [], queued: ['Guessed busy:sending'] });
            stopped.server.snapshot.mainRequests = [receipt('r1', stopped.input(0).id, 'queued', 1, 'Guessed busy')];
            await stopped.queued(0, 'r1', false);
            expect(stopped.view()).toEqual({ messages: ['Guessed busy'], queued: [] });
            // The turn state changing later does not move it again.
            stopped.server.snapshot = { ...stopped.server.snapshot, mainStopped: false, active: true, requestId: 'other' };
            await stopped.refresh();
            expect(stopped.view()).toEqual({ messages: ['Guessed busy'], queued: [] });
        } finally { stopped.unmount(); }
    });

    it('keeps an unconfirmed send through retries and removes it when delivery is rejected', async () => {
        const chat = await setup({ active: true, requestId: 'running' });
        chat.sendMessage.mockImplementationOnce(() => { throw new Error('offline'); });
        try {
            chat.server.offline = true;
            chat.send('Retry me');
            expect(chat.result.current.deliveryState).toBe('unconfirmed');
            await chat.refresh();
            expect(chat.view().queued).toEqual(['Retry me:sending']);
            chat.server.offline = false;
            vi.useFakeTimers();
            act(() => { void chat.deliver(chat.input(0).stream, { seq: 0, kind: 'error', error: {
                message: 'retry', error_code: deskErrorCodeEnum.ACTION_NEED_RETRY, retryable: true,
            } }); });
            await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
            vi.useRealTimers();
            await chat.settle();
            expect(chat.view().queued).toEqual(['Retry me:sending']);
            await chat.deliver(chat.input(0).stream, { seq: 1, kind: 'error', error: { message: 'Stale rejection' } });
            expect(chat.view().queued).toEqual(['Retry me:sending']);
            await chat.deliver(chat.input(1).stream, { seq: 1, kind: 'error', error: { message: 'Rejected' } });
            expect(chat.view()).toEqual({ messages: [], queued: [] });
        } finally { chat.unmount(); }
    });

    it('keeps a busy send in place from sending through its receipt and running turn changes', async () => {
        const chat = await setup({ active: true, requestId: 'running',
            mainRequests: [receipt('other', 'elsewhere', 'queued', 1, 'From another page')] });
        try {
            expect(chat.view().queued).toEqual(['From another page:queued']);
            chat.send('Mine');
            expect(chat.view().queued).toEqual(['From another page:queued', 'Mine:sending']);
            const { id } = chat.input(0);
            // The event arrives before any receipt read returns.
            chat.server.holdLists = true;
            chat.server.holdSnapshots = true;
            chat.server.snapshot.mainRequests = [...chat.server.snapshot.mainRequests, receipt('r1', id, 'queued', 2, 'Mine')];
            await chat.queued(0, 'r1', true);
            expect(chat.view().queued).toEqual(['From another page:queued', 'Mine:queued']);
            expect(chat.result.current.queuedMessages[1].requestId).toBe('r1');
            await chat.release();
            expect(chat.view().queued).toEqual(['From another page:queued', 'Mine:queued']);
            chat.server.snapshot = { ...chat.server.snapshot, active: false };
            await chat.refresh();
            expect(chat.view()).toEqual({ messages: [], queued: ['From another page:queued', 'Mine:queued'] });
        } finally { chat.unmount(); }
    });

    it('shows a list read that returns before the snapshot once', async () => {
        const chat = await setup({ active: true, requestId: 'running' });
        try {
            chat.send('Only once');
            const { id } = chat.input(0);
            chat.server.snapshot.mainRequests = [receipt('r1', id, 'queued', 1, 'Only once')];
            chat.server.holdSnapshots = true;
            await chat.queued(0, 'r1');
            expect(chat.view().queued).toEqual(['Only once:queued']);
            await chat.release();
            expect(chat.view()).toEqual({ messages: [], queued: ['Only once:queued'] });
        } finally { chat.unmount(); }
    });

    it('shows an activated input until its message is saved, then only in the conversation', async () => {
        const chat = await setup({ active: true, requestId: 'running',
            mainRequests: [receipt('r1', 'elsewhere', 'activated', 1, 'Starting now')] });
        try {
            expect(chat.result.current.queuedMessages).toEqual([{ id: 'elsewhere', text: 'Starting now', requestId: 'r1', state: 'activated' }]);
            chat.server.snapshot = { ...chat.server.snapshot, requestId: 'r1', mainRequests: [],
                messages: [{ id: 'elsewhere', role: 'user', text: 'Starting now' }] };
            await chat.refresh();
            expect(chat.view()).toEqual({ messages: ['Starting now'], queued: [] });
        } finally { chat.unmount(); }
    });

    it('removes a cancelled input at once and ignores an older snapshot still in flight', async () => {
        const chat = await setup({ active: true, requestId: 'running' });
        try {
            chat.send('Cancel me');
            const { id } = chat.input(0);
            chat.server.snapshot.mainRequests = [receipt('r1', id, 'queued', 1, 'Cancel me')];
            await chat.queued(0, 'r1', true);
            expect(chat.view().queued).toEqual(['Cancel me:queued']);
            chat.server.holdSnapshots = true;
            act(() => chat.result.current.refreshSnapshot());
            await chat.settle();
            await act(async () => { await chat.result.current.cancelQueuedRequest('r1'); });
            expect(chat.view()).toEqual({ messages: [], queued: [] });
            expect(chat.result.current.pendingInputCount).toBe(0);
            await chat.release();
            expect(chat.view()).toEqual({ messages: [], queued: [] });
        } finally { chat.unmount(); }
    });

    it('lets a list read add receipts but only a snapshot remove them', async () => {
        const chat = await setup({ active: true, requestId: 'running',
            mainRequests: [receipt('x', 'elsewhere', 'queued', 1, 'From another page')] });
        try {
            chat.send('A');
            const a = chat.input(0).id;
            chat.server.snapshot.mainRequests = [...chat.server.snapshot.mainRequests, receipt('ra', a, 'queued', 2, 'A')];
            await chat.queued(0, 'ra', true);
            chat.send('B');
            const b = chat.input(1).id;
            // The list no longer has A or the other page's input, and the snapshot is not newer yet.
            chat.server.list = [receipt('rb', b, 'queued', 3, 'B')];
            chat.server.holdSnapshots = true;
            await chat.queued(1, 'rb', true);
            expect(chat.view().queued).toEqual(['From another page:queued', 'A:queued', 'B:queued']);
            await chat.release();
            chat.server.list = null;
            chat.server.snapshot = { ...chat.server.snapshot, requestId: 'ra', mainRequests: [receipt('rb', b, 'queued', 3, 'B')],
                messages: [{ id: a, role: 'user', text: 'A' }] };
            await chat.refresh();
            expect(chat.view()).toEqual({ messages: ['A'], queued: ['B:queued'] });
        } finally { chat.unmount(); }
    });

    it('orders queued inputs by acceptance and drops failed ones from the queue area', async () => {
        const chat = await setup({ active: true, requestId: 'running', mainRequests: [
            receipt('late', 'late-input', 'queued', 5, 'Second'),
            receipt('early', 'early-input', 'queued', 3, 'First'),
        ] });
        try {
            chat.send('Mine');
            expect(chat.view().queued).toEqual(['First:queued', 'Second:queued', 'Mine:sending']);
            const { id } = chat.input(0);
            chat.server.snapshot.mainRequests = [...chat.server.snapshot.mainRequests,
                { ...receipt('mine', id, 'failed', 7), failure: 'unknown' }];
            await chat.queued(0, 'mine', true);
            expect(chat.view().queued).toEqual(['First:queued', 'Second:queued']);
            expect(chat.result.current.failedRequests.map(item => item.requestId)).toEqual(['mine']);
        } finally { chat.unmount(); }
    });

    it('restores a failed activation and its cause from receipts alone after a reload', async () => {
        const chat = await setup({ mainRequests: [
            receipt('waiting', 'waiting-input', 'queued', 2, 'Still waiting'),
            { ...receipt('closed', 'closed-input', 'failed', 1), failure: 'activation_failed',
                errorCode: deskErrorCodeEnum.AI_CONTENT_SAFETY_UNAVAILABLE },
        ] });
        try {
            await waitFor(() => expect(chat.result.current.failedRequests).toHaveLength(1));
            expect(chat.result.current.failedRequests[0]).toMatchObject({
                requestId: 'closed', failure: 'activation_failed',
                errorCode: deskErrorCodeEnum.AI_CONTENT_SAFETY_UNAVAILABLE });
            expect(chat.result.current.waitingRequestIds).toEqual(['waiting']);
        } finally { chat.unmount(); }
    });

    it('opens the failure list for a send shown as queued that is first read back as failed', async () => {
        const earlier = { ...receipt('earlier', 'earlier-input', 'failed', 1), failure: 'activation_failed' };
        const chat = await setup({ active: true, requestId: 'running', mainRequests: [earlier] });
        // The page passes the chat state to the list on every render.
        const props = () => ({ failed: chat.result.current.failedRequests, waitingIds: chat.result.current.waitingRequestIds });
        const list = render(createElement(AgentFailedRequests, props()));
        const sync = () => list.rerender(createElement(AgentFailedRequests, props()));
        const details = () => list.container.querySelector('details') as HTMLDetailsElement;
        try {
            await waitFor(() => expect(chat.result.current.failedRequests).toHaveLength(1));
            sync();
            expect(details().open).toBe(false);
            chat.send('Mine');
            const { id } = chat.input(0);
            // A throttled background tab reads the receipts only after activation failed.
            chat.server.holdLists = true;
            chat.server.holdSnapshots = true;
            chat.server.snapshot.mainRequests = [{ ...receipt('mine', id, 'failed', 2), failure: 'activation_failed' }, earlier];
            await chat.queued(0, 'mine', true);
            expect(chat.view().queued).toEqual(['Mine:queued']);
            expect(chat.result.current.waitingRequestIds).toEqual(['mine']);
            sync();
            await chat.release();
            expect(chat.view().queued).toEqual([]);
            expect(chat.result.current.failedRequests.map(item => item.requestId)).toEqual(['mine', 'earlier']);
            sync();
            expect(details().open).toBe(true);
            // Closed by the owner, it stays closed while nothing new fails.
            details().open = false;
            fireEvent(details(), new Event('toggle'));
            await chat.refresh();
            sync();
            expect(details().open).toBe(false);
        } finally { list.unmount(); chat.unmount(); }
    });

    it('keeps the workbench queue path free of conversation and queue entries', async () => {
        const chat = await setup({}, { queueOnly: true });
        try {
            await waitFor(() => expect(chat.fetchMock).toHaveBeenCalled());
            chat.send('Reproduce the issue');
            expect(chat.result.current.messages).toEqual([]);
            expect(chat.result.current.queuedMessages).toEqual([]);
            chat.server.snapshot.mainRequests = [receipt('r1', chat.input(0).id, 'queued', 1, 'Reproduce the issue')];
            await chat.queued(0, 'r1', true);
            expect(chat.result.current.acceptedInput?.question).toBe('Reproduce the issue');
            expect(chat.result.current.messages).toEqual([]);
        } finally { chat.unmount(); }
    });
});

describe('immediate owner adjustments', () => {
    const target = { inputRevision: 1, controlRevision: 1, phaseVersion: 9, anchor: 'work-a' };
    const running = { active: true, requestId: 'a', steerTarget: target };
    const item = (id: string, index: number) => ({ ...receipt(id, 'message-' + id, 'queued', index, id), canSteer: true });
    const adjusted = (id: string, revision: number) => ({
        ...receipt(id, 'message-' + id, 'activated', 1, id), inputRevision: revision, steerTarget: target, steeringHeadId: 'b',
    });

    it('binds the displayed target and separates progress notifications from the submission response', async () => {
        const chat = await setup(running);
        try {
            await chat.progress('a', { seq: 1, kind: 'partial', partial_summary: 'old text' });
            expect(chat.result.current.partial).toBe('old text');
            const generation = {};
            act(() => { expect(chat.result.current.start('Adjust A', 'en', [], false, null, [], undefined, [],
                [], [], [], target, generation)).toBe(true); });
            const { id, stream } = chat.input(0);
            expect(chat.sendMessage.mock.calls[0][1]).toMatchObject({ intent: { kind: 'steer', expected: target } });
            expect(chat.view()).toEqual({ messages: ['Adjust A'], queued: [] });
            const accepted = { seq: 1, kind: 'status', status: 'accepted', main_request_id: 'b',
                main_request_session_id: 'root', client_message_id: id, input_revision: 2 };
            await chat.progress(stream, accepted);
            expect(chat.result.current.acceptedInput).toBeNull();
            await chat.deliver(stream, { ...accepted, client_message_id: 'someone-else' });
            expect(chat.result.current.acceptedInput).toBeNull();
            await chat.progress('b', { kind: 'turn_started', seq: 0, turn_id: 'new', main_request_session_id: 'root' });
            await chat.progress('b', { kind: 'partial', seq: 1, partial_summary: 'new text' });
            expect(chat.result.current.acceptedInput).toBeNull();
            await chat.deliver(stream, accepted);
            expect(chat.result.current.acceptedInput?.draftGeneration).toBe(generation);
            expect(chat.result.current.partial).toBe('new text');
            await chat.progress('a', { seq: 90, kind: 'partial', partial_summary: 'late' });
            await chat.progress('a', { seq: 91, kind: 'retracted', retraction_reason: 'superseded' });
            await chat.progress('a', { seq: 92, kind: 'answer', answer: 'late' });
            expect(chat.result.current.partial).toBe('new text');
            expect(chat.result.current.error).toBeNull();
            expect(chat.result.current.turnRunning).toBe(true);
        } finally { chat.unmount(); }
    });

    it('promotes different items in parallel, keeps other queued inputs and applies receipts in revision order', async () => {
        const chat = await setup({ ...running, mainRequests: ['b', 'c', 'd', 'q'].map(item) });
        try {
            const finish = new Map<string, (value: unknown) => void>();
            chat.server.promote = id => new Promise(resolve => finish.set(id, resolve));
            const submit = chat.result.current.steerQueuedRequest;
            act(() => { for (const id of ['b', 'c', 'b', 'd']) void submit(id, target); });
            expect([...finish.keys()]).toEqual(['b', 'c', 'd']);
            expect(chat.view().queued).toEqual(['b:queued', 'c:queued', 'd:queued', 'q:queued']);
            expect(chat.fetchMock.mock.calls.filter(([url]) => url.endsWith('/steer')).map(([, init]) =>
                JSON.parse(String(init?.body)))).toEqual(['b', 'c', 'd'].map(requestId => ({ requestId, expected: target, session: 'root' })));
            await act(async () => finish.get('d')!(adjusted('d', 3)));
            expect(chat.result.current.promotions.b.state).toBe('sending');
            await act(async () => finish.get('c')!(null));
            await act(async () => finish.get('b')!(adjusted('b', 2)));
            await chat.settle();
            expect(chat.view()).toEqual({ messages: ['b', 'd'], queued: ['c:queued', 'q:queued'] });
            expect(chat.result.current.acceptedInput).toBeNull();
            expect(chat.result.current.promotions.c.state).toBe('failed');
            chat.server.snapshot = { ...chat.server.snapshot, inputRevision: 3, requestId: 'b',
                steeringMembers: [{ mainRequestId: 'b', clientMessageId: 'message-b', inputRevision: 2 },
                    { mainRequestId: 'd', clientMessageId: 'message-d', inputRevision: 3 }],
                messages: ['b', 'd'].map(id => ({ role: 'user', id: 'message-' + id, text: id })) };
            await chat.refresh();
            expect(chat.view()).toEqual({ messages: ['b', 'd'], queued: ['c:queued', 'q:queued'] });
            await chat.progress('d', { kind: 'turn_started', turn_id: 'old-activation', seq: 0 });
            await chat.progress('d', { kind: 'partial', seq: 1, partial_summary: 'duplicate' });
            expect(chat.result.current.partial).toBe('');
            await chat.progress('b', { kind: 'turn_started', turn_id: 'merged', seq: 0 });
            await chat.progress('b', { kind: 'partial', seq: 1, partial_summary: 'one answer' });
            await chat.progress('b', { kind: 'status', turn_id: 'old-activation', status: 'using_tool', seq: 29 });
            await chat.progress('b', { kind: 'partial', seq: 2, partial_summary: ' for both' });
            expect(chat.result.current.partial).toBe('one answer for both');
        } finally { chat.unmount(); }
    });

    it('checks the exact request after losing a conversion response and never posts it twice', async () => {
        const chat = await setup({ ...running, mainRequests: [item('b', 0)] });
        try {
            chat.server.promote = async () => { throw new Error('offline'); };
            chat.server.exact = [adjusted('b', 2)];
            await act(async () => chat.result.current.steerQueuedRequest('b', target));
            expect(chat.fetchMock.mock.calls.some(([url]) => url.includes('/requests?session=root&request=b'))).toBe(true);
            expect(chat.view()).toEqual({ messages: ['b'], queued: [] });
            await act(async () => chat.result.current.steerQueuedRequest('b', target));
            expect(chat.fetchMock.mock.calls.filter(([url]) => url.endsWith('/steer'))).toHaveLength(1);
        } finally { chat.unmount(); }
    });

    it.each(['same', 'edited', 'retyped'])('binds restored delivery to the original composer draft (%s)', async mode => {
        const chat = await setup(running);
        writeAgentDraft('queue-view', 'Draft');
        act(() => { chat.result.current.start('Draft', 'en', [], false, null, [], undefined, [], [], [], [], undefined, {}); });
        const id = chat.input(0).id;
        chat.unmount();
        if (mode !== 'same') writeAgentDraft('queue-view', 'Changed');
        if (mode === 'retyped') writeAgentDraft('queue-view', 'Draft');
        const reopened = await setup(running, { exact: [receipt('r', id, 'activated', 1)] });
        try {
            expect(reopened.result.current.checkingInputs).toBe(false);
            if (mode === 'same') expect(reopened.result.current.acceptedInput).toEqual({ id, question: 'Draft' });
            else expect(reopened.result.current.acceptedInput).toBeNull();
            expect(reopened.sendMessage).not.toHaveBeenCalled();
        } finally { reopened.unmount(); }
    });

    it('retries only the exact read with backoff and acknowledges the same generation when connectivity returns', async () => {
        const chat = await setup(running);
        const generation = {};
        vi.useFakeTimers();
        chat.sendMessage.mockImplementationOnce(() => { throw new Error('offline'); });
        chat.server.offline = true;
        try {
            await act(async () => { chat.result.current.start('Draft', 'en', [], false, null, [], undefined,
                [], [], [], [], undefined, generation); });
            const id = chat.input(0).id;
            const count = () => chat.fetchMock.mock.calls.filter(([url]) => url.includes('clientMessageId=' + id)).length;
            expect(chat.result.current.retryingLookup).toBe(true);
            expect(count()).toBe(1);
            await act(async () => { await vi.advanceTimersByTimeAsync(999); });
            expect(count()).toBe(1);
            await act(async () => { await vi.advanceTimersByTimeAsync(1); });
            expect(count()).toBe(2);
            chat.server.offline = false;
            chat.server.exact = [receipt('r', id, 'queued', 1, 'Draft')];
            await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
            expect(chat.result.current.checkingInputs).toBe(false);
            expect(chat.result.current.acceptedInput?.draftGeneration).toBe(generation);
            await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
            expect(count()).toBe(3);
            expect(chat.sendMessage).toHaveBeenCalledTimes(1);
        } finally { chat.unmount(); }
    });

    it('automatically releases a missing receipt on reopen and never sends the draft', async () => {
        const chat = await setup(running);
        chat.send('missing');
        const id = chat.input(0).id;
        chat.unmount();
        const reopened = await setup(running);
        try {
            expect(reopened.result.current.checkingInputs).toBe(false);
            expect(notify).toHaveBeenCalledExactlyOnceWith({ title: 'No receipt found yet. Review the conversation and queue before sending again.' });
            expect(reopened.fetchMock.mock.calls.filter(([url]) => url.includes('clientMessageId=' + id))).toHaveLength(1);
            expect(JSON.stringify(sessionStorage)).not.toContain(id);
            expect(reopened.sendMessage).not.toHaveBeenCalled();
            reopened.send('new message');
            expect(reopened.sendMessage).toHaveBeenCalledTimes(1);
        } finally { reopened.unmount(); }
    });

    it('keeps retrying failed reads until a matching snapshot arrives without replay', async () => {
        const chat = await setup(running);
        chat.send('Check delivery');
        const id = chat.input(0).id;
        chat.unmount();
        const reopened = await setup(running, { offline: true });
        try {
            expect(reopened.result.current.retryingLookup).toBe(true);
            expect(reopened.result.current.start('duplicate')).toBe(false);
            reopened.server.snapshot.mainRequests = [receipt('other', 'unrelated', 'queued', 1)];
            await reopened.refresh();
            expect(reopened.result.current.recoveringInput).toBe(true);
            reopened.server.snapshot.mainRequests = [receipt('received', id, 'queued', 2, 'Check delivery')];
            await reopened.refresh();
            expect(reopened.result.current.recoveringInput).toBe(false);
            expect(reopened.result.current.checkingInputs).toBe(false);
            expect(JSON.stringify(sessionStorage)).not.toContain(id);
            expect(reopened.sendMessage).not.toHaveBeenCalled();
            expect(notify).not.toHaveBeenCalled();
        } finally { reopened.unmount(); }
    });

    it('ignores a late lookup after dismissal, preserving a new conversion of the same queue item', async () => {
        const chat = await setup({ ...running, mainRequests: [item('b', 0)] });
        try {
            chat.server.promote = async () => { throw new Error('offline'); };
            chat.server.holdLists = true;
            chat.server.exact = [adjusted('b', 2)];
            await act(async () => chat.result.current.steerQueuedRequest('b', target));
            expect(chat.result.current.checkingInputs).toBe(true);
            expect(chat.result.current.promotions.b.state).toBe('checking');
            await act(async () => chat.result.current.steerQueuedRequest('b', target));
            expect(chat.fetchMock.mock.calls.filter(([url]) => url.endsWith('/steer'))).toHaveLength(1);
            act(() => chat.result.current.stopCheckingInputs());
            expect(chat.result.current.promotions.b).toBeUndefined();
            expect(chat.result.current.checkingInputs).toBe(false);
            expect(chat.fetchMock.mock.calls.some(([url]) => url.endsWith('/cancel'))).toBe(false);
            expect(JSON.stringify(sessionStorage)).not.toContain('message-b');
            let complete!: (item: Receipt) => void;
            chat.server.promote = () => new Promise(resolve => { complete = resolve; });
            let next!: Promise<void>;
            act(() => { next = chat.result.current.steerQueuedRequest('b', target); });
            await chat.release();
            expect(notify).toHaveBeenCalledExactlyOnceWith({ title: 'Stopped checking. The original message may still arrive.' });
            expect(chat.result.current.checkingInputs).toBe(false);
            expect(chat.result.current.promotions.b.state).toBe('sending');
            expect(JSON.stringify(sessionStorage)).toContain('message-b');
            await act(async () => { complete(adjusted('b', 2)); await next; });
            expect(chat.result.current.promotions.b).toBeUndefined();
            expect(chat.view()).toEqual({ messages: ['b'], queued: [] });
        } finally { chat.unmount(); }
    });

    it('retains only a scoped identity on reload, then reconciles by clientMessageId outside the snapshot window', async () => {
        const chat = await setup(running);
        act(() => { chat.result.current.start('Private note', 'en', [], false, null, [], undefined, ['never save this'], [], [], [], target); });
        const id = chat.input(0).id;
        chat.unmount();
        const stored = JSON.stringify(sessionStorage);
        expect(stored).toContain(id);
        expect(stored).not.toContain('Private note');
        expect(stored).not.toContain('never save this');
        const reopened = await setup(running, { exact: [{ ...adjusted('b', 2), clientMessageId: id }] });
        try {
            expect(reopened.fetchMock.mock.calls.some(([url]) => url.includes('session=root&clientMessageId=' + id))).toBe(true);
            expect(reopened.result.current.recoveringInput).toBe(false);
            expect(reopened.result.current.acceptedInput).toBeNull();
            expect(notify).not.toHaveBeenCalled();
            expect(reopened.sendMessage).not.toHaveBeenCalled();
            expect(JSON.stringify(sessionStorage)).not.toContain(id);
        } finally { reopened.unmount(); }
    });

    it.each([
        [{ terminalError: { message: 'model failed' } }, 'error', 'model failed'],
        [{ mainStopped: true }, 'cancelled', null],
    ] as const)('respects a terminal state during handoff %j', async (terminal, status, error) => {
        const chat = await setup({ active: false, inputRevision: 2, latestInputSeq: 2, handledInputSeq: 1,
            steeringMembers: [{ mainRequestId: 'b', clientMessageId: 'message-b', inputRevision: 2 }],
            messages: [{ role: 'user', id: 'message-b', text: 'b' }], ...terminal });
        try {
            expect(chat.result.current.steerWaiting).toBe(false);
            expect(chat.result.current.status).toBe(status);
            expect(chat.result.current.error).toBe(error);
        } finally { chat.unmount(); }
    });

    it('keeps a promoted input pending between release and claim without a false failure', async () => {
        const chat = await setup({ ...running, mainRequests: [item('b', 1)] });
        try {
            chat.server.promote = async () => adjusted('b', 2);
            chat.server.snapshot = { ...chat.server.snapshot, active: false, requestId: null,
                inputRevision: 2, latestInputSeq: 2, handledInputSeq: 1, mainRequests: [],
                steeringMembers: [{ mainRequestId: 'b', clientMessageId: 'message-b', inputRevision: 2 }],
                messages: [{ role: 'user', id: 'message-b', text: 'b' }] };
            await act(async () => chat.result.current.steerQueuedRequest('b', target));
            await chat.refresh();
            expect(chat.result.current.steerWaiting).toBe(true);
            expect(chat.result.current.error).toBeNull();
            await chat.progress('b', { kind: 'turn_started', turn_id: 'work-b', seq: 0, input_revision: 2 });
            await chat.progress('b', { kind: 'partial', seq: 1, partial_summary: 'current answer' });
            expect(chat.result.current.partial).toBe('current answer');
            expect(chat.result.current.steerWaiting).toBe(false);
            expect(chat.result.current.error).toBeNull();
            chat.server.snapshot = { ...chat.server.snapshot, handledInputSeq: 2,
                messages: [...chat.server.snapshot.messages, { role: 'assistant', text: 'finished' }] };
            await chat.refresh();
            expect(chat.result.current.steerWaiting).toBe(false);
            expect(chat.result.current.error).toBeNull();
        } finally { chat.unmount(); }
    });

    it('withdraws the previous text on a new member snapshot and ignores late frames from the previous stream', async () => {
        const chat = await setup(running);
        try {
            await chat.progress('a', { kind: 'partial', seq: 1, partial_summary: 'stale answer' });
            expect(chat.result.current.partial).toBe('stale answer');
            chat.server.snapshot = { ...chat.server.snapshot, inputRevision: 2,
                steeringMembers: [{ mainRequestId: 'b', clientMessageId: 'message-b', inputRevision: 2 }],
                messages: [{ role: 'user', id: 'message-b', text: 'b' }] };
            await chat.refresh();
            expect(chat.result.current.steerWaiting).toBe(true);
            expect(chat.result.current.partial).toBe('');
            await chat.progress('a', { kind: 'error', seq: 2, error: { message: 'late failure' } });
            expect(chat.result.current.error).toBeNull();
            await chat.progress('b', { kind: 'turn_started', turn_id: 'work-b', seq: 0 });
            await chat.progress('b', { kind: 'partial', seq: 1, partial_summary: 'current answer' });
            expect(chat.result.current.steerWaiting).toBe(false);
            expect(chat.result.current.partial).toBe('current answer');
        } finally { chat.unmount(); }
    });

    it('recovers a temporary conversion only in memory and leaves a full queue visible through a rejected conversion', async () => {
        const mainRequests = Array.from({ length: 32 }, (_, index) => item('q-' + index, index));
        const chat = await setup({ ...running, temporaryConversation: true, mainRequests });
        try {
            expect(chat.result.current.queuedMessages).toHaveLength(32);
            chat.server.promote = async () => null;
            await act(async () => chat.result.current.steerQueuedRequest('q-0', target));
            expect(chat.result.current.queuedMessages).toHaveLength(32);
            chat.server.promote = async () => { throw new Error('offline'); };
            chat.server.offline = true;
            vi.useFakeTimers();
            await act(async () => chat.result.current.steerQueuedRequest('q-31', target));
            expect(chat.result.current.promotions['q-31'].state).toBe('checking');
            expect(JSON.stringify(sessionStorage)).not.toContain('message-q-31');
            chat.server.exact = [adjusted('q-31', 2)];
            chat.server.offline = false;
            await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
            expect(chat.result.current.queuedMessages).toHaveLength(31);
            expect(chat.view().messages).toEqual(['q-31']);
            expect(chat.result.current.promotions['q-31']).toBeUndefined();
        } finally { chat.unmount(); }
    });

});
