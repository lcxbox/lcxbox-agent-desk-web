import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { TransferProgress } from '@/features/file-manager/use-file-transfer';
import { deskErrorCodeEnum } from '@/services/types';
import { AgentFilePreviewHost, useAgentFilePreview } from './agent-file-preview';

const toastMock = vi.fn();
const preparePreviewMock = vi.fn();
const downloadFileMock = vi.fn();
const closeConnectionMock = vi.fn();
const selectSessionTargetMock = vi.fn();
const slotState = new Map<string, {
    transfers: TransferProgress[];
    sessionTargets: { target_id: string; session_id: number; session_type: string; is_current_console: boolean; username?: string | null }[];
}>();

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
vi.mock('@/hooks/use-toast', () => ({ useToast: () => ({ toast: toastMock }) }));
vi.mock('@/features/file-manager/use-file-transfer', () => ({
    useFileTransfer: vi.fn((connectionId: string, _orgId?: number, sessionTargetId?: string | null) => {
        const key = `${connectionId}:${sessionTargetId ?? ''}`;
        const current = slotState.get(key) ?? { transfers: [], sessionTargets: [] };
        return {
            transfers: current.transfers,
            preparePreview: preparePreviewMock,
            downloadFile: downloadFileMock,
            closeConnection: () => closeConnectionMock(key),
            sessionTargets: current.sessionTargets,
            selectSessionTarget: selectSessionTargetMock,
        };
    }),
}));
vi.mock('@/features/file-manager/file-preview', () => ({
    FilePreview: ({ file, close, download, trigger }: {
        file: { name: string; path: string };
        close: () => void;
        download: () => void;
        trigger: HTMLElement | null;
    }) => (
        <div role="dialog" data-testid="mock-file-preview">
            <span>{file.name}</span>
            <span>{file.path}</span>
            <button type="button" onClick={download}>mock-download</button>
            <button type="button" onClick={() => { trigger?.focus(); close(); }}>mock-close</button>
        </div>
    ),
}));

import { useFileTransfer } from '@/features/file-manager/use-file-transfer';

function Harness({ targetMap }: {
    targetMap: Record<string, { connectionId: string; orgId?: number; sessionTargetId?: string | null } | null>;
}) {
    const preview = useAgentFilePreview({
        resolveTarget: deviceRef => targetMap[deviceRef] ?? null,
    });
    return (
        <div>
            <button
                type="button"
                data-testid="open-dev-a"
                onClick={event => preview.openDeviceFile({
                    path: '/tmp/a.log',
                    name: 'a.log',
                    format: 'text',
                    deviceRef: 'dev-a',
                    trigger: event.currentTarget,
                })}
            >
                open a
            </button>
            <button
                type="button"
                data-testid="open-dev-b"
                onClick={event => preview.openDeviceFile({
                    path: '/tmp/b.log',
                    name: 'b.log',
                    format: 'text',
                    deviceRef: 'dev-b',
                    trigger: event.currentTarget,
                })}
            >
                open b
            </button>
            <button
                type="button"
                data-testid="open-offline"
                onClick={event => preview.openDeviceFile({
                    path: '/tmp/c.log',
                    name: 'c.log',
                    format: 'text',
                    deviceRef: 'dev-offline',
                    trigger: event.currentTarget,
                })}
            >
                open offline
            </button>
            <AgentFilePreviewHost {...preview.hostProps} />
        </div>
    );
}

beforeEach(() => {
    slotState.clear();
    toastMock.mockReset();
    preparePreviewMock.mockReset();
    downloadFileMock.mockReset().mockResolvedValue(undefined);
    closeConnectionMock.mockReset();
    selectSessionTargetMock.mockReset();
    vi.mocked(useFileTransfer).mockClear();
});
afterEach(cleanup);

describe('useAgentFilePreview & AgentFilePreviewHost', () => {
    it('stays lazy until a link is clicked, shows offline toast, and restores trigger focus on close', () => {
        render(
            <Harness
                targetMap={{
                    'dev-a': { connectionId: 'conn-a', sessionTargetId: 'target-1' },
                }}
            />,
        );

        expect(useFileTransfer).not.toHaveBeenCalled();

        fireEvent.click(screen.getByTestId('open-offline'));
        expect(toastMock).toHaveBeenCalledWith(expect.objectContaining({ variant: 'destructive' }));
        expect(useFileTransfer).not.toHaveBeenCalled();

        const trigger = screen.getByTestId('open-dev-a');
        fireEvent.click(trigger);

        expect(screen.getByTestId('mock-file-preview')).toHaveTextContent('a.log');
        expect(useFileTransfer).toHaveBeenCalledWith('conn-a', undefined, 'target-1');

        fireEvent.click(screen.getByRole('button', { name: 'mock-close' }));
        expect(screen.queryByTestId('mock-file-preview')).toBeNull();
        expect(document.activeElement).toBe(trigger);
        expect(closeConnectionMock).toHaveBeenCalledWith('conn-a:target-1');
    });

    it('keeps active download alive across modal close and device switch, toasts outcome, then retires the slot', () => {
        const targets = {
            'dev-a': { connectionId: 'conn-a' },
            'dev-b': { connectionId: 'conn-b' },
        };
        const activeTransfer: TransferProgress = {
            transferId: 'tx-1',
            fileName: 'a.log',
            fileSize: 100,
            direction: 'download',
            status: 'transferring',
            progress: 50,
            transferredBytes: 50,
            speed: 10,
            remainingSeconds: 5,
        };

        const { rerender } = render(<Harness targetMap={targets} />);
        fireEvent.click(screen.getByTestId('open-dev-a'));

        act(() => {
            slotState.set('conn-a:', { transfers: [activeTransfer], sessionTargets: [] });
            rerender(<Harness targetMap={targets} />);
        });
        fireEvent.click(screen.getByRole('button', { name: 'mock-close' }));
        expect(closeConnectionMock).not.toHaveBeenCalled();

        fireEvent.click(screen.getByTestId('open-dev-b'));
        expect(screen.getByTestId('mock-file-preview')).toHaveTextContent('b.log');

        act(() => {
            slotState.set('conn-a:', {
                transfers: [{ ...activeTransfer, status: 'completed', progress: 100 }],
                sessionTargets: [],
            });
            rerender(<Harness targetMap={targets} />);
        });
        expect(toastMock).toHaveBeenCalledWith(expect.objectContaining({
            description: expect.stringContaining('a.log'),
        }));
        expect(closeConnectionMock).toHaveBeenCalledWith('conn-a:');

        act(() => {
            slotState.set('conn-a:', {
                transfers: [{
                    ...activeTransfer,
                    transferId: 'tx-2',
                    status: 'error',
                    errorCode: deskErrorCodeEnum.PERMISSION_ERROR,
                }],
                sessionTargets: [],
            });
            slotState.set('conn-b:', {
                transfers: [
                    { ...activeTransfer, transferId: 'tx-3', fileName: 'b.log', status: 'cancelled' },
                    { ...activeTransfer, transferId: 'tx-4', fileName: 'b2.log', status: 'unconfirmed' },
                ],
                sessionTargets: [],
            });
            rerender(<Harness targetMap={targets} />);
        });
        expect(toastMock).toHaveBeenCalledWith(expect.objectContaining({ variant: 'destructive' }));
    });
});
