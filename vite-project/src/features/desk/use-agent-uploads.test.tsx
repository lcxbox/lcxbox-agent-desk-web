import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { deleteAgentUploads, uploadAgentFile } from '@/services/clients';
import { deskErrorCodeEnum } from '@/services/types';
import { AgentComposerUploads } from './agent-composer-uploads';
import { MAX_RAW_UPLOAD_BYTES, useAgentUploads } from './use-agent-uploads';

vi.mock('@/services/clients', () => ({
    uploadAgentFile: vi.fn(),
    deleteAgentUploads: vi.fn(),
}));
vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

function makeFile(name: string, content: Uint8Array | string = 'hello\n', reportedSize?: number) {
    const file = new File([content], name, { type: 'text/plain' });
    if (reportedSize !== undefined) {
        Object.defineProperty(file, 'size', { value: reportedSize });
    }
    return file;
}

describe('useAgentUploads & AgentComposerUploads', () => {
    beforeEach(() => {
        vi.mocked(deleteAgentUploads).mockResolvedValue({ success: true, code: 0, data: true });
    });

    afterEach(() => {
        cleanup();
        vi.clearAllMocks();
    });

    it('rejects files larger than 4 MiB locally without calling uploadAgentFile', () => {
        const { result } = renderHook(() => useAgentUploads());
        act(() => {
            result.current.addFiles([makeFile('huge.log', 'x', MAX_RAW_UPLOAD_BYTES + 1)]);
        });
        expect(uploadAgentFile).not.toHaveBeenCalled();
        expect(result.current.uploading).toBe(false);
        expect(result.current.uploadIds).toEqual([]);
        expect(result.current.items[0]).toMatchObject({
            fileName: 'huge.log',
            status: 'error',
        });
    });

    it('tracks uploading -> ready, removes with deleteAgentUploads, and caps at 8 files per message', async () => {
        let resolveFirst!: (value: Awaited<ReturnType<typeof uploadAgentFile>>) => void;
        vi.mocked(uploadAgentFile)
            .mockImplementationOnce(() => new Promise(resolve => { resolveFirst = resolve; }))
            .mockImplementation(async req => ({
                success: true,
                code: 0,
                data: {
                    upload_id: `u-${req.file_name}`,
                    file_name: req.file_name,
                    media_type: 'text/plain',
                    size_bytes: 6,
                    line_count: 1,
                },
            }));

        const { result } = renderHook(() => useAgentUploads());
        const batch = Array.from({ length: 9 }, (_, i) => makeFile(`f${i}.log`, 'line\n'));
        act(() => {
            result.current.addFiles(batch);
        });
        expect(result.current.uploading).toBe(true);
        expect(result.current.items).toHaveLength(8);
        expect(result.current.limitError).toBeTruthy();

        const view = render(
            <AgentComposerUploads
                items={result.current.items}
                limitError={result.current.limitError}
                onRemove={result.current.removeFile}
            />,
        );
        expect(screen.getAllByText('Uploading').length).toBeGreaterThan(0);
        await waitFor(() => expect(resolveFirst).toBeTypeOf('function'));

        await act(async () => {
            resolveFirst({
                success: true,
                code: 0,
                data: {
                    upload_id: 'u-f0.log',
                    file_name: 'f0.log',
                    media_type: 'text/plain',
                    size_bytes: 5,
                    line_count: 1,
                },
            });
        });

        await waitFor(() => expect(result.current.uploading).toBe(false));
        expect(result.current.uploadIds).toHaveLength(8);
        view.rerender(
            <AgentComposerUploads
                items={result.current.items}
                limitError={result.current.limitError}
                onRemove={result.current.removeFile}
            />,
        );
        fireEvent.click(screen.getByRole('button', { name: 'Remove file f0.log' }));
        expect(deleteAgentUploads).toHaveBeenCalledWith({ upload_ids: ['u-f0.log'] });
        expect(result.current.uploadIds).toHaveLength(7);

        // clear() preserves server staging for an accepted send; discardAll() cleans up abandoned uploads.
        act(() => result.current.clear());
        expect(deleteAgentUploads).toHaveBeenCalledTimes(1);
    });

    it('maps backend error codes such as AI_UPLOAD_UNSUPPORTED and supports discardAll', async () => {
        vi.mocked(uploadAgentFile)
            .mockResolvedValueOnce({
                success: false,
                code: deskErrorCodeEnum.AI_UPLOAD_UNSUPPORTED,
                message: 'Unsupported encoding',
            })
            .mockResolvedValueOnce({
                success: true,
                code: 0,
                data: {
                    upload_id: 'u-ok',
                    file_name: 'ok.log',
                    media_type: 'text/plain',
                    size_bytes: 5,
                    line_count: 1,
                },
            });
        const { result } = renderHook(() => useAgentUploads());
        await act(async () => {
            result.current.addFiles([makeFile('gbk.log', 'abc'), makeFile('ok.log', 'line\n')]);
        });
        await waitFor(() => expect(result.current.uploading).toBe(false));
        expect(result.current.items[0].error).toContain('UTF-8');
        expect(result.current.uploadIds).toEqual(['u-ok']);

        act(() => result.current.discardAll());
        expect(deleteAgentUploads).toHaveBeenCalledWith({ upload_ids: ['u-ok'] });
        expect(result.current.items).toEqual([]);
    });
});
