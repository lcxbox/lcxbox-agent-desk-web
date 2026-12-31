import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { afterEach, expect, it, vi } from 'vitest';
import { AiAgentConversationChoices } from './ai-agent-conversations';
import { AgentReadinessContext } from './agent-model-readiness';
import { AiAgentWorkspace, PersonalAiAgentPage } from './ai-agent-page';
import type { SignalingSubscriber } from './use-desk-signaling';
import { SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED, SIGNALING_TYPE_CODE_ASK_AI_AGENT, SIGNALING_TYPE_CODE_AI_AGENT_UPDATED } from './constants';
import { resetAgentSecretsAvailability } from './agent-secret-input';
import { fullSnapshotSections } from '@/test-utils/agent-snapshot';
import { DeviceTargetProvider } from './device-target-context';
import { deskErrorCodeEnum, type ConnectionModel } from '@/services/types';
import { TerminalView } from '../terminal/terminal-session';

let terminalInput: (text: string) => void;
vi.mock('@xterm/xterm', () => ({ Terminal: class {
    cols = 80;
    rows = 24;
    open() {}
    loadAddon() {}
    write() {}
    focus() {}
    onData(handler: (text: string) => void) { terminalInput = handler; }
    onResize() {}
    attachCustomKeyEventHandler() {}
    dispose() {}
} }));
vi.mock('@xterm/addon-fit', () => ({ FitAddon: class { fit() {} } }));
vi.mock('@xterm/addon-web-links', () => ({ WebLinksAddon: class {} }));
vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(module => module.reactI18nextMock()));
const account = vi.hoisted(() => ({ user_id: null as number | null, name: 'Owner' }));
const listeners = vi.hoisted(() => new Set<SignalingSubscriber>());
const signaling = vi.hoisted(() => ({ isConnected: true,
    subscribe(handler: SignalingSubscriber) { listeners.add(handler); return () => listeners.delete(handler); },
    sendMessage: vi.fn().mockReturnValue('personal-request') }));
const connections = vi.hoisted(() => ({ data: [] as unknown[] }));
const selections = vi.hoisted(() => new Map<string, { revision: number; targetRefs: string[] }>());
vi.mock('@/services/clients', async importOriginal => ({
    ...await importOriginal<typeof import('@/services/clients')>(),
    getAiAgentDeviceRoster: async ({ conversation }: { conversation: string }) => ({
        success: true, data: selections.get(conversation) ?? { revision: 0, targetRefs: [] },
    }),
    updateAiAgentDeviceRoster: async ({ conversation, expectedRevision, targetRefs }: {
        conversation: string; expectedRevision: number; targetRefs: string[];
    }) => {
        if (expectedRevision !== (selections.get(conversation)?.revision ?? 0)) return { success: false };
        const data = { revision: expectedRevision + 1, targetRefs };
        selections.set(conversation, data);
        return { success: true, data };
    },
}));
vi.mock('./use-desk-signaling', async importOriginal => ({
    ...await importOriginal<typeof import('./use-desk-signaling')>(),
    useDeskSignaling: () => signaling,
}));
const secretSettings = vi.hoisted(() => ({ available: false }));
vi.mock('./agent-data-api', async importOriginal => ({
    ...await importOriginal<typeof import('./agent-data-api')>(),
    getAgentDataSettings: async () => ({ secrets_available: secretSettings.available }),
}));
vi.mock('@/services/hooks/userController/useGetCurrentUser', () => ({
    useGetCurrentUser: () => ({ data: { data: account } }),
}));
vi.mock('@/services/hooks/connectionController/useListConnections', () => ({
    useListConnections: () => ({ data: connections }),
}));
const provider = vi.hoisted(() => ({ model: 'configured' as string | null, api_key_set: true }));
const useGetModelProviderMock = vi.hoisted(() => vi.fn((_options?: unknown) => ({
    isSuccess: true,
    data: { data: { active: provider, profiles: { revision: '1', active_profile_id: null, profiles: [] } } },
})));
vi.mock('@/services/hooks/modelProviderController/useGetModelProvider', () => ({
    useGetModelProvider: useGetModelProviderMock,
}));
vi.mock('@/services/hooks/systemController/useQueryServerInfo', () => ({
    useQueryServerInfo: () => ({ data: { data: { ai_agent: {
        turn_stream: true, capability_inventory: true, full_session_snapshot: true,
        permission_decision: true, approval_delegation: true, grant_revoke: true,
        background_task_cancel: true, object_context: true, exec_pty: true, device_settings: true,
    } } } }),
}));
afterEach(() => {
    listeners.clear(); secretSettings.available = false; resetAgentSecretsAvailability(); sessionStorage.clear();
    vi.unstubAllGlobals(); localStorage.clear(); signaling.sendMessage.mockClear(); useGetModelProviderMock.mockClear(); connections.data = []; selections.clear();
});

