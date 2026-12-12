import { act, cleanup, renderHook } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { PreviewCache } from './preview-cache';
import { useFileTransfer } from './use-file-transfer';
import { binaryChunk, installSignalingStubs, latestSocket, openChannel, parseSent, restoreSignalingStubs } from './__tests__/harness';

it('isolates conditional reads by admitted organization and desktop, excluding temporary grants', async () => {
    const saved = installSignalingStubs();
    const cache = new PreviewCache();
    const digest = 'a'.repeat(64);
    const { saveSessionGrant, clearSessionGrant } = await import('../desk/session-grant');
    try {
        async function request(org: number | undefined, target: string | null | undefined, hit: boolean) {
            const view = renderHook(() => useFileTransfer('desk-A', org, target));
            const signal = new AbortController().signal;
            const preparing = view.result.current.preparePreview(signal);
            const channel = await openChannel();
            const client = await preparing;
            const pending = client.blob('/file', 'text/plain', 1024, signal, vi.fn(), undefined, cache);
            const { transfer_id, if_preview_sha256 } = parseSent(channel.textSent[0]);
            expect(if_preview_sha256).toBe(hit ? digest : undefined);
            expect(latestSocket().readyState).toBe(WebSocket.OPEN);
            act(() => {
                if (!hit) {
                    channel.onmessage({ data: JSON.stringify({ type: 'download_response', transfer_id,
                        file_name: 'file', file_size: 1, chunk_size: 128, total_chunks: 1 }) });
                    channel.onmessage({ data: binaryChunk(transfer_id, 0, Uint8Array.of(65)) });
                }
                channel.onmessage({ data: JSON.stringify({ type: 'transfer_complete', transfer_id, preview_sha256: digest,
                    preview_unchanged: hit }) });
            });
            expect((await pending).size).toBe(1);
            view.unmount();
        }
        await request(5, 'desktop', false);
        await request(5, 'desktop', true);
        await request(6, 'desktop', false);
        await request(5, 'other', false);
        await request(5, undefined, false);
        await request(5, null, false);
        await request(5, null, true);
        saveSessionGrant('desk-A', { grantSessionId: 'test-grant', principalKey: 'user', accessCeiling: null, source: 'support' });
        await request(5, 'desktop', false);
        await request(5, 'desktop', false);
    } finally {
        clearSessionGrant('desk-A');
        cleanup();
        restoreSignalingStubs(saved);
    }
});
