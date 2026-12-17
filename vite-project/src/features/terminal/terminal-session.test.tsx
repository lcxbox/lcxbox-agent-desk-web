import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { useState } from 'react';
import { deskErrorCodeEnum } from '@/services/types';
import type { SignalingSubscriber } from '../desk/use-desk-signaling';
import { SIGNALING_TYPE_CODE_GENERATE_TERMINAL_COMPLETIONS, SIGNALING_TYPE_CODE_TERMINAL_COMPLETIONS_GENERATED, SIGNALING_TYPE_CODE_ASK_AI_AGENT } from '../desk/constants';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// Stable like the real hook, so effects keyed on `t` do not re-run every render.
const translation = { t: (key: string, options?: { letter?: string }) => options?.letter ? 'Ctrl+' + options.letter : key, i18n: { language: 'en-US' } };
vi.mock('react-i18next', () => ({
    useTranslation: () => translation,
}));

const modes = { applicationCursorKeysMode: false };
const focus = vi.fn();
let typeIntoTerminal: ((data: string) => void) | null = null;
let terminalKeyHandler: ((event: KeyboardEvent) => boolean) | null = null;
vi.mock('@xterm/xterm', () => ({
    Terminal: class {
        cols = 80;
        rows = 24;
        loadAddon() {}
        open() {}
        write() {}
        focus = focus;
        modes = modes;
        input(data: string) { typeIntoTerminal?.(data); }
        dispose() {}
        onData(handler: (data: string) => void) {
            typeIntoTerminal = handler;
        }
        onResize() {}
        attachCustomKeyEventHandler(handler: (event: KeyboardEvent) => boolean) {
            terminalKeyHandler = handler;
        }
    },
}));
vi.mock('@xterm/addon-fit', () => ({ FitAddon: class { fit() {} } }));
vi.mock('@xterm/addon-web-links', () => ({ WebLinksAddon: class {} }));
vi.mock('@xterm/xterm/css/xterm.css', () => ({}));

const sendMessage = vi.fn<(type: number, data: unknown) => string>(() => 'request-1');
const sampleOutput = vi.fn();
const handlers = new Set<SignalingSubscriber>();
const signaling = {
    subscribe(handler: SignalingSubscriber) {
        handlers.add(handler);
        return () => handlers.delete(handler);
    },
    sendMessage,
};
vi.mock('../desk/use-desk-signaling', async (importOriginal) => ({
    ...(await importOriginal<typeof import('../desk/use-desk-signaling')>()),
    useDeskSignaling: () => signaling,
}));
const profile = { turn_stream: true, capability_inventory: true, full_session_snapshot: true, object_context: true };
let enabled = true;
vi.mock('@/services/hooks/systemController/useQueryServerInfo', () => ({
    useQueryServerInfo: () => ({ data: { data: { ai_agent: profile } } }),
}));
vi.mock('../desk/ai-agent-page', () => ({
    AiAgentWorkspace: ({ terminal, deskId }: { terminal: {
        available: boolean; output: () => unknown; included: boolean; toggle: () => void;
    }; deskId: string }) => <>
        <input aria-label="Draft" />
        <button onClick={terminal.toggle} aria-pressed={terminal.included}>Include</button>
        <button onClick={() => sampleOutput(deskId, terminal.output())}>
            {terminal.available ? 'Output ready' : 'Output absent'}
        </button>
    </>,
}));

let requesterIsOwner: boolean | undefined;
// One stable target per test, as the real boundary memoizes it.
let target: object | null = null;
const assertCurrent = async () => {};
const refresh = async () => {};
vi.mock('@/features/desk/device-target-context', () => ({
    useOptionalDeviceTarget: () => {
        target ??= {
            connectionId: 'connection-1',
            connection: requesterIsOwner === undefined ? undefined : { requester_is_owner: requesterIsOwner, ai_agent_settings: { enabled } },
            assertCurrent,
            refresh,
        };
        return target;
    },
}));

import { TerminalView } from './terminal-session';

const AI_ENTRIES = [
    'pages.deskTerminal.completion.title',
    'pages.deskTerminal.agent.title',
];

const onClose = () => {};
function renderTerminal(orgId?: number) {
    return render(
        <TerminalView connectionId="connection-1" command="bash" orgId={orgId} onClose={onClose} />,
    );
}