it.each(['new', 'existing', 'deleted'])('sends a text-only desktop input through the existing connection (%s)', async mode => {
    const key = 'ai-agent-conversation:stable';
    if (mode !== 'new') localStorage.setItem(key, 'saved');
    vi.stubGlobal('matchMedia', () => Object.assign(new EventTarget(), { matches: false }));
    vi.stubGlobal('fetch', vi.fn(async (url: string) => ({ ok: true, json: async () => {
        if (url.endsWith('/control')) return { success: true, code: deskErrorCodeEnum.SUCCESS, data: {
            execution_scope: 'explain_only', mode_revision: 4, control_revision: 8, paused: false,
        } };
        if (url.includes('/requests?')) return { success: true, data: { sessionId: 'old', items: [] } };
        if (mode === 'deleted') return { success: false, code: deskErrorCodeEnum.PERMISSION_ERROR, data: null };
        return { success: true, code: deskErrorCodeEnum.SUCCESS, data: {
            ...fullSnapshotSections(), sessionId: 'original', seq: 1, inputRevision: 2, controlRevision: 1,
            mainStopped: false, active: false, messages: [], subagents: { subagents: [], parent_session_id: null, subagent_id: null },
        } };
    } })));
    const sendMessage = vi.fn().mockReturnValue('embedded');
    const desktop = {
        signaling: { ...signaling, controllerConnectionId: 'controller', sendMessage }, connectionEpoch: 'epoch',
        videoRef: { current: null }, remoteStream: null, videoSource: 'screen', videoReady: false,
        controls: { current: document.createElement('div') }, open: true, minimized: false,
        remoteMicActive: false, onExpand: vi.fn(), onAnnotations: vi.fn(),
    } as unknown as import('./desktop-assistance/use-desktop-control').AgentDesktop;
    render(<QueryClientProvider client={new QueryClient()}><MemoryRouter>
        <AiAgentWorkspace deskId="desk" stableDeviceId="stable" desktop={desktop} agentEnabled
            featureProfile={{ schema_version: 1, turn_stream: true, capability_inventory: true, full_session_snapshot: true,
                permission_decision: true, approval_delegation: true, grant_revoke: true,
                background_task_cancel: true, object_context: true, exec_pty: true, device_settings: true }} />
    </MemoryRouter></QueryClientProvider>);
    act(() => listeners.forEach(listener => listener({
        request_id: 'embedded', signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED,
        response_state: { error_code: 0, message: '' },
        signaling_data: { target: { target_id: 'desktop' } },
    })));
    const input = screen.getByRole('textbox');
    await waitFor(() => expect(input).toBeEnabled());
    fireEvent.change(input, { target: { value: 'Explain' } });
    const send = screen.getByRole('button', { name: 'Send' });
    await waitFor(() => expect(send).toBeEnabled());
    expect(screen.getByRole('button', { name: 'Attach current frame' })).toBeDisabled();
    fireEvent.click(send);
    expect(signaling.sendMessage).not.toHaveBeenCalled();
    const asks = sendMessage.mock.calls.filter(([type]) => type === SIGNALING_TYPE_CODE_ASK_AI_AGENT);
    expect(asks).toHaveLength(1);
    expect(asks[0][1]).toMatchObject({ question: 'Explain', conversation_id: localStorage.getItem(key),
        desktop: { controller_connection_id: 'controller', connection_epoch: 'epoch', execution_scope: 'explain_only',
            mode_revision: 4, control_revision: 8 } });
    expect(asks[0][1].desktop).not.toHaveProperty('frame_ref_id');
    expect(asks[0][1].conversation_id === 'saved').toBe(mode === 'existing');
});

