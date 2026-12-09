import { act, render, screen } from '@testing-library/react';
import { SIGNALING_TYPE_CODE_GENERATE_TERMINAL_COMPLETIONS } from '../desk/constants';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// Stable like the real hook, so effects keyed on `t` do not re-run every render.
const translation = { t: (key: string) => key, i18n: { language: 'en-US' } };
vi.mock('react-i18next', () => ({
    useTranslation: () => translation,
}));

let typeIntoTerminal: ((data: string) => void) | null = null;
let terminalKeyHandler: ((event: KeyboardEvent) => boolean) | null = null;
vi.mock('@xterm/xterm', () => ({
    Terminal: class {
        cols = 80;
        rows = 24;
        loadAddon() {}
        open() {}
        write() {}
        focus() {}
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

const sendMessage = vi.fn(() => 'request-1');
const signaling = { subscribe: () => () => {}, sendMessage };
vi.mock('../desk/use-desk-signaling', async (importOriginal) => ({
    ...(await importOriginal<typeof import('../desk/use-desk-signaling')>()),
    useDeskSignaling: () => signaling,
}));
const currentUser = { data: { data: { user_id: 1 } } };
vi.mock('@/services/hooks/userController/useGetCurrentUser', () => ({
    useGetCurrentUser: () => currentUser,
}));
vi.mock('../desk/model-selector', () => ({
    ModelSelector: () => <div data-testid="model-selector" />,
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
            connection: requesterIsOwner === undefined ? undefined : { requester_is_owner: requesterIsOwner },
            assertCurrent,
            refresh,
        };
        return target;
    },
}));

import { TerminalView } from './terminal-session';

const AI_ENTRIES = [
    'pages.deskTerminal.agent.add',
    'pages.deskTerminal.completion.title',
    'pages.deskTerminal.agent.title',
];

const onClose = () => {};
function renderTerminal() {
    return render(
        <TerminalView connectionId="connection-1" command="bash" onClose={onClose} />,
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
    close() {}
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
        (call) => (call as unknown[])[0] === SIGNALING_TYPE_CODE_GENERATE_TERMINAL_COMPLETIONS,
    );
}

describe('TerminalView AI entries', () => {
    const originalWebSocket = globalThis.WebSocket;
    beforeEach(() => {
        vi.useFakeTimers();
        sendMessage.mockClear();
        FakeSocket.last = null;
        typeIntoTerminal = null;
        terminalKeyHandler = null;
        target = null;
        globalThis.WebSocket = FakeSocket as unknown as typeof WebSocket;
    });
    afterEach(() => {
        globalThis.WebSocket = originalWebSocket;
        vi.useRealTimers();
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

    it('shows the AI panel, completion and add-to-AI entries to the device owner', () => {
        requesterIsOwner = true;
        renderTerminal();
        for (const key of AI_ENTRIES) {
            expect(screen.getByText(key)).toBeInTheDocument();
        }
        expect(screen.getByTestId('model-selector')).toBeInTheDocument();
        expect(screen.getByText('pages.deskTerminal.switchShell')).toBeInTheDocument();
    });

    it.each([false, undefined])('hides every AI entry when the requester is not the owner (%s)', (owner) => {
        requesterIsOwner = owner;
        renderTerminal();
        for (const key of AI_ENTRIES) {
            expect(screen.queryByText(key)).not.toBeInTheDocument();
        }
        expect(screen.queryByTestId('model-selector')).not.toBeInTheDocument();
        // The plain terminal stays available.
        expect(screen.getByText('pages.deskTerminal.switchShell')).toBeInTheDocument();
        expect(sendMessage).not.toHaveBeenCalled();
    });
});
