import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MemoryRouter, useLocation } from 'react-router-dom';
import SchedulePage from './page';
import { formatTime } from './time';
import { selectOption } from '@/test-utils/select-option';
import type { SendTrackedOptions, SignalingSubscriber } from '@/features/desk/use-desk-signaling';
import { deskErrorCodeEnum } from '@/services/types';
import { ShellHeaderProvider } from '@/features/layout/shell-header';
import enUS from '@/locales/en-US';
import { fullSnapshotSections } from '@/test-utils/agent-snapshot';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
const transport = vi.hoisted(() => ({ subscriber: (() => {}) as SignalingSubscriber, send: vi.fn(), cancel: vi.fn() }));
vi.mock('@/features/desk/use-desk-signaling', () => ({ useDeskSignaling: () => ({ isConnected: true, subscribe, sendTracked: transport.send, cancelQueued: transport.cancel }) }));
function subscribe(callback: SignalingSubscriber) { transport.subscriber = callback; return () => {}; }
const task = { schedule_id: 'task-1', target_device_id: 'device-1', kind: 'fresh_task', title: 'Original', prompt: 'Report status', status: 'active', revision: 1, spec: { schema_version: 1, rule: { kind: 'daily', utc_time: '06:00:00' } }, next_run_at: null, active_run_id: null, pause_reasons: [], upcoming_runs: [], consecutive_failures: 0, failure_threshold: 3, created_at: '2026-09-06T00:00:00Z', updated_at: '2026-09-06T00:00:00Z' };
let storedTasks = [task];
function respond(request: SendTrackedOptions, data: unknown) {
    const mutation = data as { result?: string; task?: typeof task };
    if (mutation.result === 'task' && mutation.task) storedTasks = [mutation.task, ...storedTasks.filter(item => item.schedule_id !== mutation.task!.schedule_id)];
    if (request.data.operation === 'search') {
        const response = data as { tasks: typeof task[] };
        const tasks = response.tasks.filter(item => item.kind === request.data.kind);
        data = { result: 'search_results', tasks, next_cursor: null, total: tasks.length, attention_count: 0 };
    }
    transport.subscriber({ signaling_type: 646, request_id: request.requestId, response_state: { error_code: deskErrorCodeEnum.SUCCESS }, signaling_data: data });
}
function operations() { return transport.send.mock.calls.map(([r]) => r.data.operation); }
beforeEach(() => {
    transport.send.mockReset();
    storedTasks = [task];
    transport.send.mockImplementation((request: SendTrackedOptions) => {
        if (request.data.operation === 'search') queueMicrotask(() => respond(request, { result: 'search_results', tasks: storedTasks, next_cursor: null }));
        return { requestId: request.requestId!, disposition: 'sent' };
    });
});
afterEach(() => vi.unstubAllGlobals());
function Location() { return <output data-testid="location">{useLocation().search}</output>; }

describe('scheduled task page title in a shell', () => {
    const copy = enUS as Record<string, string>;
    it.each([
        ['the open-source console (breadcrumb shell)', true],
        ['the manager console', false],
    ])('in %s', async (_, showsPageTitle) => {
        render(<MemoryRouter><ShellHeaderProvider showsPageTitle={showsPageTitle} statusTarget={null}>
            <SchedulePage devices={[]} />
        </ShellHeaderProvider></MemoryRouter>);
        await screen.findByText('Original');
        const title = screen.getByRole('heading', { level: 1, name: copy['schedules.title'] });
        const back = screen.queryByRole('link', { name: copy['pages.aiAgent.backToOverview'] });
        if (showsPageTitle) {
            expect(title).toHaveClass('sr-only');
            expect(back).toBeNull();
        } else {
            expect(title).not.toHaveClass('sr-only');
            expect(back).toHaveAttribute('href', '/ai-agent');
        }
        expect(screen.getAllByRole('heading', { level: 2 }).length).toBeGreaterThan(0);
    });
});

