import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { useState } from 'react';
import { describe, expect, it, vi } from 'vitest';
import type { GrantRequestItemDto, PermissionRequestDto } from '@/services/types';
import { AgentPermissionRecords } from './agent-permission-records';
import { AgentPermissionRequest } from './agent-permission-request';

type FakeClient = {
    events: { onPhase: (phase: string, message?: string) => void };
    disposed: boolean;
    cancelled: boolean;
};

const { clients } = vi.hoisted(() => ({ clients: [] as FakeClient[] }));

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock('@/features/exec/exec-pty-client', () => ({
    ExecPtyClient: class {
        disposed = false;
        cancelled = false;
        constructor(public events: FakeClient['events']) {
            clients.push(this);
        }
        async prepare() {
            return 'carrier-1';
        }
        // Like the real client: cancel sends the stop and disposes without
        // reporting a phase.
        cancel() {
            this.cancelled = true;
            this.dispose();
        }
        dispose() {
            this.disposed = true;
        }
    },
}));
vi.mock('@/features/exec/exec-pty-terminal', () => ({
    ExecPtyTerminal: () => <textarea data-testid="pty-terminal" />,
}));

const item: GrantRequestItemDto = {
    itemId: 'command', providerId: 'system.command', toolName: 'exec_command',
    reason: 'Check the terminal', expectedEffect: 'execute_command',
    resourceScope: ['command_input:sha256:x'], operationScope: ['exec_command'],
    exportDestinations: [], suggestedMaxUses: 1, suggestedTtlSeconds: 60,
    commandConfirmation: {
        command: 'echo start; sleep 1; echo end', shell: 'bash', cwd: null, targetDeviceId: 'd',
        targetSessionId: 'host:1', timeoutMs: 15000, maxStdoutBytes: 1, maxStderrBytes: 1,
        executionBasis: 'template', oneShot: true,
        sandbox: { mode: 'unrestricted', attention: 'neutral', writableRoots: [], implicitWritable: [], identity: null },
        interactive: { execRequestId: 'exec-1', targetConnectionId: 'host', elevated: false },
    },
};
const pending: PermissionRequestDto = {
    schemaVersion: 1, requestId: 'interactive-1', inputRevision: 1,
    createdAt: '2026-12-02T00:00:00Z', state: 'pending', items: [item],
};

function Session() {
    const [requests, setRequests] = useState([pending]);
    const [running, setRunning] = useState(false);
    return <AgentPermissionRecords requests={requests} open={false} onOpenChange={() => {}}>
        {request => <AgentPermissionRequest key={request.requestId} request={request} canDecide
            waitingForTurn={running} disabled={running}
            interactive={{ runId: 'run-1', browserConnectionId: 'browser-1' }}
            onDecide={async () => {
                // The session refresh reports the decision while the resumed turn runs.
                setRequests([{ ...request, state: 'approved' }]);
                setRunning(true);
                return true;
            }} />}
    </AgentPermissionRecords>;
}

describe('interactive command approval', () => {
    const approve = async () => {
        const client = clients.length;
        render(<Session />);
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.interactiveCommand.openAndApprove' }));
        await waitFor(() => expect(screen.getByText('pages.aiAgent.permissionState.approved')).toBeTruthy());
        return clients[client];
    };

    it('keeps the approved terminal attached and usable while the command runs', async () => {
        const client = await approve();
        // The approved card collapses and its review is disabled while the
        // turn runs; the terminal stays mounted, enabled and connected.
        expect(screen.getByTestId('pty-terminal')).toBeEnabled();
        expect(screen.getByRole('button', { name: 'pages.aiAgent.interactiveCommand.stop' })).toBeEnabled();
        expect(screen.getByTestId('ai-agent-permission-requests')).toBeTruthy();
        expect(client.disposed).toBe(false);

        // A finished command releases the terminal and its card.
        act(() => client.events.onPhase('closed'));
        expect(screen.queryByTestId('pty-terminal')).toBeNull();
        expect(screen.queryByTestId('ai-agent-permission-requests')).toBeNull();
        expect(client.disposed).toBe(true);
    });

    it('releases the terminal and its card when the owner stops the command', async () => {
        const client = await approve();
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.interactiveCommand.stop' }));
        expect(client.cancelled).toBe(true);
        expect(screen.queryByTestId('pty-terminal')).toBeNull();
        expect(screen.queryByTestId('ai-agent-permission-requests')).toBeNull();
    });

    it('keeps a failed terminal with its error until the owner dismisses it', async () => {
        const client = await approve();
        act(() => client.events.onPhase('error', 'PTY carrier transport failed'));
        expect(screen.getByRole('alert')).toHaveTextContent('PTY carrier transport failed');
        expect(screen.getByTestId('ai-agent-permission-requests')).toBeTruthy();
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.interactiveCommand.dismiss' }));
        expect(screen.queryByTestId('ai-agent-permission-requests')).toBeNull();
        expect(client.disposed).toBe(true);
    });
});
