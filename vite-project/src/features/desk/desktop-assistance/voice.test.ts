import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DesktopTtsPlayer, decodeTtsPcmFrame } from './voice';

class FakeWebSocket {
    static OPEN = 1;
    static CLOSED = 3;
    static instances: FakeWebSocket[] = [];
    readyState = FakeWebSocket.OPEN;
    binaryType = 'arraybuffer';
    sent: string[] = [];
    closed = false;
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: unknown }) => void) | null = null;
    onclose: (() => void) | null = null;

    constructor(public url: string) {
        FakeWebSocket.instances.push(this);
    }

    send(data: string) {
        this.sent.push(data);
    }

    close() {
        this.readyState = FakeWebSocket.CLOSED;
        this.closed = true;
        this.onclose?.();
    }

    emitOpen() {
        this.onopen?.();
    }

    emitJson(obj: unknown) {
        this.onmessage?.({ data: JSON.stringify(obj) });
    }

    emitBinary(data: ArrayBuffer) {
        this.onmessage?.({ data });
    }
}

class FakeAudioBufferSourceNode {
    buffer: { duration: number } | null = null;
    onended: (() => void) | null = null;
    stopped = false;
    connect() {}
    start() {}
    stop() {
        this.stopped = true;
    }
}

class FakeAudioContext {
    static instances: FakeAudioContext[] = [];
    static sources: FakeAudioBufferSourceNode[] = [];
    currentTime = 0;
    destination = {};
    closed = false;

    constructor() {
        FakeAudioContext.instances.push(this);
    }

    createBuffer(_channels: number, length: number, sampleRate: number) {
        return {
            duration: length / sampleRate,
            copyToChannel() {},
        };
    }

    createBufferSource() {
        const src = new FakeAudioBufferSourceNode();
        FakeAudioContext.sources.push(src);
        return src;
    }

    close() {
        this.closed = true;
        return Promise.resolve();
    }
}

function makeFramedPcm(generation: bigint, sampleCount = 4): ArrayBuffer {
    const buf = new ArrayBuffer(8 + sampleCount * 2);
    const view = new DataView(buf);
    view.setBigUint64(0, generation, false);
    for (let i = 0; i < sampleCount; i += 1) {
        view.setInt16(8 + i * 2, 1000, true);
    }
    return buf;
}