it('keeps the terminal socket and draft alive when opening agent pages under the console basename', async () => {
    const open = vi.fn().mockReturnValue(null);
    const close = vi.fn();
    const sockets: TerminalSocket[] = [];
    class TerminalSocket {
        static OPEN = 1;
        readyState = 1;
        onopen?: () => void;
        onmessage?: (event: { data: string }) => void;
        constructor() { sockets.push(this); }
        send = vi.fn((_frame: string) => {});
        close = close;
    }
    vi.stubGlobal('WebSocket', TerminalSocket);
    vi.stubGlobal('open', open);
    vi.stubGlobal('matchMedia', () => Object.assign(new EventTarget(), { matches: false }));
    localStorage.setItem('ai-agent-conversation:stable', 'original');
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ success: true, data: {
        ...fullSnapshotSections(), sessionId: 'original', seq: 1, inputRevision: 2, controlRevision: 1,
        mainStopped: false, active: false, messages: [], subagents: { subagents: [], parent_session_id: null, subagent_id: null },
    } }) }));
    const connection = { peer: { display_name: 'Desktop' }, requester_is_owner: true, ai_agent_settings: { enabled: true } } as ConnectionModel;
    const view = render(<QueryClientProvider client={new QueryClient()}>
        <MemoryRouter basename="/console" initialEntries={['/console/terminal']}>
            <Routes><Route path="/terminal" element={
                <DeviceTargetProvider value={{ kind: 'device', connectionId: 'desk', deviceId: 'stable', connection,
                    path: () => '/terminal', basePath: '/terminal', exitPath: '/', assertCurrent: async () => {}, refresh: async () => {},
                    resolution: { status: 'persistent', connection, deviceKey: 'stable' } }}>
                    <TerminalView connectionId="desk" deviceId="stable" command="bash" onClose={vi.fn()} />
                </DeviceTargetProvider>
            } /></Routes>
        </MemoryRouter>
    </QueryClientProvider>);
    await waitFor(() => expect(sockets).toHaveLength(1));
    act(() => {
        sockets[0].onopen?.();
        sockets[0].onmessage?.({ data: JSON.stringify({ signaling_type: 10013 }) });
    });
    fireEvent.click(screen.getByRole('button', { name: 'Terminal AI Agent' }));
    const draft = await screen.findByRole('textbox');
    await waitFor(() => expect(draft).toBeEnabled());
    fireEvent.change(draft, { target: { value: 'Keep this draft' } });
    for (const [label, path] of [
        ['Personalization', '/ai-agent/personalization'],
        ['My skills', '/ai-agent/skills'],
        ['Schedule this conversation', '/schedules?resume_conversation=original&resume_device=stable&resume_revision=2'],
    ]) {
        fireEvent.keyDown(screen.getByRole('button', { name: 'Conversation actions' }), { key: 'Enter' });
        fireEvent.click(await screen.findByRole('menuitem', { name: label }));
        expect(open).toHaveBeenLastCalledWith('/console' + path, '_blank', 'noopener,noreferrer');
        expect(screen.getByRole('textbox')).toHaveValue('Keep this draft');
        expect(close).not.toHaveBeenCalled();
        expect(sockets).toHaveLength(1);
    }
    fireEvent.focus(window);
    fireEvent.click(screen.getByRole('button', { name: 'Close Terminal AI Agent' }));
    act(() => terminalInput('pwd\r'));
    expect(JSON.parse(sockets[0].send.mock.calls.at(-1)![0])).toMatchObject({
        signaling_type: 10008, to_connection_id: 'desk', signaling_data: { content: 'pwd\r' },
    });
    view.unmount();
    expect(close).toHaveBeenCalledOnce();
});

