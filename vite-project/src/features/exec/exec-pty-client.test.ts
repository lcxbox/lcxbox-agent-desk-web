import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { deskErrorCodeEnum } from '@/services/types';
import { ExecPtyClient, encodeFrame, decodeFrame, ptyWireErrorCode, websocketUrl } from './exec-pty-client';

describe('exec PTY wire', () => {
    it('keeps opaque input outside metadata and round-trips arbitrary bytes', () => {
        const canary = new Uint8Array([0, 0xff, 0x80, 0x41, 0x0a]);
        const frame = encodeFrame(1, {
            stream_id: 'stream-1',
            execution_generation: 'generation-1',
            session_target_id: 'session-1',
            registration_generation: 2,
            worker_incarnation: 3,
            sequence: 0,
        }, canary);
        const bytes = new Uint8Array(frame);
        const metadataLength = new DataView(frame).getUint32(8, true);
        const metadata = new TextDecoder().decode(bytes.subarray(16, 16 + metadataLength));
        expect(metadata).not.toContain('sensitive');
        expect(metadata).not.toContain(String.fromCharCode(...canary));

        const decoded = decodeFrame(frame);
        expect(decoded?.kind).toBe(1);
        expect([...decoded!.data]).toEqual([...canary]);
    });

    it('rejects a frame whose declared length does not match its payload', () => {
        const frame = encodeFrame(2, {
            stream_id: 'stream-1',
            execution_generation: 'generation-1',
        });
        const corrupt = frame.slice(0);
        new DataView(corrupt).setUint32(12, 1, true);
        expect(decodeFrame(corrupt)).toBeNull();
    });
});


describe('exec PTY device routing', () => {
    it('routes agent carriers by their original permission instead of a page device', () => {
        const url = new URL(websocketUrl({ deviceId: 'current-device-b', permission: { runId: 'original-run', requestId: 'original-request' } }));
        expect(url.searchParams.get('device_id')).toBeNull();
        expect(url.searchParams.get('permission_run_id')).toBe('original-run');
        expect(url.searchParams.get('permission_request_id')).toBe('original-request');
        expect(url.searchParams.get('api_version')).toBe('1');
        expect(url.searchParams.get('operation_system')).toBe('Web');
        expect(new URL(websocketUrl({ deviceId: 'terminal-device' })).searchParams.get('device_id')).toBe('terminal-device');
    });
});

describe('exec PTY client version rejection', () => {
    let originalWebSocket: typeof WebSocket;

    class StubSocket {
        static readonly CONNECTING = 0;
        static readonly OPEN = 1;
        static readonly CLOSING = 2;
        static readonly CLOSED = 3;
        static latest: StubSocket | null = null;
        readyState = StubSocket.OPEN;
        binaryType = 'arraybuffer';
        onopen: (() => void) | null = null;
        onmessage: ((ev: { data: unknown }) => void) | null = null;
        onerror: (() => void) | null = null;
        onclose: (() => void) | null = null;
        sent: unknown[] = [];
        closed = false;
        constructor(public url: string) {
            StubSocket.latest = this;
        }
        send(data: unknown) {
            this.sent.push(data);
        }
        close() {
            this.closed = true;
            this.readyState = WebSocket.CLOSED;
        }
    }

    beforeEach(() => {
        originalWebSocket = globalThis.WebSocket;
        (globalThis as any).WebSocket = StubSocket;
        StubSocket.latest = null;
    });

    afterEach(() => {
        globalThis.WebSocket = originalWebSocket;
    });

    it('maps client_version_unsupported and client_version_rejected wire codes', () => {
        expect(ptyWireErrorCode('client_version_unsupported')).toBe(
            deskErrorCodeEnum.CLIENT_VERSION_UNSUPPORTED,
        );
        expect(ptyWireErrorCode('client_version_rejected')).toBe(
            deskErrorCodeEnum.CLIENT_VERSION_REJECTED,
        );
        expect(ptyWireErrorCode('prepare_rejected')).toBeUndefined();
    });

    it('fails prepare with ExecPtyError carrying 126 when rejected before ready', async () => {
        const onPhase = vi.fn();
        const client = new ExecPtyClient({
            onPhase,
            onOpened: vi.fn(),
            onClosed: vi.fn(),
        });

        const promise = client.prepare({
            browserConnectionId: 'browser-1',
            targetConnectionId: 'desk-1',
            execRequestId: 'exec-1',
        });

        const socket = StubSocket.latest!;
        socket.onopen?.();
        socket.onmessage?.({
            data: JSON.stringify({
                type: 'error',
                code: 'client_version_unsupported',
                message: 'Client API version 0 is unsupported',
            }),
        });

        await expect(promise).rejects.toMatchObject({
            name: 'ExecPtyError',
            code: deskErrorCodeEnum.CLIENT_VERSION_UNSUPPORTED,
            message: 'Client API version 0 is unsupported',
        });
        expect(onPhase).toHaveBeenCalledWith(
            'error',
            'Client API version 0 is unsupported',
            deskErrorCodeEnum.CLIENT_VERSION_UNSUPPORTED,
        );
        expect(socket.closed).toBe(true);
    });

    it('handles mid-stream client_version_rejected error frame after ready', async () => {
        const onPhase = vi.fn();
        const client = new ExecPtyClient({
            onPhase,
            onOpened: vi.fn(),
            onClosed: vi.fn(),
        });

        const promise = client.prepare({
            browserConnectionId: 'browser-1',
            targetConnectionId: 'desk-1',
            execRequestId: 'exec-1',
        });

        const socket = StubSocket.latest!;
        socket.onopen?.();
        socket.onmessage?.({
            data: JSON.stringify({
                type: 'ready',
                carrier_id: 'carrier-1',
                exec_request_id: 'exec-1',
            }),
        });
        await expect(promise).resolves.toBe('carrier-1');

        socket.onmessage?.({
            data: JSON.stringify({
                type: 'error',
                code: 'client_version_rejected',
                message: 'Blocked by policy',
            }),
        });
        expect(onPhase).toHaveBeenLastCalledWith(
            'error',
            'Blocked by policy',
            deskErrorCodeEnum.CLIENT_VERSION_REJECTED,
        );
        expect(socket.closed).toBe(true);
    });
});
