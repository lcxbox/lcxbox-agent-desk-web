import { act, cleanup, render, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { UploadProgress } from '@/features/file-manager/upload-controller';
import {
    AgentDeviceUploadHost,
    shouldRouteFileToDevice,
    useAgentDeviceUploads,
} from './use-agent-device-uploads';
import { MAX_RAW_UPLOAD_BYTES } from './use-agent-uploads';

const ft = vi.hoisted(() => ({
    uploadFile: vi.fn(),
    cancelTransfer: vi.fn(),
    closeConnection: vi.fn(),
    transfers: [] as UploadProgress[],
}));

vi.mock('@/features/file-manager/use-file-transfer', () => ({
    useFileTransfer: () => ({
        transfers: ft.transfers,
        uploadFile: ft.uploadFile,
        cancelTransfer: ft.cancelTransfer,
        closeConnection: ft.closeConnection,
        sessionTargets: [],
        selectSessionTarget: vi.fn(),
    }),
}));
vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

function makeFile(name: string, type = 'application/octet-stream', size = 1024) {
    const file = new File([new Uint8Array(Math.min(size, 16))], name, { type });
    if (size > 16) Object.defineProperty(file, 'size', { value: size });
    return file;
}

describe('useAgentDeviceUploads & routing', () => {
    beforeEach(() => {
        ft.transfers = [];
        ft.uploadFile.mockReset();
        ft.cancelTransfer.mockReset();
        ft.closeConnection.mockReset();
    });

    afterEach(() => {
        cleanup();
    });

    it('routes oversized or binary non-image files to device while keeping images and small text as attachments', () => {
        expect(shouldRouteFileToDevice(makeFile('photo.png', 'image/png', 10 * 1024 * 1024))).toBe(false);
        expect(shouldRouteFileToDevice(makeFile('huge.log', 'text/plain', MAX_RAW_UPLOAD_BYTES + 1))).toBe(true);
        expect(shouldRouteFileToDevice(makeFile('small.log', 'text/plain', 2048))).toBe(false);
        expect(shouldRouteFileToDevice(makeFile('archive.zip', 'application/zip', 1024))).toBe(true);
        expect(shouldRouteFileToDevice(makeFile('data.parquet', '', 1024))).toBe(true);
        expect(shouldRouteFileToDevice(makeFile('Dockerfile', '', 512))).toBe(false);
    });

    it('calls ensureConversation, uploads with agent_session target, tracks completion, and supports cancel & retry', async () => {
        const ensureConversation = vi.fn(() => 'chat-stable-key');
        let latest!: ReturnType<typeof useAgentDeviceUploads>;

        function Harness() {
            const hook = useAgentDeviceUploads({
                resolveTarget: ref => ref === 'dev-1' ? { connectionId: 'conn-1' } : null,
                ensureConversation,
            });
            latest = hook;
            return <AgentDeviceUploadHost {...hook.hostProps} />;
        }

        let resolveFirst!: (row: UploadProgress) => void;
        ft.uploadFile
            .mockImplementationOnce(() => new Promise<UploadProgress>(resolve => { resolveFirst = resolve; }))
            .mockResolvedValueOnce({
                transferId: 'tx-2',
                fileName: 'dump.zip',
                fileSize: 1024,
                direction: 'upload',
                status: 'completed',
                progress: 100,
                transferredBytes: 1024,
                speed: 1024,
                remainingSeconds: 0,
                resolvedTargetDir: '/tmp/sessions/chat-stable-key',
                resolvedFileName: 'dump (1).zip',
            });

        render(<Harness />);
        act(() => {
            latest.addFiles([makeFile('dump.zip', 'application/zip', 1024)], 'dev-1', 'Workstation');
        });

        await waitFor(() => expect(ft.uploadFile).toHaveBeenCalledTimes(1));
        expect(ensureConversation).toHaveBeenCalledTimes(1);
        expect(ft.uploadFile.mock.calls[0][0]).toEqual({
            target_location: 'agent_session',
            session_key: 'chat-stable-key',
        });
        expect(latest.inFlight).toBe(true);

        const localId = latest.items[0].localId;
        act(() => latest.cancelFile(localId));
        expect(latest.items[0].status).toBe('cancelled');
        expect(latest.items[0].error).toBeUndefined();
        expect(latest.inFlight).toBe(false);

        act(() => {
            resolveFirst({
                transferId: 'tx-1',
                fileName: 'dump.zip',
                fileSize: 1024,
                direction: 'upload',
                status: 'error',
                progress: 0,
                transferredBytes: 0,
                speed: 0,
                remainingSeconds: 0,
                errorMessage: 'Cancelled',
            });
        });
        await waitFor(() => expect(latest.items[0].status).toBe('cancelled'));
        expect(latest.items[0].error).toBeUndefined();

        act(() => latest.retryFile(localId));
        await waitFor(() => expect(latest.items[0].status).toBe('completed'));
        expect(latest.readyItems).toEqual([{ device_ref: 'dev-1', file_name: 'dump (1).zip' }]);
        expect(latest.readyPreviews[0]).toMatchObject({
            deviceRef: 'dev-1',
            fileName: 'dump (1).zip',
            canonicalPath: '/tmp/sessions/chat-stable-key/dump (1).zip',
        });
    });
});
