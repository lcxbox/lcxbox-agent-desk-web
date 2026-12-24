import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { deleteAgentUploads, uploadAgentFile } from '@/services/clients';
import { deskErrorCodeEnum } from '@/services/types';
import { AgentComposerUploads } from './agent-composer-uploads';
import { MAX_IMAGE_INPUT_BYTES } from './agent-image-normalize';
import { MAX_RAW_UPLOAD_BYTES, useAgentUploads } from './use-agent-uploads';

vi.mock('@/services/clients', () => ({
    uploadAgentFile: vi.fn(),
    deleteAgentUploads: vi.fn(),
}));
vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

function makeFile(name: string, content: Uint8Array | string = 'hello\n', reportedSize?: number, type = 'text/plain') {
    const file = new File([content], name, { type });
    if (reportedSize !== undefined) {
        Object.defineProperty(file, 'size', { value: reportedSize });
    }
    return file;
}

describe('useAgentUploads & AgentComposerUploads', () => {
    let urlCounter = 0;

    beforeEach(() => {
        urlCounter = 0;
        vi.mocked(deleteAgentUploads).mockResolvedValue({ success: true, code: 0, data: true });
        URL.createObjectURL = vi.fn(() => `blob:preview-${++urlCounter}`);
        URL.revokeObjectURL = vi.fn();
    });

    afterEach(() => {
        cleanup();
        vi.clearAllMocks();
        vi.unstubAllGlobals();
    });

    it('rejects text > 4 MiB and images > 25 MiB locally without calling uploadAgentFile', () => {
        const { result } = renderHook(() => useAgentUploads());
        act(() => {
            result.current.addFiles([
                makeFile('huge.log', 'x', MAX_RAW_UPLOAD_BYTES + 1, 'text/plain'),
                makeFile('huge.png', 'x', MAX_IMAGE_INPUT_BYTES + 1, 'image/png'),
            ]);
        });
        expect(uploadAgentFile).not.toHaveBeenCalled();
        expect(result.current.uploading).toBe(false);
        expect(result.current.uploadIds).toEqual([]);
        expect(result.current.items[0]).toMatchObject({ fileName: 'huge.log', kind: 'text', status: 'error' });
        expect(result.current.items[1]).toMatchObject({ fileName: 'huge.png', kind: 'image', status: 'error' });
    });

    it('enforces 4-image cap, includes ready images without lineCount, renders thumbnails, and delays revoke on clear', async () => {
        vi.mocked(uploadAgentFile).mockImplementation(async req => ({
            success: true,
            code: 0,
            data: {
                upload_id: `u-${req.file_name}`,
                file_name: req.file_name,
                media_type: 'image/png',
                size_bytes: 1200,
                kind: 'image',
                width: 640,
                height: 480,
            } as unknown as Awaited<ReturnType<typeof uploadAgentFile>>['data'],
        }));

        const { result, unmount } = renderHook(() => useAgentUploads());
        const images = Array.from({ length: 5 }, (_, i) => makeFile(`shot-${i}.png`, new Uint8Array([1, 2, 3]), undefined, 'image/png'));
        act(() => {
            result.current.addFiles(images);
        });

        expect(result.current.items).toHaveLength(4);
        expect(result.current.limitError).toContain('4 images');
        await waitFor(() => expect(result.current.uploading).toBe(false));
        expect(result.current.uploadIds).toHaveLength(4);
        expect(result.current.readyUploads[0]).toMatchObject({
            kind: 'image',
            mediaType: 'image/png',
            width: 640,
            height: 480,
            previewUrl: 'blob:preview-1',
        });

        render(
            <AgentComposerUploads
                items={result.current.items}
                limitError={result.current.limitError}
                onRemove={result.current.removeFile}
            />,
        );
        expect(screen.getByAltText('shot-0.png')).toHaveAttribute('src', 'blob:preview-1');
        expect(screen.getAllByText('640×480')).toHaveLength(4);

        // Removing an item revokes its preview URL immediately.
        act(() => result.current.removeFile(result.current.items[3].localId));
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:preview-4');

        // clear() defers revoking remaining URLs until replaced or unmounted.
        act(() => result.current.clear());
        expect(URL.revokeObjectURL).not.toHaveBeenCalledWith('blob:preview-1');
        expect(URL.revokeObjectURL).not.toHaveBeenCalledWith('blob:preview-2');

        unmount();
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:preview-1');
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:preview-2');
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:preview-3');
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
