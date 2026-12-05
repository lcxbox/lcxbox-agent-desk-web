import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { AgentRunningCommands } from './agent-running-commands';
import type { CommandTaskDto } from '@/services/types';
import type { AiAgentToolActivity } from './use-ai-agent-chat';

vi.mock('react-i18next', () => ({ useTranslation: () => ({
    t: (key: string, values?: Record<string, string>) => values?.command ? `${key}:${values.command}` : key,
}) }));
const dispatchedAt = new Date(Date.now() - 65_000).toISOString();
const command = (overrides: Partial<CommandTaskDto>): CommandTaskDto => ({ deviceId: 'device', taskId: 'command',
    callId: 'call', executionGeneration: 'generation', state: 'running', updatedAt: dispatchedAt, result: null,
    resultTruncated: false, runInBackground: false, dispatchedAt, ...overrides });
const tool = (callId: string, commandLine: string): AiAgentToolActivity => ({ callId, name: 'exec_command',
    status: 'returned', argumentsJson: JSON.stringify({ command: commandLine, shell: 'bash' }), output: null });
const base = { tools: [], connected: true, cancelling: null, onCancel: vi.fn().mockResolvedValue(undefined) };

describe('running commands in the conversation', () => {
    it('renders nothing without a running command', () => {
        const view = render(<AgentRunningCommands {...base} commands={[command({ state: 'succeeded' })]} />);
        expect(view.container.firstChild).toBeNull();
    });

    it('lists background services and commands still running past their wait, each with its own stop', async () => {
        const onCancel = vi.fn().mockResolvedValue(undefined);
        render(<AgentRunningCommands {...base} onCancel={onCancel}
            tools={[tool('service-call', 'npm run dev'), tool('long-call', 'cargo build')]}
            commands={[
                command({ taskId: 'service', callId: 'service-call', executionGeneration: 'service-generation', runInBackground: true }),
                command({ taskId: 'long', callId: 'long-call', executionGeneration: 'long-generation' }),
                command({ taskId: 'done', callId: 'done-call', executionGeneration: 'done-generation', state: 'succeeded' }),
                command({ taskId: 'stopping', callId: 'unknown-call', executionGeneration: 'stopping-generation',
                    runInBackground: true, state: 'cancel_requested' }),
            ]} />);
        const list = screen.getByTestId('agent-running-commands');
        expect(within(list).getByText('npm run dev')).toBeTruthy();
        expect(within(list).getByText('cargo build')).toBeTruthy();
        // Without its tool call the item falls back to its kind.
        expect(within(list).getByText('pages.aiAgent.tasks.service')).toBeTruthy();
        expect(within(list).getByText('pages.aiAgent.backgroundState.cancel_requested')).toBeTruthy();
        expect(within(list).getAllByText('pages.aiAgent.backgroundRunningFor')).toHaveLength(3);
        expect(within(list).queryByText('done')).toBeNull();
        const stops = within(list).getAllByRole('button', { name: /^pages\.aiAgent\.tasks\.stopCommand:/ });
        expect(stops.map(button => button.getAttribute('aria-label'))).toEqual([
            'pages.aiAgent.tasks.stopCommand:npm run dev', 'pages.aiAgent.tasks.stopCommand:cargo build',
        ]);
        fireEvent.click(stops[1]);
        await waitFor(() => expect(onCancel).toHaveBeenCalledWith('command', 'long'));
        fireEvent.click(stops[0]);
        await waitFor(() => expect(onCancel).toHaveBeenCalledWith('command', 'service'));
    });

    it('reports a failed stop and offers no stop while the device is offline', async () => {
        const onCancel = vi.fn().mockRejectedValue(new Error('rejected'));
        const view = render(<AgentRunningCommands {...base} onCancel={onCancel} commands={[command({})]} />);
        const stop = 'pages.aiAgent.tasks.stopCommand:pages.aiAgent.tasks.command';
        fireEvent.click(screen.getByRole('button', { name: stop }));
        expect(await screen.findByRole('alert')).toHaveTextContent('pages.aiAgent.tasks.cancelFailed');
        view.rerender(<AgentRunningCommands {...base} connected={false} commands={[command({})]} />);
        expect(screen.queryByRole('button', { name: stop })).toBeNull();
        expect(screen.getByText('pages.aiAgent.tasks.command')).toBeTruthy();
    });

    it('expands a long command line to its full text and collapses it again', () => {
        const line = 'python3 -m http.server 8000 --bind 127.0.0.1 --directory /srv/www/a/very/long/path';
        render(<AgentRunningCommands {...base} tools={[tool('call', line)]} commands={[command({})]} />);
        const text = screen.getByRole('button', { name: line });
        expect(text).toHaveAttribute('aria-expanded', 'false');
        expect(text.className).toContain('truncate');
        fireEvent.click(text);
        expect(text).toHaveAttribute('aria-expanded', 'true');
        expect(text.className).toContain('whitespace-pre-wrap');
        expect(text.className).not.toContain('truncate');
        fireEvent.click(text);
        expect(text).toHaveAttribute('aria-expanded', 'false');
    });
});
