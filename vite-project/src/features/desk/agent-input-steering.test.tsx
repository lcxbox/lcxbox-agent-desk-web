import { act, fireEvent, render, renderHook, screen, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AgentComposerActions } from './agent-composer-actions';
import { useAgentInputMode } from './agent-input-steering';
import { AgentQueuedMessages } from './agent-queued-messages';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

const phase = { anchor: 'turn-a', phaseVersion: 1, inputRevision: 2, controlRevision: 3 };
const next = { ...phase, phaseVersion: 2 };
const empty = { scope: 'account:thread', model: 'model', editing: false, busy: true, target: phase };
function setup(initial = empty) {
    return renderHook(({ scope, model, editing, busy, target }) =>
        useAgentInputMode(scope, model, 'test', editing, busy, target), { initialProps: initial });
}

describe('agent input mode', () => {
    afterEach(() => sessionStorage.clear());

    it('freezes at composition start, requires a new choice after a phase change, and never steers a queue draft', () => {
        const { result, rerender } = setup();
        expect(result.current.mode).toBe('queue');
        act(() => result.current.choose('steer'));
        act(() => result.current.setComposing(true));
        rerender({ ...empty, editing: true, target: next });
        act(() => result.current.setComposing(false));
        expect(result.current.expected).toEqual(phase);
        expect(result.current.disabled).toBe(true);
        act(() => result.current.choose('steer'));
        expect(result.current.expected).toEqual(next);
        expect(result.current.disabled).toBe(false);
        rerender({ ...empty, busy: false, editing: true });
        expect(result.current.stale).toBe(true);
        act(() => result.current.choose('queue'));
        rerender({ ...empty, editing: true });
        expect(result.current.expected).toBeUndefined();
        expect(result.current.mode).toBe('queue');
        expect(result.current.disabled).toBe(false);
    });

    it('remembers a preference only in the selected conversation and keeps the normal idle send', () => {
        const { result, rerender } = setup();
        act(() => result.current.choose('steer'));
        rerender({ ...empty, scope: 'another' });
        expect(result.current.mode).toBe('queue');
        rerender({ ...empty, busy: false });
        expect(result.current.visible).toBe(false);
        rerender({ ...empty, busy: true, editing: true });
        expect(result.current.mode).toBe('steer');
        rerender({ ...empty, busy: true, editing: true, model: 'different' });
        expect(result.current.stale).toBe(true);
        rerender({ ...empty, busy: true, editing: true, scope: 'another' });
        expect(result.current.stale).toBe(true);
    });

    it('never infers a recovered steering target after a reload', () => {
        const first = setup({ ...empty, editing: true });
        act(() => first.result.current.choose('steer'));
        first.unmount();
        const second = setup({ ...empty, editing: true });
        expect(second.result.current.expected).toBeUndefined();
        expect(second.result.current.disabled).toBe(true);
        act(() => second.result.current.choose('queue'));
        expect(second.result.current.disabled).toBe(false);
    });

    it('keeps a normal or queue draft sendable when scope or model initializes, without flipping it to steer', () => {
        const { result, rerender } = setup({ ...empty, scope: 'account:new:1', model: '', editing: false, busy: true, target: phase });
        act(() => result.current.choose('steer'));
        rerender({ ...empty, scope: 'account:new:1', model: '', editing: true, busy: false, target: null });
        expect(result.current.mode).toBe('queue');
        expect(result.current.stale).toBe(false);
        expect(result.current.disabled).toBe(false);
        expect(result.current.visible).toBe(false);

        // Selecting a directory or hydrating the active model must not disable a non-steering draft.
        rerender({ ...empty, scope: 'account:new:2', model: 'model', editing: true, busy: false, target: null });
        expect(result.current.mode).toBe('queue');
        expect(result.current.stale).toBe(false);
        expect(result.current.disabled).toBe(false);
        expect(result.current.visible).toBe(false);

        // Even if the original scope later becomes busy with a steer preference, the queue draft stays queued.
        rerender({ ...empty, scope: 'account:new:1', model: 'model', editing: true, busy: true, target: phase });
        expect(result.current.mode).toBe('queue');
        expect(result.current.stale).toBe(false);
        expect(result.current.disabled).toBe(false);
        expect(result.current.visible).toBe(true);
    });

    it('shows the actual action and lets the user explicitly reselect the same mode', async () => {
        const choose = vi.fn();
        render(<AgentComposerActions turnRunning canStop stopping={false} sendDisabled allowQueue onStop={vi.fn()}
            mode="steer" canSteer onModeChange={choose} />);
        expect(screen.getByRole('button', { name: 'Adjust now' })).toBeDisabled();
        expect(screen.getByRole('button', { name: 'Stop' })).toBeEnabled();
        fireEvent.keyDown(screen.getByRole('button', { name: 'Send mode' }), { key: 'Enter' });
        const selected = await screen.findByRole('menuitemradio', { name: 'Adjust now', checked: true });
        expect(screen.getByRole('menuitemradio', { name: 'Queue message', checked: false })).toBeEnabled();
        fireEvent.click(selected);
        expect(choose).toHaveBeenCalledWith('steer');
    });

    it('locks only the selected queued row and never offers a reserved row', async () => {
        const complete: (() => void)[] = [];
        const steer = vi.fn(() => new Promise<void>(resolve => complete.push(resolve)));
        const cancel = vi.fn();
        render(<AgentQueuedMessages items={['b', 'c', 'd'].map(id => ({ id, requestId: id, state: 'queued', text: id }))}
            onCancel={cancel} steerTarget={phase} steerable={new Set(['b', 'd'])} onSteer={steer} />);
        const [first, second, third] = screen.getAllByRole('listitem');
        const perform = within(first).getByRole('button', { name: 'Adjust now' });
        fireEvent.click(perform);
        fireEvent.click(perform);
        fireEvent.click(within(first).getByRole('button', { name: 'Cancel' }));
        expect(within(second).queryByRole('button', { name: 'Adjust now' })).toBeNull();
        fireEvent.click(within(third).getByRole('button', { name: 'Adjust now' }));
        expect(steer.mock.calls).toEqual([['b', phase], ['d', phase]]);
        expect(cancel).not.toHaveBeenCalled();
        await act(async () => complete.forEach(done => done()));
    });
});
