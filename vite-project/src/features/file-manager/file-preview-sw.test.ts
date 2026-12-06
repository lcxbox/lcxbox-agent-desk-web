import { runInNewContext } from 'node:vm';
import { describe, expect, it, vi } from 'vitest';
import script from './file-preview-sw.js?raw';

const base = 'https://example.test/console/';
function worker() {
    let dispatch!: (event: unknown) => void;
    const bytes = Uint8Array.from([2, 3, 5, 7, 11]);
    const read = vi.fn();
    const postMessage = (_message: unknown, [port]: MessagePort[]) => {
        port.onmessage = ({ data }) => {
            if (data.type === 'cancel') { port.close(); return; }
            read(data.offset, data.length);
            port.postMessage({ bytes: bytes.slice(data.offset, data.offset + data.length).buffer });
        };
        port.postMessage({ size: bytes.length, mime: 'video/mp4' });
    };
    runInNewContext(script, { self: {
        registration: { scope: base }, clients: { get: (id: string) => id === 'owner' && { postMessage } },
        addEventListener: (name: string, handler: typeof dispatch) => { if (name === 'fetch') dispatch = handler; },
    }, Request, Response, Headers, MessageChannel, ReadableStream, setTimeout, clearTimeout, Uint8Array });
    return { read, fetch(range?: string, clientId = 'owner', path = '__file_preview__/id') {
        let response: Promise<Response> | undefined;
        dispatch({ clientId, request: new Request(base + path, { headers: range ? { Range: range } : {} }),
            respondWith: (value: Promise<Response>) => { response = value; } });
        return response;
    } };
}
describe('media service worker', () => {
    it.each([
        [undefined, 200, null, [2, 3, 5, 7, 11]],
        ['bytes=1-2', 206, 'bytes 1-2/5', [3, 5]],
        ['bytes=-2', 206, 'bytes 3-4/5', [7, 11]],
        ['bytes=2-', 206, 'bytes 2-4/5', [5, 7, 11]],
        ['bytes=5-', 416, 'bytes */5', []],
        ['bytes=1-2,3-4', 416, 'bytes */5', []],
    ] as const)('serves %s from the owning page', async (range, status, contentRange, expected) => {
        const { fetch, read } = worker();
        const response = (await fetch(range))!;
        expect(response.status).toBe(status);
        expect(response.headers.get('Cache-Control')).toBe('no-store');
        expect(response.headers.get('Content-Range')).toBe(contentRange);
        expect([...new Uint8Array(await response.arrayBuffer())]).toEqual(expected);
        expect(read).toHaveBeenCalledTimes(expected.length ? 1 : 0);
    });
    it('leaves unrelated URLs alone and requires an owning page', async () => {
        const { fetch, read } = worker();
        expect(fetch(undefined, 'owner', 'assets/image.jpg')).toBeUndefined();
        expect((await fetch(undefined, 'other'))?.status).toBe(404);
        expect(read).not.toHaveBeenCalled();
    });
});
