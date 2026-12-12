import { describe, expect, it, vi } from 'vitest';
import { deskErrorCodeEnum } from '@/services/types';
import { PreviewClient } from './preview-client';
import { decodePreviewText, previewFormat, previewLimit } from './preview-format';

function setup() {
    const send = vi.fn();
    const client = new PreviewClient({ send, readyState: 'open' } as unknown as RTCDataChannel);
    const last = () => JSON.parse(send.mock.lastCall![0]);
    return { client, last, signal: new AbortController().signal };
}

describe('file preview', () => {
    it('treats active content as source and decodes UTF-16 only with a BOM', () => {
        for (const file of ['page.html', 'icon.SVG', 'README', 'events.jsonl']) {
            expect(previewFormat(file)).toEqual({ kind: 'text', mime: 'text/plain' });
        }
        expect(previewFormat('unknown.zip')).toBeNull();
        expect(decodePreviewText(new Uint8Array([0xff, 0xfe, 0x2d, 0x4e]).buffer)).toBe('中');
        expect(() => decodePreviewText(new Uint8Array([0xff]).buffer)).toThrow();
    });

    it('enforces the advertised size before accepting bytes and cancels the transfer', async () => {
        const { client, last, signal } = setup();
        const limit = previewLimit('text');
        const promise = client.blob('large.log', 'text/plain', limit, signal, vi.fn());
        const id = last().transfer_id;
        client.accept({ type: 'download_response', transfer_id: id, file_name: 'large.log',
            file_size: limit + 1, chunk_size: 32, total_chunks: 1 });
        await expect(promise).rejects.toThrow(RangeError);
        expect(last()).toEqual({ type: 'transfer_cancel', transfer_id: id });
    });

    it('requires complete ordered content and accepts an empty file', async () => {
        const { client, last, signal } = setup();
        for (const file_size of [0, 3]) {
            const progress = vi.fn();
            const promise = client.blob('sample', 'text/plain', 1024, signal, progress);
            const id = last().transfer_id;
            client.accept({ type: 'download_response', transfer_id: id, file_name: 'sample',
                file_size, chunk_size: 3, total_chunks: file_size ? 1 : 0 });
            if (file_size) {
                client.accept({ transferId: id, chunkIndex: 0, chunkData: new Uint8Array([1, 2, 3]) });
                expect(progress).toHaveBeenCalledWith(3);
            }
            client.accept({ type: 'transfer_complete', transfer_id: id, preview_sha256: 'a'.repeat(64) });
            expect((await promise).size).toBe(file_size);
        }
    });

    it('cancels one seek independently and releases live reads on revocation', async () => {
        const { client, last, signal } = setup();
        const opened = client.open('movie.mp4', signal);
        const owner = last().transfer_id;
        client.accept({ type: 'file_read_opened', transfer_id: owner, file_size: 2 ** 33 });
        const reader = await opened;
        const seek = new AbortController();
        const first = reader.read(2 ** 32, 2, seek.signal);
        const old = last().transfer_id;
        seek.abort();
        await expect(first).rejects.toMatchObject({ name: 'AbortError' });
        expect(last()).toEqual({ type: 'transfer_cancel', transfer_id: old });
        expect(client.accept({ transferId: old, chunkIndex: 0, chunkData: new Uint8Array(2) })).toBe(false);
        const second = reader.read(7, 1, signal);
        client.accept({ transferId: last().transfer_id, chunkIndex: 0, chunkData: new Uint8Array([42]) });
        expect(new Uint8Array(await second)).toEqual(new Uint8Array([42]));
        client.accept({ type: 'transfer_error', transfer_id: owner, message: 'denied', error_code: deskErrorCodeEnum.PERMISSION_ERROR });
        expect(reader.signal.aborted).toBe(true);
        expect(() => reader.read(0, 1, signal)).toThrow('denied');
    });

    it('keeps a slow approval alive and resumes a reader after a long pause', async () => {
        vi.useFakeTimers();
        try {
            const { client, last, signal } = setup();
            const waiting = vi.fn();
            const opened = client.open('movie', signal, waiting);
            const id = last().transfer_id;
            for (let i = 0; i < 4; i++) {
                await vi.advanceTimersByTimeAsync(10000);
                client.accept({ type: 'file_read_state_changed', transfer_id: id });
            }
            expect(waiting).toHaveBeenCalledTimes(4);
            client.accept({ type: 'file_read_opened', transfer_id: id, file_size: 20 });
            const reader = await opened;
            await vi.advanceTimersByTimeAsync(60000);
            const part = reader.read(19, 1, signal);
            client.accept({ transferId: last().transfer_id, chunkIndex: 0, chunkData: new Uint8Array([17]) });
            expect([...new Uint8Array(await part)]).toEqual([17]);
            reader.close();
            expect(last()).toEqual({ type: 'close_file_read', transfer_id: id });
        } finally {
            vi.useRealTimers();
        }
    });

    it('cancels a pending open and ignores a late acknowledgement', async () => {
        const { client, last } = setup();
        const abort = new AbortController();
        const pending = client.open('movie', abort.signal);
        const id = last().transfer_id;
        abort.abort();
        await expect(pending).rejects.toMatchObject({ name: 'AbortError' });
        expect(last()).toEqual({ type: 'transfer_cancel', transfer_id: id });
        expect(client.accept({ type: 'file_read_opened', transfer_id: id, file_size: 100 })).toBe(false);
    });
});
