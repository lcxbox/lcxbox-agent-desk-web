import { act, renderHook } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { PreviewCache, usePreviewCache } from './preview-cache';
import { PreviewClient } from './preview-client';

const sha = 'a'.repeat(64);
const updated = 'b'.repeat(64);
const meta = { type: 'download_response' as const, file_name: 'notes.md', file_size: 1, chunk_size: 1, total_chunks: 1 };

function open(cache: PreviewCache, scope: string | undefined = 'device', path = '/notes.md') {
    const send = vi.fn();
    const client = new PreviewClient({ send, readyState: 'open' } as unknown as RTCDataChannel, scope || undefined);
    const controller = new AbortController();
    const pending = client.blob(path, 'text/plain', 1024, controller.signal, vi.fn(), undefined, cache);
    const request = JSON.parse(send.mock.calls[0][0]);
    const transfer_id = request.transfer_id;
    const complete = (version?: string, hit = false) => client.accept({
        type: 'transfer_complete', transfer_id, preview_sha256: version, preview_unchanged: hit,
    });
    function deliver(version: string, byte = 42) {
        client.accept({ ...meta, transfer_id });
        client.accept({ transferId: transfer_id, chunkIndex: 0, chunkData: Uint8Array.of(byte) });
        complete(version);
        return pending;
    }
    return { transfer_id, request, pending, client, controller, complete, deliver };
}

it('revalidates across channels and uses no binary frames on an exact match', async () => {
    const cache = new PreviewCache();
    const first = open(cache);
    expect(first.request).toMatchObject({ type: 'download_request', preview_limit: 1024 });
    expect(first.request.if_preview_sha256).toBeUndefined();
    const original = await first.deliver(sha);
    first.client.dispose();
    const again = open(cache);
    expect(again.request.if_preview_sha256).toBe(sha);
    expect(again.client.accept({ type: 'transfer_complete', transfer_id: first.transfer_id,
        preview_unchanged: true, preview_sha256: sha })).toBe(false);
    again.complete(sha, true);
    expect(await again.pending).toBe(original);
    const changed = open(cache);
    expect(changed.request.if_preview_sha256).toBe(sha);
    const replacement = await changed.deliver(updated, 7);
    expect(replacement).not.toBe(original);
    const last = open(cache);
    expect(last.request.if_preview_sha256).toBe(updated);
    last.complete(updated, true);
    expect(await last.pending).toBe(replacement);
});

it('never reuses a version on a different path, scope or uncacheable admission', async () => {
    const cache = new PreviewCache();
    await open(cache).deliver(sha);
    for (const [scope, path] of [['another', '/notes.md'], ['device', '/Notes.md'], ['', '/notes.md'], ['', '/notes.md']]) {
        const request = open(cache, scope, path);
        expect(request.request.if_preview_sha256).toBeUndefined();
        await request.deliver(updated);
    }
});

it.each(['denied', 'cancel', 'wrong version', 'mixed', 'no version', 'short', 'closed'])('evicts after %s', async failure => {
    const cache = new PreviewCache();
    await open(cache).deliver(sha);
    const { client, controller, pending, transfer_id, complete } = open(cache);
    if (failure === 'denied') client.accept({ type: 'transfer_error', transfer_id, error_code: 1, message: 'denied' });
    if (failure === 'cancel') controller.abort();
    if (failure === 'closed') client.dispose();
    if (failure === 'wrong version') complete(updated, true);
    if (failure === 'mixed' || failure === 'short' || failure === 'no version') {
        client.accept({ ...meta, transfer_id });
        if (failure === 'no version') client.accept({ transferId: transfer_id, chunkIndex: 0, chunkData: Uint8Array.of(1) });
        complete(failure === 'no version' ? undefined : sha, failure === 'mixed');
    }
    await expect(pending).rejects.toBeDefined();
    const retry = open(cache);
    expect(retry.request.if_preview_sha256).toBeUndefined();
    retry.complete(sha, true);
    await expect(retry.pending).rejects.toThrow('Invalid preview confirmation');
});

it('evicts the least recently used files under both limits and releases the page on exit', () => {
    const view = renderHook(usePreviewCache);
    const cache = view.result.current;
    const small = { blob: new Blob(['ok']), sha256: sha };
    for (let i = 0; i < 8; i++) cache.put(String(i), small);
    cache.put('0', cache.take('0')!);
    cache.put('8', small);
    expect(cache.take('1')).toBeUndefined();
    expect(cache.take('0')).toBe(small);
    const large = { blob: new Blob([new Uint8Array(13 * 1024 * 1024)]), sha256: updated };
    cache.put('a', large);
    cache.put('b', large);
    expect(cache.take('a')).toBeUndefined();
    expect(cache.take('b')).toBe(large);
    cache.put('frozen', small);
    act(() => { window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: true })); });
    expect(cache.take('frozen')).toBeUndefined();
    cache.put('leaving', small);
    view.unmount();
    expect(cache.take('leaving')).toBeUndefined();
});