class FakeSocket {
    static OPEN = 1;
    static last: FakeSocket | null = null;
    readyState = 1;
    sent: string[] = [];
    onopen: (() => void) | null = null;
    onmessage: ((event: { data: string }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;
    constructor() {
        FakeSocket.last = this;
    }
    send(data: string) {
        this.sent.push(data);
    }
    close() { this.readyState = 3; }
    input() {
        return this.sent.map(frame => JSON.parse(frame)).filter(frame => frame.signaling_type === 10008)
            .map(frame => {
                expect(frame.to_connection_id).toBe('connection-1');
                return frame.signaling_data.content;
            });
    }
}

/** Open the terminal socket, report the shell started, and type into it. */
async function typeAfterStart(text: string) {
    await act(async () => {
        vi.advanceTimersByTime(300);
        await Promise.resolve();
    });
    const socket = FakeSocket.last!;
    act(() => {
        socket.onopen?.();
        socket.onmessage?.({ data: JSON.stringify({ signaling_type: 10013 }) });
    });
    act(() => typeIntoTerminal?.(text));
    act(() => vi.advanceTimersByTime(1_000));
    return socket;
}

function completionAsks() {
    return sendMessage.mock.calls.filter(
        (call) => call[0] === SIGNALING_TYPE_CODE_GENERATE_TERMINAL_COMPLETIONS,
    );
}

describe('TerminalView AI entries', () => {
    const originalWebSocket = globalThis.WebSocket;
    beforeEach(() => {
        vi.useFakeTimers();
        sendMessage.mockClear();
        sampleOutput.mockClear();
        focus.mockClear();
        modes.applicationCursorKeysMode = false;
        requesterIsOwner = true;
        enabled = true;
        vi.stubGlobal('matchMedia', vi.fn(() => Object.assign(new EventTarget(), { matches: true })));
        vi.stubGlobal('fetch', vi.fn(async () => new Response(null, { status: 404 })));
        FakeSocket.last = null;
        typeIntoTerminal = null;
        terminalKeyHandler = null;
        target = null;
        globalThis.WebSocket = FakeSocket as unknown as typeof WebSocket;
    });
    afterEach(() => {
        globalThis.WebSocket = originalWebSocket;
        vi.useRealTimers();
        vi.unstubAllGlobals();
        localStorage.clear();
    });

    it('asks for AI completions as the owner types', async () => {
        requesterIsOwner = true;
        renderTerminal();
        const socket = await typeAfterStart('systemctl ');
        expect(socket.sent.some((frame) => frame.includes('systemctl '))).toBe(true);
        expect(completionAsks()).toHaveLength(1);
    });

    it('never asks for AI completions for a device the requester does not own', async () => {
        requesterIsOwner = false;
        renderTerminal();
        const socket = await typeAfterStart('systemctl ');
        // The keystrokes still reach the shell.
        expect(socket.sent.some((frame) => frame.includes('systemctl '))).toBe(true);
        expect(completionAsks()).toHaveLength(0);
    });

    it('accepts the ghost on Tab without moving focus out of the terminal', async () => {
        requesterIsOwner = true;
        renderTerminal();
        const socket = await typeAfterStart('git sta');
        // Modified Tab or IME composition must not accept the ghost.
        for (const ignored of [
            new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, cancelable: true }),
            new KeyboardEvent('keydown', { key: 'Tab', ctrlKey: true, cancelable: true }),
            new KeyboardEvent('keydown', { key: 'Tab', isComposing: true, cancelable: true }),
        ]) {
            expect(terminalKeyHandler!(ignored)).toBe(true);
            expect(ignored.defaultPrevented).toBe(false);
        }
        const tab = new KeyboardEvent('keydown', { key: 'Tab', cancelable: true });
        const repeat = new KeyboardEvent('keydown', { key: 'Tab', cancelable: true });
        let handled = true;
        let second = false;
        act(() => {
            handled = terminalKeyHandler!(tab);
            // A second keydown before React commits must not send the suffix twice.
            second = terminalKeyHandler!(repeat);
        });
        expect(handled).toBe(false);
        expect(tab.defaultPrevented).toBe(true);
        expect(second).toBe(true);
        expect(repeat.defaultPrevented).toBe(false);
        expect(socket.sent.filter((frame) => frame.includes('"content":"tus"'))).toHaveLength(1);
        // With no ghost left, Tab reaches the shell for its native completion.
        const next = new KeyboardEvent('keydown', { key: 'Tab', cancelable: true });
        expect(terminalKeyHandler!(next)).toBe(true);
        expect(next.defaultPrevented).toBe(false);
    });

    it('shows the shared agent and completion entries to the device owner', async () => {
        requesterIsOwner = true;
        renderTerminal();
        for (const key of AI_ENTRIES) {
            expect(screen.getByText(key)).toBeInTheDocument();
        }
        expect(fetch).toHaveBeenCalledWith('/api/my/ai/models', expect.anything());
        expect(screen.getAllByText('pages.deskTerminal.switchShell')[0]).toBeInTheDocument();
        await act(async () => {});
    });

    it.each([false, undefined])('hides every AI entry when the requester is not the owner (%s)', (owner) => {
        requesterIsOwner = owner;
        renderTerminal();
        for (const key of AI_ENTRIES) {
            expect(screen.queryByText(key)).not.toBeInTheDocument();
        }
        expect(fetch).not.toHaveBeenCalled();
        // The plain terminal stays available.
        expect(screen.getByText('pages.deskTerminal.switchShell')).toBeInTheDocument();
        expect(sendMessage).not.toHaveBeenCalled();
    });

    it('fits the intersection of the visible viewport and host without reconnecting', async () => {
        const visual = Object.assign(new EventTarget(), { offsetTop: 0, offsetLeft: 0, width: 800, height: 640 });
        vi.stubGlobal('visualViewport', visual);
        const { container } = renderTerminal();
        const ws = await typeAfterStart('git');
        const host = container.firstElementChild as HTMLElement;
        const surface = container.querySelector('.terminal-column')!.parentElement!;
        vi.spyOn(host, 'getBoundingClientRect').mockReturnValue(new DOMRect(16, 64, 768, 560));
        Object.assign(visual, { offsetTop: 90, offsetLeft: 24, width: 320, height: 180 });
        act(() => { visual.dispatchEvent(new Event('resize')); });
        expect(surface).toHaveStyle({ top: '26px', bottom: '354px', left: '8px', right: '440px' });
        Object.assign(visual, { offsetTop: 0, offsetLeft: 0, width: 800, height: 640 });
        act(() => { visual.dispatchEvent(new Event('scroll')); });
        expect(surface).toHaveStyle({ top: '0px', bottom: '0px', left: '0px', right: '0px' });
        await act(async () => { vi.advanceTimersByTime(500); });
        expect(FakeSocket.last).toBe(ws);
        expect(ws.readyState).toBe(1);
    });

    function click(key: string) {
        const label = 'pages.deskTerminal.' + key;
        if (key === 'more') fireEvent.click(screen.getByLabelText(label));
        else if (key === 'completion.acceptHint') fireEvent.click(screen.getByText(label, { selector: 'button' }));
        else fireEvent.click(screen.getByText(label));
    }

    it('uses the primary pointer, independent of width, and allows a manual override', async () => {
        const pointer = Object.assign(new EventTarget(), { matches: false });
        vi.stubGlobal('matchMedia', vi.fn((query: string) =>
            query === '(pointer: coarse)' ? pointer : Object.assign(new EventTarget(), { matches: true })));
        vi.stubGlobal('innerWidth', 320);
        renderTerminal();
        const ws = await typeAfterStart('echo');
        expect(screen.queryByText('Ctrl+C')).toBeNull();
        click('more');
        click('keys.title');
        expect(screen.getByText('Ctrl+C')).toBeInTheDocument();
        click('more');
        click('keys.title');
        expect(screen.queryByText('Ctrl+C')).toBeNull();
        vi.stubGlobal('innerWidth', 1180);
        act(() => {
            pointer.matches = true;
            pointer.dispatchEvent(new Event('change'));
        });
        expect(screen.getByText('Ctrl+C')).toBeInTheDocument();
        act(() => {
            pointer.matches = false;
            pointer.dispatchEvent(new Event('change'));
        });
        expect(screen.queryByText('Ctrl+C')).toBeNull();
        expect(ws.input()).toEqual(['echo']);
    });

    it('sends one control code per touch, never on press, swipe or cancel, including without AI', async () => {
        requesterIsOwner = false;
        renderTerminal();
        expect(screen.queryByText('Ctrl+C')).toBeNull();
        const ws = await typeAfterStart('中文');
        const interrupt = screen.getByText('Ctrl+C');
        fireEvent.pointerDown(interrupt);
        fireEvent.pointerMove(interrupt, { clientX: 125 });
        fireEvent.pointerCancel(interrupt);
        click('keys.ctrl');
        fireEvent.click(screen.getByLabelText('pages.deskTerminal.keys.cancel'));
        expect(ws.input()).toEqual(['中文']);
        fireEvent.click(interrupt);
        for (const letter of 'DZLHIJM') {
            click('keys.ctrl');
            fireEvent.click(screen.getByText(letter));
            expect(screen.queryByText(letter)).toBeNull();
        }
        click('keys.esc');
        for (const application of [false, true]) {
            modes.applicationCursorKeysMode = application;
            for (const direction of ['up', 'down', 'right', 'left']) {
                fireEvent.click(screen.getByLabelText('pages.deskTerminal.keys.' + direction));
            }
        }
        const paste = '\x1b[200~示例\rtext\x1b[201~';
        act(() => typeIntoTerminal?.(paste));
        expect(ws.input()).toEqual(['中文', '\x03', '\x04', '\x1a', '\x0c', '\b', '\t', '\n', '\r', '\x1b',
            '\x1b[A', '\x1b[B', '\x1b[C', '\x1b[D', '\x1bOA', '\x1bOB', '\x1bOC', '\x1bOD', paste]);
        expect(focus).toHaveBeenCalled();
        act(() => ws.onclose?.());
        expect(screen.queryByText('Ctrl+C')).toBeNull();
        expect(completionAsks()).toHaveLength(0);
    });

    it.each(['completion.accept', 'completion.acceptHint'])('accepts via %s once without Enter', async key => {
        renderTerminal();
        const ws = await typeAfterStart('git sta');
        click(key);
        click('completion.acceptHint');
        expect(ws.input()).toEqual(['git sta', 'tus', '\t']);
        expect(screen.queryByText('pages.deskTerminal.completion.accept')).toBeNull();
    });

    it('invalidates immediately on navigation and ignores late replies until a new line', async () => {
        renderTerminal();
        const ws = await typeAfterStart('git sta');
        act(() => {
            typeIntoTerminal?.('\x1b[D');
            expect(terminalKeyHandler!(new KeyboardEvent('keydown', { key: 'Tab' }))).toBe(true);
            typeIntoTerminal?.('xy');
            handlers.forEach(handler => handler({
                signaling_type: SIGNALING_TYPE_CODE_TERMINAL_COMPLETIONS_GENERATED,
                request_id: 'request-1',
                signaling_data: { request_id: 'request-1', completions: [{ completion: 'old' }] },
            }));
            vi.advanceTimersByTime(500);
        });
        expect(completionAsks()).toHaveLength(1);
        expect(screen.queryByText('pages.deskTerminal.completion.accept')).toBeNull();
        expect(ws.input()).toEqual(['git sta', '\x1b[D', 'xy']);
        act(() => typeIntoTerminal?.('\rgit sta'));
        click('keys.ctrl');
        fireEvent.click(screen.getByText('I'));
        expect(ws.input().at(-1)).toBe('\t');
        fireEvent.click(screen.getByText('Ctrl+C'));
        act(() => typeIntoTerminal?.('git sta'));
        click('completion.accept');
        expect(ws.input().at(-1)).toBe('tus');
    });

    it('drops pending completion when opening the agent or disabling assistance', async () => {
        renderTerminal();
        const ws = await typeAfterStart('git sta');
        click('agent.title');
        expect(ws.input()).toEqual(['git sta']);
        fireEvent.click(screen.getByLabelText('pages.deskTerminal.agent.close'));
        expect(focus).toHaveBeenCalled();
        expect(screen.queryByText('pages.deskTerminal.completion.accept')).toBeNull();
        act(() => typeIntoTerminal?.('\rgit sta'));
        click('completion.title');
        click('completion.acceptHint');
        act(() => vi.advanceTimersByTime(500));
        expect(ws.input().at(-1)).toBe('\t');
        expect(completionAsks()).toHaveLength(1);
    });

    it.each([undefined, 9])('loads the model before opening More and keeps it mounted for scope %s', async orgId => {
        localStorage.setItem('ai-agent-conversation:personal:1', 'shared');
        const url = orgId ? '/api/org/9/ai/models' : '/api/my/ai/models';
        let finishSave!: (value: Response) => void;
        const saving = new Promise<Response>(resolve => { finishSave = resolve; });
        const fetchModel = vi.fn(async (input: string, options?: RequestInit) => options?.method === 'PUT' ? saving : Response.json({
            success: true, data: input === url ? [
                { model_id: 1, role: 'completion', display_name: 'First' },
                { model_id: 7, role: 'completion', display_name: 'Preferred', is_current_preference: true },
            ] : null,
        }));
        vi.stubGlobal('fetch', fetchModel);
        renderTerminal(orgId);
        await typeAfterStart('git sta');
        expect(completionAsks()[0][1]).toMatchObject({ model_id: 7, org_id: orgId });
        const selector = screen.getByRole('combobox', { hidden: true });
        expect(selector.closest('[data-state="closed"].absolute')).not.toBeNull();
        click('more');
        expect(selector.closest('[data-state="open"].absolute')).not.toBeNull();
        expect(screen.queryByText('pages.deskTerminal.agent.addPersonal')).toBeNull();
        expect(screen.queryByText('pages.deskTerminal.agent.add')).toBeNull();
        expect(!!screen.queryByText('pages.deskTerminal.agent.title')).toBe(!orgId);
        fireEvent.keyDown(selector, { key: 'ArrowDown' });
        fireEvent.click(screen.getByRole('option', { name: /First/ }));
        expect(fetchModel).toHaveBeenCalledWith(url.replace('/models', '/model-preference'),
            expect.objectContaining({ method: 'PUT', body: JSON.stringify({ role: 'completion', model_id: 1 }) }));
        click('more');
        await act(async () => finishSave(Response.json({ success: true })));
        click('more');
        expect(screen.getByRole('combobox', { hidden: true })).toBe(selector);
        expect(selector).toHaveTextContent('First');
        act(() => { typeIntoTerminal?.('t'); vi.advanceTimersByTime(500); });
        expect(completionAsks().at(-1)?.[1]).toMatchObject({ model_id: 1, org_id: orgId });
        expect(fetchModel.mock.calls.filter(([path]) => path === url)).toHaveLength(1);
    });

    it('retains completion when the device agent is disabled', async () => {
        enabled = false;
        renderTerminal();
        expect(screen.queryByText('pages.deskTerminal.agent.title')).toBeNull();
        await typeAfterStart('git sta');
        expect(completionAsks()).toHaveLength(1);
    });

    it('uses only the latest output, clears unreferenced frames and expires the snapshot', async () => {
        renderTerminal();
        const ws = await typeAfterStart('git sta');
        expect(JSON.stringify(completionAsks()[0][1])).not.toContain('model_id');
        function output(token?: string) {
            const ref = token ? { token, object_kind: 'terminal_output', snapshot_id: 's-' + token,
                expires_at: new Date(Date.now() + 1000).toISOString() } : undefined;
            act(() => ws.onmessage?.({ data: JSON.stringify({
                signaling_type: 10011, signaling_data: {
                    content: 'private', agent_object_ref: ref && { ...ref, unexpected: 'private' },
                },
            }) }));
            return ref;
        }
        output('a');
        click('agent.title');
        expect(sendMessage.mock.calls.filter(call => call[0] === SIGNALING_TYPE_CODE_ASK_AI_AGENT)).toHaveLength(0);
        const latest = output('b');
        fireEvent.click(screen.getByText('Output ready'));
        expect(sampleOutput).toHaveBeenLastCalledWith('connection-1', latest);
        output();
        fireEvent.click(screen.getByText('Output absent'));
        expect(sampleOutput).toHaveBeenLastCalledWith('connection-1', undefined);
        output('c');
        act(() => vi.advanceTimersByTime(1001));
        expect(screen.getByText('Output absent')).toBeInTheDocument();
        output('d');
        ws.close();
        act(() => ws.onclose?.());
        output('after-close');
        expect(screen.getByText('Output absent')).toBeInTheDocument();
    });

    it('isolates output between two terminals on the same device', async () => {
        const open = async () => {
            const view = within(renderTerminal().container);
            const socket = await typeAfterStart('');
            fireEvent.click(view.getByText('pages.deskTerminal.agent.title'));
            const write = (token: string) => act(() => socket.onmessage?.({ data: JSON.stringify({
                signaling_type: 10011, signaling_data: {
                    content: 'private',
                    agent_object_ref: { token, object_kind: 'terminal_output', snapshot_id: token,
                        expires_at: new Date(Date.now() + 60_000).toISOString() },
                },
            }) }));
            return { write, read: () => fireEvent.click(view.getByText('Output ready')) };
        };
        const first = await open();
        const second = await open();
        first.write('A');
        second.write('B');
        first.write('C');
        second.read();
        first.read();
        expect(sampleOutput.mock.calls.map(([, ref]) => ref.token)).toEqual(['B', 'C']);
    });

    it('keeps the draft and terminal alive while hidden, resetting output opt-in on reopen', async () => {
        renderTerminal();
        const ws = await typeAfterStart('git');
        click('agent.title');
        fireEvent.change(screen.getByLabelText('Draft'), { target: { value: 'unfinished' } });
        fireEvent.click(screen.getByText('Include'));
        expect(screen.getByText('Include')).toHaveAttribute('aria-pressed', 'false');
        fireEvent.click(screen.getByLabelText('pages.deskTerminal.agent.close'));
        expect(screen.getByLabelText('Draft')).not.toBeVisible();
        fireEvent.click(screen.getByRole('button', { name: 'pages.deskTerminal.agent.title' }));
        expect(screen.getByDisplayValue('unfinished')).toBeVisible();
        expect(screen.getByText('Include')).toHaveAttribute('aria-pressed', 'true');
        expect(FakeSocket.last).toBe(ws);
        expect(ws.readyState).toBe(1);
        expect(ws.input()).toEqual(['git']);
    });

    it.each([deskErrorCodeEnum.SUCCESS, deskErrorCodeEnum.PERMISSION_ERROR,
        deskErrorCodeEnum.SESSION_SELECTION_REQUIRED, deskErrorCodeEnum.ACTION_NEED_RETRY])(
        'switches shells without leaving retries or a live connection for status %s', async error_code => {
            requesterIsOwner = false;
            function Launcher() {
                const [active, setActive] = useState(true);
                return active ? <TerminalView connectionId="connection-1" command="bash" onClose={() => setActive(false)} />
                    : <div>Shell list</div>;
            }
            render(<Launcher />);
            await act(async () => { vi.advanceTimersByTime(300); });
            const ws = FakeSocket.last!;
            act(() => {
                ws.onopen?.();
                ws.onmessage?.({ data: JSON.stringify({ signaling_type: 10013, response_state: { error_code } }) });
            });
            if (error_code !== deskErrorCodeEnum.SUCCESS) expect(screen.queryByText('Ctrl+C')).toBeNull();
            click('switchShell');
            await act(async () => { vi.advanceTimersByTime(60_000); });
            expect(screen.getByText('Shell list')).toBeInTheDocument();
            expect(ws.readyState).toBe(3);
            expect(FakeSocket.last).toBe(ws);
        },
    );

    it('closes on server-originated 127 error frame while ignoring peer-forwarded 127 frames', async () => {
        requesterIsOwner = false;
        render(<TerminalView connectionId="connection-1" command="bash" onClose={vi.fn()} />);
        await act(async () => { vi.advanceTimersByTime(300); });
        const ws = FakeSocket.last!;
        act(() => {
            ws.onopen?.();
            ws.onmessage?.({
                data: JSON.stringify({
                    signaling_type: -1,
                    from_connection_id: 'peer-conn-1',
                    response_state: { error_code: deskErrorCodeEnum.CLIENT_VERSION_REJECTED, message: 'spoofed' },
                }),
            });
        });
        expect(ws.readyState).toBe(1);

        act(() => {
            ws.onmessage?.({
                data: JSON.stringify({
                    signaling_type: -1,
                    response_state: { error_code: deskErrorCodeEnum.CLIENT_VERSION_REJECTED, message: 'blocked' },
                }),
            });
        });
        expect(ws.readyState).toBe(3);
        await act(async () => { vi.advanceTimersByTime(60_000); });
        expect(FakeSocket.last).toBe(ws);
    });
});