describe('DesktopTtsPlayer five-layer protocol and PCM lifecycle', () => {
    beforeEach(() => {
        FakeWebSocket.instances = [];
        FakeAudioContext.instances = [];
        FakeAudioContext.sources = [];
        vi.stubGlobal('WebSocket', FakeWebSocket);
        vi.stubGlobal('AudioContext', FakeAudioContext);
        vi.stubGlobal('fetch', vi.fn(() => Promise.resolve({ ok: true, json: () => Promise.resolve({ success: true, code: 0, data: { cancelled: true } }) })));
    });

    afterEach(() => {
        vi.unstubAllGlobals();
    });

    it('decodes 8-byte big-endian generation header and rejects truncated frames', () => {
        const framed = makeFramedPcm(42n, 3);
        const decoded = decodeTtsPcmFrame(framed);
        expect(decoded?.playGeneration).toBe(42n);
        expect(decoded?.pcm.byteLength).toBe(6);
        expect(decodeTtsPcmFrame(new ArrayBuffer(7))).toBeNull();
    });

    it('keeps WS open after finish until queued PCM drains, then sends drained', () => {
        const onPlaying = vi.fn();
        const player = new DesktopTtsPlayer(onPlaying);
        player.play('obs-1', 'ans-1', 7);

        const ws = FakeWebSocket.instances[0];
        ws.emitOpen();
        const start = JSON.parse(ws.sent[0]);
        expect(start.type).toBe('start');
        expect(start.playback_id).toBeTruthy();
        expect(start.play_generation).toBe(7);

        // Stale generation binary frame is ignored.
        ws.emitBinary(makeFramedPcm(6n, 4));
        expect(FakeAudioContext.sources).toHaveLength(0);

        // Matching generation frame is scheduled.
        ws.emitBinary(makeFramedPcm(7n, 4));
        expect(FakeAudioContext.sources).toHaveLength(1);

        // Finish must NOT close WS while audio is still queued.
        ws.emitJson({ type: 'finish', playback_id: start.playback_id, sentence_seq: 0, play_generation: 7, billed_chars: 10 });
        expect(ws.closed).toBe(false);

        // Once local AudioBufferSourceNode ends, player sends drained and closes WS.
        FakeAudioContext.sources[0].onended?.();
        const drained = JSON.parse(ws.sent[1]);
        expect(drained).toEqual({
            type: 'drained',
            playback_id: start.playback_id,
            play_generation: 7,
        });
        expect(ws.closed).toBe(true);
        expect(onPlaying).toHaveBeenLastCalledWith(false);
    });

    it('stops and clears queued PCM on revoked event and abnormal WS close', () => {
        const onPlaying = vi.fn();
        const player = new DesktopTtsPlayer(onPlaying);
        player.play('obs-1', 'ans-1', 3);

        const ws = FakeWebSocket.instances[0];
        ws.emitOpen();
        const start = JSON.parse(ws.sent[0]);
        ws.emitBinary(makeFramedPcm(3n, 4));
        expect(FakeAudioContext.sources).toHaveLength(1);

        ws.emitJson({ type: 'revoked', playback_id: start.playback_id, play_generation: 3, reason: 'secure_desktop' });
        expect(FakeAudioContext.sources[0].stopped).toBe(true);
        expect(FakeAudioContext.instances[0].closed).toBe(true);
        expect(onPlaying).toHaveBeenLastCalledWith(false);

        // Abnormal close before drained also stops queued PCM.
        player.play('obs-1', 'ans-2', 4);
        const ws2 = FakeWebSocket.instances[1];
        ws2.emitOpen();
        ws2.emitBinary(makeFramedPcm(4n, 4));
        ws2.close();
        expect(FakeAudioContext.sources[1].stopped).toBe(true);
        expect(FakeAudioContext.instances[1].closed).toBe(true);
    });

    it('streams sentence_seq into same playback_id with ticket/turn_id/message_id and clears pending review on premature close', () => {
        const onPlaying = vi.fn();
        const onPremature = vi.fn();
        const player = new DesktopTtsPlayer(onPlaying, onPremature);

        player.play('obs-1', 'ans-1', 9, {
            ticket: 'short-ticket-1',
            turnId: 'turn-1',
            messageId: 'msg-1',
            sentenceSeq: 0,
        });
        const ws = FakeWebSocket.instances[0];
        expect(ws.url).toContain('ticket=short-ticket-1');
        ws.emitOpen();
        const s0 = JSON.parse(ws.sent[0]);
        expect(s0).toMatchObject({
            type: 'start',
            observation_id: 'obs-1',
            sentence_seq: 0,
            play_generation: 9,
            turn_id: 'turn-1',
            message_id: 'msg-1',
        });

        expect(player.enqueueSentence('ans-1b')).toBe(true);
        const s1 = JSON.parse(ws.sent[1]);
        expect(s1).toMatchObject({
            type: 'start',
            playback_id: s0.playback_id,
            sentence_seq: 1,
            play_generation: 9,
            turn_id: 'turn-1',
            message_id: 'msg-1',
        });

        // Finishing only sentence 0 must NOT send drained yet.
        ws.emitJson({ type: 'finish', playback_id: s0.playback_id, sentence_seq: 0, play_generation: 9, billed_chars: 12 });
        expect(ws.closed).toBe(false);

        // Premature close before sentence 1 completes notifies callback to clear PendingReview.
        ws.close();
        expect(onPremature).toHaveBeenCalledTimes(1);
    });
});