it.each(['include', 'exclude', 'other-desktop', 'unsupported', 'deleted'])('selects terminal output inside the fixed-device composer (%s)', async mode => {
    const key = 'ai-agent-conversation:stable';
    if (mode === 'deleted') localStorage.setItem(key, 'deleted-conversation');
    vi.stubGlobal('fetch', vi.fn(async (url: string) => ({ ok: true, json: async () => {
        if (mode !== 'deleted') return {};
        if (url.includes('/requests?')) return { success: true, data: { sessionId: 'old', items: [] } };
        return { success: false, code: deskErrorCodeEnum.PERMISSION_ERROR, data: null };
    } })));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    const ref = { object_kind: 'terminal_output' as const, token: 'ref-A', snapshot_id: 'a' };
    const toggle = vi.fn();
    const view = (included: boolean) => <AiAgentWorkspace deskId="desk" stableDeviceId="stable" agentEnabled
        featureProfile={{ schema_version: 1, turn_stream: true, capability_inventory: true, full_session_snapshot: true,
            permission_decision: true, approval_delegation: true, grant_revoke: true,
            background_task_cancel: true, object_context: mode !== 'unsupported', exec_pty: true, device_settings: true }}
        terminal={{ visible: true, available: true, output: () => ref, targetId: 'desktop', included, toggle }} />;
    const { rerender } = render(view(true), { wrapper: ({ children }) =>
        <QueryClientProvider client={new QueryClient()}><MemoryRouter>{children}</MemoryRouter></QueryClientProvider> });
    act(() => listeners.forEach(listener => listener({
        request_id: 'personal-request', signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED,
        signaling_data: { target: { target_id: mode === 'other-desktop' ? 'elsewhere' : 'desktop' } },
        response_state: { error_code: 0, message: '' },
    })));
    if (mode === 'other-desktop' || mode === 'unsupported') {
        expect(screen.getByText('No terminal output available')).toBeInTheDocument();
    } else {
        const chip = screen.getByRole('button', { name: 'Current terminal output' });
        expect(chip).toHaveAttribute('aria-pressed', 'true');
        if (mode === 'exclude') {
            fireEvent.click(chip);
            expect(toggle).toHaveBeenCalledOnce();
            rerender(view(false));
        }
    }
    const asks = () => signaling.sendMessage.mock.calls.filter(([type]) => type === SIGNALING_TYPE_CODE_ASK_AI_AGENT);
    expect(asks()).toHaveLength(0);
    if (mode === 'deleted') await waitFor(() => expect(localStorage.getItem(key)).toBeNull());
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Explain this output' } });
    const send = screen.getByRole('button', { name: 'Send' });
    await waitFor(() => expect(send).toBeEnabled());
    fireEvent.click(send);
    expect(asks()).toHaveLength(1);
    const [, input, desk] = asks()[0];
    expect(desk).toBe('desk');
    expect(input.question).toBe('Explain this output');
    if (mode === 'deleted') {
        expect(input.conversation_id).not.toBe('deleted-conversation');
        expect(input.conversation_id).toBeTruthy();
        expect(localStorage.getItem(key)).toBe(input.conversation_id);
    }
    if (mode === 'include' || mode === 'deleted') expect(input.terminal_output_ref).toEqual(ref);
    else expect(input).not.toHaveProperty('terminal_output_ref');
});

it('opens the agent for the selected online device', () => {
    render(<MemoryRouter><AiAgentConversationChoices
        devices={[{ connectionId: 'desk-1', deviceId: 'stable-device', name: 'Office Mac', description: 'macOS' }]}
        loading={false}
        error={false}
        refreshing={false}
        onRefresh={() => {}}
    /></MemoryRouter>);

    expect(screen.getByText('Office Mac')).toBeInTheDocument();
    expect(screen.getByRole('link', { name: /Open AI Agent/ }))
        .toHaveAttribute('href', '/desk/device/stable-device/agent');
});

it.each([null, 7])('opens and sends a personal conversation from an empty device list (account %s)', userId => {
    account.user_id = userId;
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({}) }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(<QueryClientProvider client={new QueryClient()}><MemoryRouter initialEntries={['/ai-agent/conversations']}>
        <Routes>
            <Route path="/ai-agent/conversations" element={<AiAgentConversationChoices personalEnabled
                devices={[]} loading={false} error={false} refreshing={false} onRefresh={() => {}} />} />
            <Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} />
        </Routes>
    </MemoryRouter></QueryClientProvider>);

    fireEvent.click(screen.getByRole('link', { name: 'Multi-device conversation' }));
    expect(signaling.sendMessage).not.toHaveBeenCalled();
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Summarize this idea' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    expect(signaling.sendMessage).toHaveBeenCalledExactlyOnceWith(SIGNALING_TYPE_CODE_ASK_AI_AGENT,
        expect.objectContaining({ question: 'Summarize this idea', intent: { kind: 'queue' } }), undefined, expect.any(String));
    expect(localStorage.getItem(`ai-agent-conversation:personal:${userId ?? 'owner'}`)).toBeTruthy();
});

