import { v4 as uuid } from 'uuid';
import type { PreviewReader } from './preview-client';

const PRELOAD_BYTES = 2 * 1024 * 1024;

export async function prepareMediaWorker(signal: AbortSignal) {
    if (!navigator.serviceWorker || !window.isSecureContext) throw new Error('Service Worker unavailable');
    const base = new URL(import.meta.env.BASE_URL, window.location.origin);
    const script = new URL('file-preview-sw.js', base);
    const manager = navigator.serviceWorker;
    const ready = AbortSignal.any([signal, AbortSignal.timeout(10000)]);
    await new Promise<void>((resolve, reject) => {
        ready.throwIfAborted();
        const cleanup = () => {
            manager.removeEventListener('controllerchange', check);
            ready.removeEventListener('abort', abort);
        };
        const check = () => {
            if (manager.controller?.scriptURL === script.href) {
                cleanup();
                resolve();
            }
        };
        const fail = (error: unknown) => { cleanup(); reject(error); };
        const abort = () => fail(ready.reason);
        // Activation can claim the first page before registration resolves.
        manager.addEventListener('controllerchange', check);
        ready.addEventListener('abort', abort, { once: true });
        manager.register(script.href, { scope: base.pathname }).then(check, fail);
    });
    return base;
}

export function mediaSource(base: URL, reader: PreviewReader, mime: string, signal: AbortSignal, onFailure: (error: unknown) => void) {
    const id = uuid();
    let playing = false;
    let budget = PRELOAD_BYTES;
    let bufferedAhead = 0;
    const pulses = new EventTarget();
    const ports = new Set<() => void>();
    const wake = () => pulses.dispatchEvent(new Event('change'));
    const reserve = async (length: number, request: AbortSignal) => {
        request.throwIfAborted();
        while (document.hidden || (playing ? bufferedAhead >= 15 : budget < length)) {
            await new Promise<void>((resolve, reject) => {
                const cleanup = () => {
                    request.removeEventListener('abort', cancel);
                    pulses.removeEventListener('change', resume);
                };
                const cancel = () => { cleanup(); reject(request.reason); };
                const resume = () => { cleanup(); resolve(); };
                request.addEventListener('abort', cancel, { once: true });
                pulses.addEventListener('change', resume, { once: true });
            });
            request.throwIfAborted();
        }
        if (!playing) budget -= length;
    };
    const message = (event: MessageEvent) => {
        if (event.source !== navigator.serviceWorker.controller || event.data?.type !== 'file-preview' || event.data.id !== id) return;
        const port = event.ports[0];
        const request = new AbortController();
        const close = () => {
            request.abort();
            port.postMessage({ error: true });
            port.close();
            ports.delete(close);
        };
        ports.add(close);
        port.onmessage = async ({ data }) => {
            if (data.type === 'cancel') return close();
            try {
                await reserve(data.length, request.signal);
                const bytes = await reader.read(data.offset, data.length, request.signal);
                if (!request.signal.aborted) port.postMessage({ bytes }, [bytes]);
            } catch (error) {
                if (!request.signal.aborted) fail(error);
            }
        };
        port.postMessage({ size: reader.size, mime });
    };
    const fail = (error: unknown) => {
        dispose();
        onFailure(error);
    };
    const readerAborted = () => fail(reader.signal.reason);
    const dispose = () => {
        signal.removeEventListener('abort', dispose);
        reader.signal.removeEventListener('abort', readerAborted);
        navigator.serviceWorker.removeEventListener('message', message);
        document.removeEventListener('visibilitychange', wake);
        for (const close of ports) close();
        reader.close();
    };
    signal.throwIfAborted();
    reader.signal.throwIfAborted();
    reader.signal.addEventListener('abort', readerAborted, { once: true });
    signal.addEventListener('abort', dispose, { once: true });
    navigator.serviceWorker.addEventListener('message', message);
    document.addEventListener('visibilitychange', wake);
    return {
        dispose,
        update(media: HTMLMediaElement) {
            bufferedAhead = 0;
            for (let i = 0; i < media.buffered.length; i++) {
                if (media.buffered.start(i) <= media.currentTime && media.currentTime <= media.buffered.end(i)) {
                    bufferedAhead = media.buffered.end(i) - media.currentTime;
                    break;
                }
            }
            wake();
        },
        url: new URL('__file_preview__/' + id, base).href,
        play() { playing = true; wake(); },
        pause() { playing = false; budget = 0; },
        seek() { bufferedAhead = 0; budget = PRELOAD_BYTES; wake(); },
    };
}