describe('scheduled task management page', () => {
    it('closes an unchanged time edit without conversion or mutation', async () => {
        render(<MemoryRouter><SchedulePage devices={[]} /></MemoryRouter>);
        await screen.findByText('Original');
        fireEvent.click(screen.getByRole('button', { name: 'More actions' }));
        fireEvent.click(screen.getByRole('button', { name: 'Change time' }));
        const dialog = screen.getByRole('dialog');
        fireEvent.click(within(dialog).getByRole('button', { name: 'Save', exact: true }));
        expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
        expect(operations()).toEqual(['search']);
    });
    it.each(['fresh_task', 'conversation_resume'])('keeps history, rename and delete but hides rescheduling for completed %s', async kind => {
        transport.send.mockImplementation((request: SendTrackedOptions) => {
            if (request.data.operation === 'search') queueMicrotask(() => respond(request, { result: 'search_results', tasks: [{ ...task, kind, status: 'completed' }], next_cursor: null }));
            return { requestId: request.requestId!, disposition: 'sent' };
        });
        render(<MemoryRouter><SchedulePage devices={[]} /></MemoryRouter>);
        if (kind === 'conversation_resume') fireEvent.click(screen.getByRole('tab', { name: 'Conversation continuations' }));
        await screen.findByText('Original');
        fireEvent.click(screen.getByRole('button', { name: 'More actions' }));
        expect(screen.queryByRole('button', { name: 'Change time' })).not.toBeInTheDocument();
        expect(screen.getByRole('button', { name: 'Rename' })).toBeEnabled();
        expect(screen.getByRole('button', { name: 'Delete' })).toBeEnabled();
        expect(screen.getByRole('button', { name: 'Run history' })).toBeEnabled();
        expect(operations()).toEqual(kind === 'conversation_resume' ? ['search', 'search'] : ['search']);
    });

    it.each([['unchanged', false], ['reordered', false], ['changed', false], ['unchanged', true]] as const)('creates an enabled conversation timer with %s preview and selectable=%s', async (preview, selectable) => {
        storedTasks = [];
        let conversions = 0;
        transport.send.mockImplementation((request: SendTrackedOptions) => {
            if (request.data.operation === 'search') queueMicrotask(() => respond(request, { result: 'search_results', tasks: storedTasks, next_cursor: null }));
            if (request.data.operation === 'convert_time') {
                conversions += 1;
                const at = preview === 'changed' && conversions > 1 ? '2027-01-01T23:00:00Z' : '2027-01-01T22:00:00Z';
                const spec = preview === 'reordered' && conversions > 1 ? { rule: { at, kind: 'once' }, schema_version: 1 }
                    : { schema_version: 1, rule: { kind: 'once', at } };
                queueMicrotask(() => respond(request, { result: 'converted_time', upcoming_runs: ['2027-01-01T22:00:00Z'], conversion: { conversion_version: '1', offset_seconds: -28800, spec } }));
            }
            if (request.data.operation === 'create_task') queueMicrotask(() => respond(request, { result: 'task', task: { ...task, kind: 'conversation_resume', title: 'Continue report', status: 'active', revision: 3 } }));
            return { requestId: request.requestId!, disposition: 'sent' };
        });
        render(<MemoryRouter initialEntries={[selectable ? '/schedules?resume_conversation=chat-1&resume_devices=device-1,device-2&resume_revision=7' : '/schedules?resume_conversation=chat-1&resume_device=device-1&resume_revision=7']}><SchedulePage devices={[{ id: 'device-1', name: 'Office PC' }, { id: 'device-2', name: 'Mac' }, { id: 'unselected', name: 'Other device' }]} /></MemoryRouter>);
        await waitFor(() => expect(screen.getByRole('button', { name: 'Schedule this conversation' })).toBeEnabled());
        fireEvent.click(screen.getByRole('button', { name: 'Schedule this conversation' }));
        const deviceChoice = within(screen.getByRole('dialog')).getByLabelText('Device');
        if (selectable) {
            await waitFor(() => expect(deviceChoice).toBeEnabled());
            await selectOption(deviceChoice, 'Mac');
            expect(deviceChoice).toHaveTextContent('Mac');
        } else expect(deviceChoice).toBeDisabled();
        fireEvent.change(within(screen.getByRole('dialog')).getByLabelText('Task name'), { target: { value: 'Continue report' } });
        fireEvent.change(screen.getByLabelText('What should this task do?'), { target: { value: 'Continue the report' } });
        fireEvent.change(screen.getByLabelText('Reference / start date'), { target: { value: '2027-01-01' } });
        fireEvent.change(screen.getByLabelText('Time'), { target: { value: '14:00' } });
        await waitFor(() => expect(screen.getByRole('button', { name: 'Preview time' })).toBeEnabled());
        fireEvent.click(screen.getByRole('button', { name: 'Preview time' }));
        fireEvent.click(await screen.findByRole('button', { name: 'Confirm time and save' }));
        if (preview === 'changed') {
            await screen.findByRole('alert');
            expect(operations().filter(operation => operation !== 'search')).toEqual(['convert_time', 'convert_time']);
            fireEvent.click(screen.getByRole('button', { name: 'Confirm time and save' }));
        }
        await waitFor(() => expect(operations()).toContain('create_task'));
        expect(operations().filter(operation => operation !== 'search')).toEqual(preview === 'changed'
            ? ['convert_time', 'convert_time', 'convert_time', 'create_task'] : ['convert_time', 'convert_time', 'create_task']);
        expect(transport.send.mock.calls.find(([request]) => request.data.operation === 'create_task')![0].data.task).toMatchObject({ kind: 'conversation_resume', target_device_id: selectable ? 'device-2' : 'device-1', source_conversation_id: 'chat-1', requirement_revision: 7, spec: { rule: { kind: 'once' } } });
        await waitFor(() => expect(screen.queryByRole('button', { name: 'Enable scheduled continuation' })).not.toBeInTheDocument());
    });

    const periodic = { ...task, kind: 'conversation_resume', title: 'Sample memory', active_run_id: 'run-7', runs_started: 1,
        spec: { schema_version: 1, rule: { kind: 'interval', every_seconds: 600, anchor_at: '2026-12-01T00:00:00Z' }, until: { max_runs: 3, end_at: '2026-12-02T00:00:00Z' } },
        upcoming_runs: ['2026-12-01T00:30:00Z', '2026-12-01T00:40:00Z', '2026-12-01T00:50:00Z'],
        periodic: { waiting: 'session_idle', upcoming_runs: ['2026-12-01T00:30:00Z'] } };
    it('shows a periodic resume with its runs and wait and offers only cancelling this run and deleting', async () => {
        storedTasks = [periodic];
        transport.send.mockImplementation((request: SendTrackedOptions) => {
            if (request.data.operation === 'search') queueMicrotask(() => respond(request, { result: 'search_results', tasks: storedTasks, next_cursor: null }));
            if (request.data.operation === 'cancel_task_run') queueMicrotask(() => respond(request, { result: 'task', task: { ...periodic, active_run_id: null, revision: 2 } }));
            return { requestId: request.requestId!, disposition: 'sent' };
        });
        render(<MemoryRouter initialEntries={['/schedules?kind=conversation_resume']}><SchedulePage devices={[]} /></MemoryRouter>);
        const card = (await screen.findByText('Sample memory')).closest('article')!;
        for (const text of ['Every 10 minutes', 'At most 3 runs', 'Runs: 1 · Remaining: 2', 'Waiting for the conversation to be idle'])
            expect(within(card).getByText(text)).toBeInTheDocument();
        fireEvent.click(within(card).getByRole('button', { name: 'Upcoming times in the selected time zone' }));
        const zone = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
        // The server-trimmed list replaces the plain calendar preview.
        expect(within(card).getByText(formatTime('2026-12-01T00:30:00Z', zone, 'en-US'))).toBeInTheDocument();
        expect(within(card).queryByText(formatTime('2026-12-01T00:40:00Z', zone, 'en-US'))).not.toBeInTheDocument();
        for (const name of ['Pause future runs', 'Resume future runs', 'Run once now'])
            expect(within(card).queryByRole('button', { name })).not.toBeInTheDocument();
        fireEvent.click(within(card).getByRole('button', { name: 'More actions' }));
        for (const name of ['Rename', 'Change time', 'Failure pause threshold', 'Edit task instructions'])
            expect(within(card).queryByRole('button', { name })).not.toBeInTheDocument();
        expect(within(card).getByRole('button', { name: 'Delete' })).toBeEnabled();
        fireEvent.click(within(card).getByRole('button', { name: 'Cancel this run' }));
        await waitFor(() => expect(operations()).toContain('cancel_task_run'));
        expect(transport.send.mock.calls.find(([request]) => request.data.operation === 'cancel_task_run')![0].data).toEqual({ operation: 'cancel_task_run', run_id: 'run-7' });
        await waitFor(() => expect(screen.queryByRole('button', { name: 'Cancel this run' })).not.toBeInTheDocument());
    });

    it('explains why a periodic resume ended instead of showing a pause', async () => {
        storedTasks = [{ ...periodic, status: 'completed', active_run_id: null, runs_started: 2, pause_reasons: ['consecutive_failures'], periodic: { waiting: 'none', upcoming_runs: [] } }];
        render(<MemoryRouter initialEntries={['/schedules?kind=conversation_resume']}><SchedulePage devices={[]} /></MemoryRouter>);
        expect(await screen.findByText('Ended after consecutive failures')).toBeInTheDocument();
        expect(screen.queryByText('Paused after consecutive failures')).not.toBeInTheDocument();
        expect(screen.getByText('Runs: 2 · Remaining: 1')).toBeInTheDocument();
        expect(screen.queryByRole('button', { name: 'Upcoming times in the selected time zone' })).not.toBeInTheDocument();
    });

    it('opens an occurrence deep link even when its task is not on the first list page', async () => {
        const fetch = vi.fn().mockResolvedValue({ ok: true, json: async () => ({ code: deskErrorCodeEnum.SUCCESS, data: { ...fullSnapshotSections(), sessionId: 'private-session', seq: 1, messages: [{ id: 'answer', role: 'assistant', text: 'Bookmarked result' }], messagePage: { hasMore: false } } }) });
        vi.stubGlobal('fetch', fetch);
        render(<MemoryRouter initialEntries={['/schedules?scheduled_task=off-page&scheduled_run=run-2']}><Location /><SchedulePage devices={[]} /></MemoryRouter>);
        expect(await screen.findByText('Bookmarked result')).toBeInTheDocument();
        const url = new URL(fetch.mock.calls[0][0], 'https://example.invalid');
        expect(url.searchParams.get('scheduled_task')).toBe('off-page');
        expect(url.searchParams.get('scheduled_run')).toBe('run-2');
        expect(screen.getByTestId('location')).not.toHaveTextContent('private-session');
        fireEvent.click(screen.getByText('Back to run history'));
        expect(screen.getByTestId('location')).toHaveTextContent('scheduled_task=off-page');
        expect(screen.getByTestId('location')).not.toHaveTextContent('scheduled_run');
        expect(operations().every(operation => operation === 'search' || operation === 'list_runs')).toBe(true);
    });
    it('routes an off-page bookmarked approval through its current device connection', async () => {
        transport.send.mockImplementation((request: SendTrackedOptions) => {
            if (request.data.operation === 'search') queueMicrotask(() => respond(request, { result: 'search_results', tasks: [], next_cursor: null }));
            if (request.data.operation === 'list_runs') queueMicrotask(() => respond(request, { result: 'runs', schedule_id: 'off-page', runs: [], next_cursor: null }));
            if (request.data.operation === 'get') queueMicrotask(() => respond(request, { result: 'task', task: { ...task, schedule_id: 'off-page', active_run_id: 'run-2', status: 'triggered' } }));
            return { requestId: request.requestId!, disposition: 'sent' };
        });
        const pending = { schemaVersion: 1, requestId: 'permission', inputRevision: 1, state: 'pending', createdAt: '2026-09-06T00:00:00Z', items: [{
            itemId: 'read', providerId: 'desktop.session', toolName: 'inspect_desktop_session', expectedEffect: 'read_device', reason: 'Review bookmarked run',
            resourceScope: ['target:device-1'], operationScope: ['observe'], exportDestinations: [], suggestedTtlSeconds: 60, suggestedMaxUses: 1,
        }] };
        const saved = (state: string) => ({ ok: true, json: async () => ({ code: deskErrorCodeEnum.SUCCESS, data: {
            ...fullSnapshotSections(), sessionId: 'original-session', seq: state === 'pending' ? 1 : 2, inputRevision: 1, requestId: 'run-2',
            messages: [], messagePage: { hasMore: false }, permissionRequests: [{ ...pending, state }],
        } }) });
        const fetch = vi.fn().mockResolvedValueOnce(saved('pending'))
            .mockResolvedValueOnce({ ok: true, json: async () => ({ code: deskErrorCodeEnum.SUCCESS, data: { state: 'denied' } }) })
            .mockResolvedValueOnce(saved('denied'));
        vi.stubGlobal('fetch', fetch);
        render(<MemoryRouter initialEntries={['/schedules?scheduled_task=off-page&scheduled_run=run-2']}>
            <SchedulePage devices={[{ id: 'device-1', name: 'Online device', connectionId: 'live-host' }]} />
        </MemoryRouter>);
        await waitFor(() => expect(screen.getByRole('button', { name: 'Submit selected permissions' })).toBeEnabled());
        fireEvent.click(screen.getByRole('button', { name: 'Deny' }));
        await waitFor(() => expect(fetch).toHaveBeenCalledTimes(3));
        expect(JSON.parse(fetch.mock.calls[1][1].body)).toMatchObject({ connection: 'live-host', session: 'original-session', expectedRunRequestId: 'run-2',
            items: [{ itemId: 'read', decision: 'deny' }] });
        await waitFor(() => expect(screen.queryByRole('button', { name: 'Submit selected permissions' })).not.toBeInTheDocument());
    });
    it('rejects an incomplete deep link without requesting a conversation', async () => {
        const fetch = vi.fn(); vi.stubGlobal('fetch', fetch);
        render(<MemoryRouter initialEntries={['/schedules?scheduled_run=run-2']}><SchedulePage devices={[]} /></MemoryRouter>);
        expect(await screen.findByRole('alert')).toHaveTextContent('Invalid task or run link.');
        expect(fetch).not.toHaveBeenCalled();
        expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    });

    it('opens a pending AI proposal for a decision from its task card', async () => {
        storedTasks = [{ ...task, status: 'pending_review' }];
        render(<MemoryRouter><SchedulePage devices={[{ id: 'device-1', name: 'Office PC' }]} /><Location /></MemoryRouter>);
        await screen.findByText('Original');
        fireEvent.click(screen.getByRole('button', { name: 'Review task' }));
        expect(screen.getByTestId('location')).toHaveTextContent('review_task=task-1');
    });

    it('shows a rejected edit inside the dialog and retries the same request', async () => {
        render(<MemoryRouter><SchedulePage devices={[{ id: 'device-1', name: 'Office PC' }]} /></MemoryRouter>);
        await screen.findByText('Original');
        fireEvent.click(screen.getByRole('button', { name: 'More actions' }));
        expect(screen.getByRole('button', { name: 'Change time' })).toBeEnabled();
        fireEvent.click(screen.getByRole('button', { name: 'Rename' }));
        const longTitle = '中'.repeat(1000);
        expect(within(screen.getByRole('dialog')).getByLabelText('Task name')).not.toHaveAttribute('maxLength');
        fireEvent.change(within(screen.getByRole('dialog')).getByLabelText('Task name'), { target: { value: longTitle } });
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));
        await waitFor(() => expect(operations()).toEqual(['search', 'rename']));
        const request = transport.send.mock.calls[1][0];
        expect(request.data.title).toBe(longTitle);
        await act(async () => transport.subscriber({ signaling_type: 646, request_id: request.requestId, response_state: { error_code: deskErrorCodeEnum.PRECONDITION_FAILED, message: 'Task changed; refresh before editing.' } }));
        expect(within(screen.getByRole('dialog')).getByRole('alert')).toHaveTextContent('Task changed; refresh before editing.');
        expect(within(screen.getByRole('dialog')).getByLabelText('Task name')).toBeDisabled();
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));
        await waitFor(() => expect(operations()).toEqual(['search', 'rename', 'rename']));
        expect(transport.send.mock.calls[2][0].data).toEqual(request.data);
        await act(async () => respond(transport.send.mock.calls[2][0], { result: 'task', task: { ...task, title: 'New title', revision: 2 } }));
        expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    });
    it('changing display timezone and switching tabs never changes the persisted schedule', async () => {
        render(<MemoryRouter><SchedulePage devices={[{ id: 'device-1', name: 'Office PC' }]} /></MemoryRouter>);
        await screen.findByText('Original');
        fireEvent.click(screen.getByRole('button', { name: 'More actions' }));
        fireEvent.click(screen.getByRole('button', { name: /Display and input time zone:/ }));
        fireEvent.change(screen.getByLabelText('Display and input time zone'), { target: { value: 'Asia/Shanghai' } });
        fireEvent.click(screen.getByRole('tab', { name: 'Conversation continuations' }));
        expect(screen.queryByText('Original')).not.toBeInTheDocument();
        expect(operations()).toEqual(['search', 'search']);
    });
    it('renames without converting or resaving the time rule', async () => {
        render(<MemoryRouter><SchedulePage devices={[{ id: 'device-1', name: 'Office PC' }]} /></MemoryRouter>);
        await screen.findByText('Original');
        fireEvent.click(screen.getByRole('button', { name: 'More actions' }));
        expect(screen.getByRole('button', { name: 'Change time' })).toBeEnabled();
        fireEvent.click(screen.getByRole('button', { name: 'Rename' }));
        fireEvent.change(within(screen.getByRole('dialog')).getByLabelText('Task name'), { target: { value: 'New title' } });
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));
        await waitFor(() => expect(operations()).toEqual(['search', 'rename']));
        const request = transport.send.mock.calls[1][0];
        expect(request.data).toEqual({ operation: 'rename', schedule_id: 'task-1', expected_revision: 1, title: 'New title' });
        await act(async () => respond(request, { result: 'task', task: { ...task, title: 'New title', revision: 2 } }));
        expect(await screen.findByText('New title')).toBeInTheDocument();
    });
    it('closing an editor during time conversion prevents a late task creation', async () => {
        render(<MemoryRouter><SchedulePage devices={[{ id: 'device-1', name: 'Office PC' }]} /></MemoryRouter>);
        await screen.findByText('Original');
        fireEvent.click(screen.getByRole('button', { name: 'More actions' }));
        fireEvent.click(screen.getByRole('button', { name: 'New automation task' }));
        fireEvent.change(within(screen.getByRole('dialog')).getByLabelText('Task name'), { target: { value: 'New task' } });
        fireEvent.change(screen.getByLabelText('What should this task do?'), { target: { value: 'Read status' } });
        fireEvent.change(screen.getByLabelText('Reference / start date'), { target: { value: '2026-09-07' } });
        fireEvent.change(screen.getByLabelText('Time'), { target: { value: '14:00' } });
        fireEvent.click(screen.getByRole('button', { name: 'Preview time' }));
        await waitFor(() => expect(operations()).toEqual(['search', 'convert_time']));
        const request = transport.send.mock.calls[1][0];
        fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape', code: 'Escape' });
        await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
        await act(async () => respond(request, { result: 'converted_time', upcoming_runs: ['2027-01-01T22:00:00Z'], conversion: { conversion_version: '1', offset_seconds: -28800, spec: { schema_version: 1, rule: { kind: 'daily', utc_time: '06:00:00' } } } }));
        expect(operations()).toEqual(['search', 'convert_time']);
    });

});