it('restores the server selection in the same conversation on another client', async () => {
    connections.data = [
        { device_id: 'mac-ref', connection_id: 'mac-live', peer: { display_name: 'Office Mac', operation_system: 'Mac' }, ai_agent_settings: { enabled: true } },
        { device_id: 'linux-ref', connection_id: 'linux-live', peer: { display_name: 'Linux test', operation_system: 'Linux' }, ai_agent_settings: { enabled: true } },
        { device_id: 'disabled-ref', connection_id: 'disabled-live', peer: { display_name: 'Disabled PC', operation_system: 'Windows' }, ai_agent_settings: { enabled: false } },
    ];
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({
        success: true, data: {
            ...fullSnapshotSections(), sessionId: 'session', seq: 0, inputRevision: 0, controlRevision: 1, mainStopped: false, messages: [],
            subagents: { subagents: [], parent_session_id: null, subagent_id: null },
        },
    }) }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    const openConversation = (id?: string) => render(<QueryClientProvider client={new QueryClient()}><MemoryRouter
        initialEntries={[`/ai-agent/conversation${id ? `?conversation=${id}` : ''}`]}>
        <Routes><Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} /></Routes>
    </MemoryRouter></QueryClientProvider>);
    const initial = openConversation();

    fireEvent.keyDown(screen.getByRole('button', { name: 'Devices' }), { key: 'Enter' });
    const mac = screen.getByRole('menuitemcheckbox', { name: /Office Mac/ });
    const linux = screen.getByRole('menuitemcheckbox', { name: /Linux test/ });
    expect(screen.queryByRole('menuitemcheckbox', { name: /Disabled PC/ })).toBeNull();
    fireEvent.click(mac);
    await waitFor(() => expect(mac).toHaveAttribute('aria-checked', 'true'));
    fireEvent.click(linux);
    await waitFor(() => expect(linux).toHaveAttribute('aria-checked', 'true'));
    const [conversation] = selections.keys();
    initial.unmount();
    localStorage.clear();

    const reopened = openConversation(conversation);
    const restored = await screen.findByRole('button', { name: /^Devices\s*2$/ });
    await waitFor(() => expect(restored).toBeEnabled());
    fireEvent.keyDown(restored, { key: 'Enter' });
    expect(screen.getByRole('menuitemcheckbox', { name: /Office Mac/ })).toHaveAttribute('aria-checked', 'true');
    const restoredLinux = screen.getByRole('menuitemcheckbox', { name: /Linux test/ });
    expect(restoredLinux).toHaveAttribute('aria-checked', 'true');
    fireEvent.click(restoredLinux);
    await waitFor(() => expect(restoredLinux).toHaveAttribute('aria-checked', 'false'));
    reopened.unmount();

    const separate = openConversation('different-conversation');
    const empty = await screen.findByRole('button', { name: 'Devices' });
    await waitFor(() => expect(empty).toBeEnabled());
    fireEvent.keyDown(empty, { key: 'Enter' });
    expect(screen.getByRole('menuitemcheckbox', { name: /Office Mac/ })).toHaveAttribute('aria-checked', 'false');
    separate.unmount();

    openConversation(conversation);
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Compare these devices' } });
    await waitFor(() => expect(screen.getByRole('button', { name: 'Send' })).toBeEnabled());
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    // Capability lookups for the selected devices are separate requests; exactly one ask is sent.
    const asks = vi.mocked(signaling.sendMessage).mock.calls
        .filter(([type]) => type === SIGNALING_TYPE_CODE_ASK_AI_AGENT);
    expect(asks).toEqual([[SIGNALING_TYPE_CODE_ASK_AI_AGENT,
        expect.objectContaining({ question: 'Compare these devices', target_refs: ['mac-ref'] }),
        undefined, expect.any(String)]]);
});

