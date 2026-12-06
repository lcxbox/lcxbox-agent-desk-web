/* The preview owner lives in the requesting page, including after this worker restarts. */
self.addEventListener('install', event => event.waitUntil(self.skipWaiting()));
self.addEventListener('activate', event => event.waitUntil(self.clients.claim()));

function byteRange(header, size) {
    if (header === null) return { start: 0, end: size };
    const match = /^bytes=(\d*)-(\d*)$/.exec(header);
    if (!match || (!match[1] && !match[2]) || size === 0) return null;
    const start = match[1] ? Number(match[1]) : Math.max(0, size - Number(match[2]));
    const end = match[1] && match[2] ? Math.min(size, Number(match[2]) + 1) : size;
    return start < end && Number.isSafeInteger(start) && Number.isSafeInteger(end) ? { start, end } : null;
}

async function mediaResponse(event, id) {
    const { request } = event;
    const client = event.clientId && await self.clients.get(event.clientId);
    if (!client || request.signal.aborted || request.mode === 'navigate') return new Response(null, { status: 404 });
    const { port1: port, port2 } = new MessageChannel();
    let resolveReply, rejectReply;
    let initialTimeout;
    let closed = false;
    const close = () => {
        if (closed) return;
        closed = true;
        clearTimeout(initialTimeout);
        port.postMessage({ type: 'cancel' });
        port.close();
        request.signal.removeEventListener('abort', close);
        rejectReply?.(new Error('Preview closed'));
    };
    const receive = () => new Promise((resolve, reject) => {
        if (closed) return reject(new Error('Preview closed'));
        resolveReply = resolve;
        rejectReply = reject;
    });
    port.onmessage = ({ data }) => {
        if (data.error) close();
        else resolveReply?.(data);
    };
    request.signal.addEventListener('abort', close, { once: true });
    try {
        const first = receive();
        initialTimeout = setTimeout(close, 5000);
        client.postMessage({ type: 'file-preview', id }, [port2]);
        const { size, mime } = await first;
        clearTimeout(initialTimeout);
        const rangeHeader = request.headers.get('Range');
        const range = byteRange(rangeHeader, size);
        const headers = new Headers({ 'Accept-Ranges': 'bytes', 'Cache-Control': 'no-store', 'Content-Type': mime,
            'X-Content-Type-Options': 'nosniff' });
        if (!range) {
            headers.set('Content-Range', 'bytes */' + size);
            close();
            return new Response(null, { status: 416, headers });
        }
        const { start, end } = range;
        headers.set('Content-Length', String(end - start));
        if (rangeHeader) headers.set('Content-Range', 'bytes ' + start + '-' + (end - 1) + '/' + size);
        const init = { status: rangeHeader ? 206 : 200, headers };
        if (request.method === 'HEAD' || start === end) {
            close();
            return new Response(null, init);
        }
        let offset = start;
        return new Response(new ReadableStream({
            async pull(controller) {
                try {
                    const length = Math.min(end - offset, 128 * 1024);
                    const next = receive();
                    port.postMessage({ type: 'read', offset, length });
                    const { bytes } = await next;
                    if (bytes.byteLength !== length) throw new Error('Incomplete media');
                    controller.enqueue(new Uint8Array(bytes));
                    offset += length;
                    if (offset === end) { controller.close(); close(); }
                } catch (error) { controller.error(error); close(); }
            },
            cancel: close,
        }), init);
    } catch {
        close();
        return new Response(null, { status: 410, headers: { 'Cache-Control': 'no-store' } });
    }
}

self.addEventListener('fetch', event => {
    const { request } = event;
    const prefix = self.registration.scope + '__file_preview__/';
    if (!request.url.startsWith(prefix) || !['GET', 'HEAD'].includes(request.method)) return;
    event.respondWith(mediaResponse(event, request.url.slice(prefix.length)));
});
