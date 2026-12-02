import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { useState } from 'react';
import { describe, expect, it, vi } from 'vitest';
import type { PermissionRequestDto } from '@/services/types';
import { AgentInteractiveCommand } from './agent-interactive-command';
import { AgentPermissionRecords } from './agent-permission-records';

type FakeClient = {
    events: { onPhase: (phase: string, message?: string) => void };
    disposed: boolean;
};

const { clients } = vi.hoisted(() => ({ clients: [] as FakeClient[] }));

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock('@/features/exec/exec-pty-client', () => ({
    ExecPtyClient: class {
        disposed = false;
        constructor(public events: FakeClient['events']) {
            clients.push(this);
        }
        async prepare() {
            return 'carrier-1';
        }
        cancel() {}
        dispose() {
            this.disposed = true;
        }
    },
}));
vi.mock('@/features/exec/exec-pty-terminal', () => ({
    ExecPtyTerminal: () => <div data-testid="pty-terminal" />,
}));

const pending = {
    requestId: 'interactive-1',
    state: 'pending',
    items: [{
        itemId: 'item-1',
        commandConfirmation: { interactive: { execRequestId: 'exec-1', targetConnectionId: 'target-1' } },
    }],
} as unknown as PermissionRequestDto;

function Session() {
    const [requests, setRequests] = useState([pending]);
    return <AgentPermissionRecords requests={requests} open={false} onOpenChange={() => {}}>
        {request => <AgentInteractiveCommand key={request.requestId} request={request} item={request.items[0]}
            context={{ runId: 'run-1', browserConnectionId: 'browser-1' }} canDecide disabled={false}
            onApprove={async () => {
                setRequests([{ ...request, state: 'approved' }]);
                return true;
            }} />}
    </AgentPermissionRecords>;
}

describe('interactive command approval', () => {
    it('keeps the approved terminal attached until the owner dismisses it', async () => {
        render(<Session />);
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.interactiveCommand.openAndApprove' }));
        await waitFor(() => expect(screen.getByTestId('pty-terminal')).toBeTruthy());
        // Approval moves the request out of the pending state; the card and
        // its carrier stay, or the running command would be stopped.
        expect(screen.getByTestId('ai-agent-permission-requests')).toBeTruthy();
        expect(clients[0].disposed).toBe(false);

        act(() => clients[0].events.onPhase('closed'));
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.interactiveCommand.dismiss' }));
        expect(screen.queryByTestId('pty-terminal')).toBeNull();
        expect(screen.queryByTestId('ai-agent-permission-requests')).toBeNull();
        expect(clients[0].disposed).toBe(true);
    });
});