it('keeps every owner question and its send button in the scrollable conversation', async () => {
    const session = 'mobile-questions';
    const questions = Array.from({ length: 5 }, (_, i) => ({
        question: `Question ${i + 1}?`, options: ['First option', 'Second option', 'Third option'],
    }));
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({
        success: true, data: {
            ...fullSnapshotSections(), sessionId: session, seq: 1, inputRevision: 1, controlRevision: 1, mainStopped: false, messages: [],
            approvalModelReadiness: { available: true },
            decisionPause: { kind: 'owner_question', awaitingOwner: true, requestId: 'wait', toolCallId: 'call',
                ownerQuestion: { waitId: 'wait', prompt: { kind: 'questions', questions } } },
            subagents: { subagents: [], parent_session_id: null, subagent_id: null },
        },
    }) }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(<QueryClientProvider client={new QueryClient()}><MemoryRouter initialEntries={[`/ai-agent/conversation?conversation=${session}`]}>
        <Routes><Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} /></Routes>
    </MemoryRouter></QueryClientProvider>);

    const last = await screen.findByRole('group', { name: 'Question 5?' });
    const scroller = screen.getByTestId('agent-scroll-area');
    expect(scroller).toContainElement(last);
    for (const question of questions) {
        const group = within(scroller).getByRole('group', { name: question.question });
        fireEvent.click(within(group).getByRole('button', { name: 'First option' }));
    }
    expect(within(scroller).getByRole('button', { name: 'Send' })).toBeEnabled();
});

it('shows a settled owner question as waiting until the server resumes the turn', async () => {
    let active = false;
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({
        success: true, data: {
            ...fullSnapshotSections(), sessionId: 'answered', seq: active ? 2 : 1, inputRevision: 1,
            controlRevision: 1, mainStopped: false, messages: [], active,
            decisionPause: active ? null : { kind: 'owner_question', awaitingOwner: false, requestId: 'wait', toolCallId: 'call' },
            subagents: { subagents: [], parent_session_id: null, subagent_id: null },
        },
    }) }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(<QueryClientProvider client={new QueryClient()}><MemoryRouter initialEntries={['/ai-agent/conversation?conversation=answered']}>
        <Routes><Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} /></Routes>
    </MemoryRouter></QueryClientProvider>);

    const waiting = await screen.findByText('Waiting for the conversation to resume.');
    expect(waiting).toHaveAttribute('role', 'status');
    active = true;
    fireEvent(document, new Event('visibilitychange'));
    await waitFor(() => expect(waiting).not.toBeInTheDocument());
});

it('points to the model settings while no model is configured', () => {
    provider.api_key_set = false;
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({}) }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    try {
        render(<QueryClientProvider client={new QueryClient()}><MemoryRouter initialEntries={['/ai-agent/conversation']}>
            <Routes><Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} /></Routes>
        </MemoryRouter></QueryClientProvider>);

        expect(screen.getByRole('textbox')).toBeDisabled();
        expect(screen.getByText(/No AI model is configured yet/)).toHaveAttribute('role', 'status');
        expect(screen.getByRole('link', { name: 'Configure' })).toHaveAttribute('href', '/system/ai-model');
        expect(screen.getByRole('link', { name: 'Configure' })).not.toHaveAttribute('target');
    } finally {
        provider.api_key_set = true;
    }
});

it('opens model settings in the terminal session browser instead of handing the link to the system opener', () => {
    const open = vi.fn().mockReturnValue(null);
    vi.stubGlobal('open', open);
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({}) }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    provider.api_key_set = false;
    try {
        render(<QueryClientProvider client={new QueryClient()}><MemoryRouter>
            <AiAgentWorkspace deskId="desk" stableDeviceId="stable" agentEnabled
                featureProfile={{ schema_version: 1, turn_stream: true, capability_inventory: true, full_session_snapshot: true,
                    permission_decision: true, approval_delegation: true, grant_revoke: true,
                    background_task_cancel: true, object_context: true, exec_pty: true, device_settings: true }}
                terminal={{ visible: true, available: false, output: () => undefined, included: true, toggle: vi.fn() }} />
        </MemoryRouter></QueryClientProvider>);
        const link = screen.getByRole('link', { name: 'Configure' });
        expect(link).toHaveAttribute('target', '_blank');
        expect(fireEvent.click(link)).toBe(false);
        expect(open).toHaveBeenCalledWith(window.location.origin + '/system/ai-model', '_blank', 'noopener,noreferrer');
        expect(link).toBeInTheDocument();
    } finally {
        provider.api_key_set = true;
    }
});

it('inserts a secret in the composer and sends it as a numbered marker without storing its value', async () => {
    account.user_id = 9;
    secretSettings.available = true;
    resetAgentSecretsAvailability();
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({}) }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(<QueryClientProvider client={new QueryClient()}><MemoryRouter initialEntries={['/ai-agent/conversation']}>
        <Routes><Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} /></Routes>
    </MemoryRouter></QueryClientProvider>);
    const composer = screen.getByRole('textbox') as HTMLTextAreaElement;
    fireEvent.change(composer, { target: { value: 'Log in to the router with ' } });
    composer.setSelectionRange(composer.value.length, composer.value.length);
    fireEvent.click(await screen.findByRole('button', { name: 'Insert secret' }));
    fireEvent.change(screen.getByLabelText('Secret value'), { target: { value: 'router pass' } });
    fireEvent.click(screen.getByRole('button', { name: 'Insert' }));
    await waitFor(() => expect(screen.queryByLabelText('Secret value')).not.toBeInTheDocument());
    expect(composer).toHaveValue('Log in to the router with <secret:in1>');
    expect(screen.getByTestId('secret-highlights')).toHaveTextContent('<secret:in1>');
    expect(Object.values({ ...sessionStorage }).join('\n')).toContain('<secret:in1>');
    expect(Object.values({ ...sessionStorage }).join('\n')).not.toContain('router pass');
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    expect(signaling.sendMessage).toHaveBeenCalledExactlyOnceWith(SIGNALING_TYPE_CODE_ASK_AI_AGENT,
        expect.objectContaining({ question: 'Log in to the router with <secret:in1>', secret_inputs: ['router pass'] }),
        undefined, expect.any(String));
});

it('offers no secret insertion when the host cannot store secrets', async () => {
    account.user_id = 9;
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({}) }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(<QueryClientProvider client={new QueryClient()}><MemoryRouter initialEntries={['/ai-agent/conversation']}>
        <Routes><Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} /></Routes>
    </MemoryRouter></QueryClientProvider>);
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Plain text' } });
    await waitFor(() => expect(screen.getByRole('button', { name: 'Send' })).toBeEnabled());
    expect(screen.queryByRole('button', { name: 'Insert secret' })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    expect(signaling.sendMessage.mock.calls[0][1]).not.toHaveProperty('secret_inputs');
});

it.each([false, true])('applies an adjustment confirmation only to the submitted draft generation (retyped %s)', async retyped => {
    const target = { anchor: 'a', inputRevision: 1, controlRevision: 1, phaseVersion: 8 };
    const data = { ...fullSnapshotSections(), sessionId: 'session', requestId: 'a', seq: 1, active: true, inputRevision: 1,
        controlRevision: 1, mainStopped: false, messages: [], steerTarget: target,
        subagents: { subagents: [], parent_session_id: null, subagent_id: null } };
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true, json: async () => ({ success: true, data }) }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(<QueryClientProvider client={new QueryClient()}><MemoryRouter initialEntries={['/ai-agent/conversation?conversation=work']}>
        <Routes><Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} /></Routes>
    </MemoryRouter></QueryClientProvider>);
    const input = await screen.findByRole('textbox');
    await screen.findByRole('button', { name: 'Queue message' });
    fireEvent.change(input, { target: { value: 'Keep working' } });
    fireEvent.keyDown(screen.getByRole('button', { name: 'Send mode' }), { key: 'Enter' });
    expect(await screen.findByRole('menuitemradio', { name: 'Queue message', checked: true })).toBeEnabled();
    fireEvent.click(screen.getByRole('menuitemradio', { name: 'Adjust now', checked: false }));
    const send = screen.getByRole('button', { name: 'Adjust now' });
    expect(send).toBeEnabled();
    fireEvent.click(send);
    const submission = signaling.sendMessage.mock.calls.find(([type]) => type === SIGNALING_TYPE_CODE_ASK_AI_AGENT)!;
    expect(submission[1]).toMatchObject({ intent: { kind: 'steer', expected: target } });
    if (retyped) {
        fireEvent.change(input, { target: { value: 'Another instruction' } });
        fireEvent.change(input, { target: { value: 'Keep working' } });
    }
    await act(async () => listeners.forEach(notify => notify({ request_id: 'personal-request',
        signaling_type: SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
        signaling_data: { request_id: 'personal-request', seq: 1, kind: 'status', status: 'accepted',
            main_request_id: 'b', main_request_session_id: 'session', input_revision: 2,
            client_message_id: submission[1].client_message_id } })));
    expect(input).toHaveValue(retyped ? 'Keep working' : '');
});

it('moves only the selected queued message into a resumed task and leaves the draft intact', async () => {
    const target = { anchor: 'proposal-resume', inputRevision: 1, controlRevision: 1, phaseVersion: 8 };
    const mainRequests = ['First', 'Second'].map((question, i) => ({
        question, requestId: 'r' + i, clientMessageId: 'm' + i, acceptedAtMs: i + 1, state: 'queued', canSteer: true,
    }));
    const snapshot = { ...fullSnapshotSections(), sessionId: 'session', requestId: 'a', seq: 1, active: true,
        controlRevision: 1, inputRevision: 1, mainStopped: false, messages: [] as { id: string; role: string; text: string }[],
        mainRequests, steerTarget: target,
        subagents: { subagents: [], parent_session_id: null, subagent_id: null } };
    const submitted = vi.fn();
    vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
        if (url.endsWith('/requests/steer')) {
            submitted(JSON.parse(String(init?.body)));
            const selected = snapshot.mainRequests[1];
            snapshot.mainRequests = snapshot.mainRequests.slice(0, 1);
            snapshot.messages = [{ id: selected.clientMessageId, role: 'user', text: selected.question }];
            const data = { ...selected, state: 'activated', inputRevision: 2, steerTarget: target, steeringHeadId: 'r1' };
            snapshot.seq++;
            snapshot.inputRevision++;
            return { ok: true, json: async () => ({ success: true, data }) };
        }
        return { ok: true, json: async () => ({ success: true, data: snapshot }) };
    }));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(<QueryClientProvider client={new QueryClient()}><MemoryRouter initialEntries={['/ai-agent/conversation?conversation=work']}>
        <Routes><Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} /></Routes>
    </MemoryRouter></QueryClientProvider>);
    const queue = within(await screen.findByTestId('agent-queued-messages'));
    const input = screen.getByRole('textbox');
    fireEvent.change(input, { target: { value: 'Separate draft' } });
    const actions = queue.getAllByRole('button', { name: 'Adjust now' });
    expect(actions).toHaveLength(2);
    fireEvent.click(actions[1]);
    await waitFor(() => expect(queue.getAllByRole('listitem')).toHaveLength(1));
    expect(submitted).toHaveBeenCalledExactlyOnceWith({ session: 'session', requestId: 'r1', expected: target });
    expect(queue.getByText('First')).toBeVisible();
    expect(queue.queryByText('Second')).toBeNull();
    expect(await screen.findByText('Second')).toBeVisible();
    expect(input).toHaveValue('Separate draft');
});

it('uses injected AgentReadinessContext and disables local provider query', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => ({ success: true, data: { conversations: [] } }) })));
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(
        <QueryClientProvider client={new QueryClient()}>
            <AgentReadinessContext.Provider value={{
                isPending: false,
                ready: false,
                message: 'Platform safety model is not configured.',
                action: { label: 'Open model settings', to: '/admin/model-providers' },
            }}>
                <MemoryRouter initialEntries={['/ai-agent/conversation?conversation=work']}>
                    <Routes><Route path="/ai-agent/conversation" element={<PersonalAiAgentPage />} /></Routes>
                </MemoryRouter>
            </AgentReadinessContext.Provider>
        </QueryClientProvider>,
    );
    expect(await screen.findByText('Platform safety model is not configured.')).toBeVisible();
    const link = screen.getByRole('link', { name: 'Open model settings' });
    expect(link).toHaveAttribute('href', '/admin/model-providers');
    expect(screen.getByRole('textbox')).toBeDisabled();
    expect(useGetModelProviderMock).toHaveBeenCalled();
    expect(useGetModelProviderMock.mock.calls.every(([opts]) =>
        (opts as { query?: { enabled?: boolean } } | undefined)?.query?.enabled === false,
    )).toBe(true);
});
