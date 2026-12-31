import { buildTtsWsUrl, cancelObservationTts } from './api';
import { MAX_BUFFERED_PCM_BYTES, MAX_PAUSE_MS } from './resumable-pause';
import { vadAssetFiles } from './vad-url';

const MAX_UTTERANCE_MS = 30_000;
const PCM_SAMPLE_RATE = 24_000;
const PCM_HEADER_BYTES = 8;
const BASE64_CHUNK_BYTES = 32 * 1024;

function makePlaybackId(observationId: string, playGeneration: number): string {
    const suffix = typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
        ? crypto.randomUUID()
        : `${Date.now()}-${Math.random().toString(16).slice(2)}`;
    return `${observationId}:${playGeneration}:${suffix}`;
}

export function decodeTtsPcmFrame(buffer: ArrayBuffer): { playGeneration: bigint; pcm: ArrayBuffer } | null {
    if (buffer.byteLength < PCM_HEADER_BYTES) return null;
    const view = new DataView(buffer);
    const playGeneration = view.getBigUint64(0, false);
    return {
        playGeneration,
        pcm: buffer.slice(PCM_HEADER_BYTES),
    };
}

export function encodePcm16WavBase64(samples: Float32Array, sampleRate = 16_000): string {
    const numSamples = samples.length;
    const buffer = new ArrayBuffer(44 + numSamples * 2);
    const view = new DataView(buffer);
    const writeString = (offset: number, value: string) => {
        for (let i = 0; i < value.length; i += 1) {
            view.setUint8(offset + i, value.charCodeAt(i));
        }
    };
    writeString(0, 'RIFF');
    view.setUint32(4, 36 + numSamples * 2, true);
    writeString(8, 'WAVE');
    writeString(12, 'fmt ');
    view.setUint32(16, 16, true);
    view.setUint16(20, 1, true);
    view.setUint16(22, 1, true);
    view.setUint32(24, sampleRate, true);
    view.setUint32(28, sampleRate * 2, true);
    view.setUint16(32, 2, true);
    view.setUint16(34, 16, true);
    writeString(36, 'data');
    view.setUint32(40, numSamples * 2, true);
    let offset = 44;
    for (let i = 0; i < numSamples; i += 1) {
        const clamped = Math.max(-1, Math.min(1, samples[i]));
        view.setInt16(offset, clamped < 0 ? clamped * 0x8000 : clamped * 0x7fff, true);
        offset += 2;
    }
    const bytes = new Uint8Array(buffer);
    const parts: string[] = [];
    for (let i = 0; i < bytes.length; i += BASE64_CHUNK_BYTES) {
        const chunk = bytes.subarray(i, Math.min(i + BASE64_CHUNK_BYTES, bytes.length));
        parts.push(String.fromCharCode(...chunk));
    }
    return btoa(parts.join(''));
}

/**
 * Lazy-loaded Silero VAD dictation controller. Never loads WASM or ONNX assets
 * until the user explicitly turns on dictation. Stops cleanly on teardown or
 * late permission resolution.
 */
export class DesktopDictationController {
    private vad: { start: () => void; pause: () => void; destroy: () => void } | null = null;
    private stream: MediaStream | null = null;
    private disposed = false;
    private utteranceTimer: number | null = null;
    private actualEchoCancellation: string | boolean | null = null;

    get echoCancellationSetting() {
        return this.actualEchoCancellation;
    }

    async start(callbacks: {
        onSpeechRealStart: () => void;
        onSpeechCancelled?: () => void;
        onUtteranceTimeout?: () => void;
        onUtterance: (wavBase64: string) => void;
        onError: (err: unknown) => void;
    }): Promise<void> {
        this.disposed = false;
        if (!navigator.mediaDevices?.getUserMedia) {
            throw new Error('microphone_secure_context_required');
        }
        const preferredConstraints: MediaTrackConstraints = {
            channelCount: 1,
            noiseSuppression: true,
            echoCancellation: { ideal: 'all' } as unknown as boolean,
        };
        let stream: MediaStream;
        try {
            stream = await navigator.mediaDevices.getUserMedia({ audio: preferredConstraints });
        } catch {
            stream = await navigator.mediaDevices.getUserMedia({
                audio: { channelCount: 1, noiseSuppression: true, echoCancellation: true },
            });
        }
        if (this.disposed) {
            stream.getTracks().forEach(t => t.stop());
            return;
        }
        this.stream = stream;
        const track = stream.getAudioTracks()[0];
        this.actualEchoCancellation = track?.getSettings?.().echoCancellation ?? null;

        try {
            const vadModule = await import('@ricky0123/vad-web');
            if (this.disposed) {
                this.stop();
                return;
            }
            const assets = vadAssetFiles(import.meta.env.BASE_URL, __DESKTOP_VAD_PATH__);
            const vad = await vadModule.MicVAD.new({
                getStream: async () => stream,
                pauseStream: async () => {},
                resumeStream: async () => stream,
                baseAssetPath: assets.baseAssetPath,
                onnxWASMBasePath: assets.onnxWASMBasePath,
                model: 'v5',
                preSpeechPadMs: 300,
                minSpeechMs: 250,
                redemptionMs: 800,
                onSpeechRealStart: () => {
                    if (this.disposed) return;
                    if (this.utteranceTimer !== null) window.clearTimeout(this.utteranceTimer);
                    this.utteranceTimer = window.setTimeout(() => {
                        this.clearUtteranceTimer();
                        if (!this.disposed) callbacks.onUtteranceTimeout?.();
                    }, MAX_UTTERANCE_MS);
                    callbacks.onSpeechRealStart();
                },
                onSpeechEnd: (audio: Float32Array) => {
                    this.clearUtteranceTimer();
                    if (this.disposed) return;
                    if (audio.length === 0 || audio.length > (MAX_UTTERANCE_MS / 1000) * 16_000) {
                        callbacks.onSpeechCancelled?.();
                        return;
                    }
                    callbacks.onUtterance(encodePcm16WavBase64(audio, 16_000));
                },
                onVADMisfire: () => {
                    this.clearUtteranceTimer();
                    if (!this.disposed) callbacks.onSpeechCancelled?.();
                },
            });
            if (this.disposed) {
                vad.destroy();
                this.stop();
                return;
            }
            this.vad = vad;
            vad.start();
        } catch (err) {
            this.stop();
            callbacks.onError(err);
            throw err;
        }
    }

    stop(): void {
        this.disposed = true;
        this.clearUtteranceTimer();
        if (this.vad) {
            try {
                this.vad.pause();
                this.vad.destroy();
            } catch {
                // Ignore teardown failures from already closed worklets.
            }
            this.vad = null;
        }
        if (this.stream) {
            this.stream.getTracks().forEach(t => t.stop());
            this.stream = null;
        }
    }

    private clearUtteranceTimer(): void {
        if (this.utteranceTimer !== null) {
            window.clearTimeout(this.utteranceTimer);
            this.utteranceTimer = null;
        }
    }
}

type ScheduledPcmChunk = {
    pcm: Int16Array;
    startTime: number;
    endTime: number;
};

export type DesktopTtsPlayOptions = {
    ticket?: string;
    turnId?: string;
    messageId?: string;
    sentenceSeq?: number;
};

/**
 * Authenticated host TTS WebSocket player for 24 kHz mono 16-bit PCM chunks.
 * Supports streaming multiple `sentence_seq` values into the active `playback_id`,
 * short-lived WS tickets, optional `turn_id` / `message_id`, and premature
 * disconnect callbacks that clear temporary `PendingReview` state.
 */
export class DesktopTtsPlayer {
    private ws: WebSocket | null = null;
    private ctx: AudioContext | null = null;
    private nextStartTime = 0;
    private activeObservationId: string | null = null;
    private activeAnswerId: string | null = null;
    private activePlaybackId: string | null = null;
    private activePlayGeneration = 0;
    private activeTurnId: string | null = null;
    private activeMessageId: string | null = null;
    private activeTicket: string | undefined = undefined;
    private pendingSentences = new Set<number>();
    private nextSentenceSeq = 0;
    private synthesisFinished = false;
    private drainedSent = false;
    private onPlayingChange?: (playing: boolean) => void;
    private onPrematureDisconnect?: () => void;
    private sources = new Set<AudioBufferSourceNode>();
    private scheduledChunks: ScheduledPcmChunk[] = [];
    private pausedPcm: Int16Array[] = [];
    private pausedBytes = 0;
    private paused = false;
    private pauseTimer: number | null = null;
    private onPauseAbort?: () => void;

    constructor(onPlayingChange?: (playing: boolean) => void, onPrematureDisconnect?: () => void) {
        this.onPlayingChange = onPlayingChange;
        this.onPrematureDisconnect = onPrematureDisconnect;
    }

    get isPlaying(): boolean {
        return this.ctx !== null && (this.ws !== null || this.sources.size > 0 || this.paused);
    }

    get currentPlayback(): { observationId: string; answerId: string; playbackId: string | null; playGeneration: number } | null {
        if (!this.activeObservationId || !this.activeAnswerId || this.activePlayGeneration <= 0) {
            return null;
        }
        return {
            observationId: this.activeObservationId,
            answerId: this.activeAnswerId,
            playbackId: this.activePlaybackId,
            playGeneration: this.activePlayGeneration,
        };
    }

    play(
        observationId: string,
        answerId: string,
        playGeneration: number,
        options?: DesktopTtsPlayOptions,
    ): void {
        const sentenceSeq = options?.sentenceSeq ?? 0;
        const canAppendSentence = sentenceSeq > 0
            && this.ws !== null
            && this.activeObservationId === observationId
            && this.activePlayGeneration === playGeneration
            && this.activePlaybackId !== null
            && (this.ws.readyState === WebSocket.OPEN || this.ws.readyState === WebSocket.CONNECTING);
        if (canAppendSentence && this.activePlaybackId) {
            this.activeAnswerId = answerId;
            if (options?.turnId) this.activeTurnId = options.turnId;
            if (options?.messageId) this.activeMessageId = options.messageId;
            this.pendingSentences.add(sentenceSeq);
            this.nextSentenceSeq = Math.max(this.nextSentenceSeq, sentenceSeq + 1);
            this.synthesisFinished = false;
            const payload = JSON.stringify({
                type: 'start',
                observation_id: observationId,
                answer_id: answerId,
                playback_id: this.activePlaybackId,
                sentence_seq: sentenceSeq,
                play_generation: playGeneration,
                ...(this.activeTurnId ? { turn_id: this.activeTurnId } : {}),
                ...(this.activeMessageId ? { message_id: this.activeMessageId } : {}),
            });
            if (this.ws?.readyState === WebSocket.OPEN) {
                this.ws.send(payload);
            }
            return;
        }

        this.stop(true, true);
        const playbackId = makePlaybackId(observationId, playGeneration);
        this.activeObservationId = observationId;
        this.activeAnswerId = answerId;
        this.activePlaybackId = playbackId;
        this.activePlayGeneration = playGeneration;
        this.activeTurnId = options?.turnId ?? null;
        this.activeMessageId = options?.messageId ?? null;
        this.activeTicket = options?.ticket;
        this.pendingSentences = new Set([sentenceSeq]);
        this.nextSentenceSeq = sentenceSeq + 1;
        this.synthesisFinished = false;
        this.drainedSent = false;
        const ctx = new AudioContext({ sampleRate: PCM_SAMPLE_RATE });
        this.ctx = ctx;
        this.nextStartTime = ctx.currentTime;

        const ws = new WebSocket(buildTtsWsUrl(this.activeTicket));
        ws.binaryType = 'arraybuffer';
        this.ws = ws;
        this.onPlayingChange?.(true);

        ws.onopen = () => {
            if (this.activePlayGeneration !== playGeneration || this.activePlaybackId !== playbackId) {
                ws.close();
                return;
            }
            ws.send(
                JSON.stringify({
                    type: 'start',
                    observation_id: observationId,
                    answer_id: answerId,
                    playback_id: playbackId,
                    sentence_seq: sentenceSeq,
                    play_generation: playGeneration,
                    ...(this.activeTurnId ? { turn_id: this.activeTurnId } : {}),
                    ...(this.activeMessageId ? { message_id: this.activeMessageId } : {}),
                }),
            );
        };
        ws.onmessage = (event) => {
            if (this.activePlayGeneration !== playGeneration || this.activePlaybackId !== playbackId) return;
            if (event.data instanceof ArrayBuffer) {
                const decoded = decodeTtsPcmFrame(event.data);
                if (!decoded || decoded.playGeneration !== BigInt(playGeneration)) {
                    return;
                }
                this.enqueuePcm(decoded.pcm, playGeneration);
                return;
            }
            if (typeof event.data === 'string') {
                try {
                    const msg = JSON.parse(event.data) as {
                        type?: string;
                        playback_id?: string;
                        sentence_seq?: number;
                        play_generation?: number;
                    };
                    if (msg.playback_id && msg.playback_id !== playbackId) return;
                    if (typeof msg.play_generation === 'number' && msg.play_generation !== playGeneration) return;
                    if (msg.type === 'finish') {
                        if (typeof msg.sentence_seq === 'number') {
                            this.pendingSentences.delete(msg.sentence_seq);
                        } else {
                            this.pendingSentences.clear();
                        }
                        if (this.pendingSentences.size === 0) {
                            // Do NOT close the WS until local PCM drains so host
                            // revocation frames still reach queued/paused audio.
                            this.synthesisFinished = true;
                            this.maybeFinishDrain(playbackId, playGeneration);
                        }
                    } else if (msg.type === 'revoked' || msg.type === 'error') {
                        this.stop(false);
                        this.onPrematureDisconnect?.();
                    }
                } catch {
                    // Ignore malformed control frames.
                }
            }
        };
        ws.onclose = () => {
            if (this.ws === ws) this.ws = null;
            if (this.activePlayGeneration !== playGeneration || this.activePlaybackId !== playbackId) {
                return;
            }
            // Abnormal close before sending `drained` invalidates local queued
            // and paused PCM and clears temporary PendingReview state.
            if (!this.drainedSent) {
                this.stop(false);
                this.onPrematureDisconnect?.();
                return;
            }
            if (!this.paused && this.sources.size === 0) {
                this.onPlayingChange?.(false);
            }
        };
    }

    /** Append the next sentence into the current active `playback_id` stream. */
    enqueueSentence(answerId: string, options?: Omit<DesktopTtsPlayOptions, 'sentenceSeq'>): boolean {
        if (!this.activeObservationId || !this.activePlaybackId || this.activePlayGeneration <= 0) {
            return false;
        }
        const seq = this.nextSentenceSeq;
        this.play(this.activeObservationId, answerId, this.activePlayGeneration, {
            ...options,
            sentenceSeq: seq,
        });
        return true;
    }

    private maybeFinishDrain(playbackId: string, playGeneration: number): void {
        if (
            !this.synthesisFinished
            || this.paused
            || this.sources.size > 0
            || this.activePlaybackId !== playbackId
            || this.activePlayGeneration !== playGeneration
        ) {
            return;
        }
        if (!this.drainedSent && this.ws && this.ws.readyState === WebSocket.OPEN) {
            this.drainedSent = true;
            this.ws.send(
                JSON.stringify({
                    type: 'drained',
                    playback_id: playbackId,
                    play_generation: playGeneration,
                }),
            );
            this.ws.close();
            this.ws = null;
        }
        this.activeObservationId = null;
        this.activeAnswerId = null;
        this.activePlaybackId = null;
        this.onPlayingChange?.(false);
    }

    /**
     * Pause local audio output without closing the upstream TTS stream and
     * retain unplayed PCM samples from the current `AudioContext.currentTime`
     * offset. Cancels automatically if the pause exceeds 3s or 240,000 bytes.
     */
    pauseForBargeIn(onAbort: () => void): number | null {
        const ctx = this.ctx;
        if (!ctx || this.paused) return null;
        const now = ctx.currentTime;
        const retained: Int16Array[] = [];
        let retainedBytes = 0;

        for (const source of this.sources) {
            source.onended = null;
            try {
                source.stop();
            } catch {
                // Ignore already ended buffer sources.
            }
        }
        this.sources.clear();

        for (const chunk of this.scheduledChunks) {
            if (chunk.endTime <= now) continue;
            if (chunk.startTime <= now) {
                const playedSamples = Math.min(
                    chunk.pcm.length,
                    Math.max(0, Math.floor((now - chunk.startTime) * PCM_SAMPLE_RATE)),
                );
                if (playedSamples < chunk.pcm.length) {
                    const tail = chunk.pcm.slice(playedSamples);
                    retained.push(tail);
                    retainedBytes += tail.byteLength;
                }
            } else {
                retained.push(chunk.pcm);
                retainedBytes += chunk.pcm.byteLength;
            }
        }
        this.scheduledChunks = [];

        if (retainedBytes > MAX_BUFFERED_PCM_BYTES) {
            this.stop(true);
            onAbort();
            return null;
        }
        this.pausedPcm = retained;
        this.pausedBytes = retainedBytes;
        this.paused = true;
        this.onPauseAbort = onAbort;
        this.clearPauseTimer();
        this.pauseTimer = window.setTimeout(() => {
            if (!this.paused) return;
            const cb = this.onPauseAbort;
            this.stop(true);
            cb?.();
        }, MAX_PAUSE_MS);
        return retainedBytes;
    }

    resumeFromPause(): boolean {
        const ctx = this.ctx;
        if (!this.paused || !ctx) return false;
        this.clearPauseTimer();
        this.onPauseAbort = undefined;
        this.paused = false;
        const chunks = this.pausedPcm;
        this.pausedPcm = [];
        this.pausedBytes = 0;
        const generation = this.activePlayGeneration;
        this.nextStartTime = ctx.currentTime;
        for (const pcm of chunks) {
            this.schedulePcm16(ctx, pcm, generation);
        }
        if (chunks.length === 0 && this.sources.size === 0 && this.activePlaybackId) {
            this.maybeFinishDrain(this.activePlaybackId, generation);
        }
        return true;
    }

    stop(notifyHost: boolean, suppressCallback = false): void {
        const obsId = this.activeObservationId;
        const playbackId = this.activePlaybackId;
        const gen = this.activePlayGeneration;
        this.activeObservationId = null;
        this.activeAnswerId = null;
        this.activePlaybackId = null;
        this.activeTurnId = null;
        this.activeMessageId = null;
        this.pendingSentences.clear();
        this.nextSentenceSeq = 0;
        this.activePlayGeneration += 1;
        this.synthesisFinished = false;
        this.drainedSent = false;
        this.clearPauseTimer();
        this.paused = false;
        this.pausedPcm = [];
        this.pausedBytes = 0;
        this.scheduledChunks = [];
        this.onPauseAbort = undefined;

        if (this.ws) {
            if (notifyHost && this.ws.readyState === WebSocket.OPEN && gen > 0 && playbackId) {
                this.ws.send(
                    JSON.stringify({
                        type: 'cancel',
                        playback_id: playbackId,
                        play_generation: gen,
                    }),
                );
            }
            this.ws.close();
            this.ws = null;
        }
        if (notifyHost && obsId && gen > 0) {
            void cancelObservationTts(obsId, gen, playbackId).catch(() => {});
        }
        for (const source of this.sources) {
            source.onended = null;
            try {
                source.stop();
            } catch {
                // Ignore already ended buffer sources.
            }
        }
        this.sources.clear();
        if (this.ctx) {
            void this.ctx.close().catch(() => {});
            this.ctx = null;
        }
        if (!suppressCallback) {
            this.onPlayingChange?.(false);
        }
    }

    private clearPauseTimer(): void {
        if (this.pauseTimer !== null) {
            window.clearTimeout(this.pauseTimer);
            this.pauseTimer = null;
        }
    }

    private enqueuePcm(buffer: ArrayBuffer, playGeneration: number): void {
        const ctx = this.ctx;
        if (!ctx || this.activePlayGeneration !== playGeneration) return;
        const pcm16 = new Int16Array(buffer.slice(0));
        if (pcm16.length === 0) return;

        if (this.paused) {
            const nextBytes = this.pausedBytes + pcm16.byteLength;
            if (nextBytes > MAX_BUFFERED_PCM_BYTES) {
                const cb = this.onPauseAbort;
                this.stop(true);
                cb?.();
                return;
            }
            this.pausedPcm.push(pcm16);
            this.pausedBytes = nextBytes;
            return;
        }

        this.schedulePcm16(ctx, pcm16, playGeneration);
    }

    private schedulePcm16(ctx: AudioContext, pcm16: Int16Array, playGeneration: number): void {
        const float32 = new Float32Array(pcm16.length);
        for (let i = 0; i < pcm16.length; i += 1) {
            float32[i] = pcm16[i] / 0x8000;
        }
        const audioBuffer = ctx.createBuffer(1, float32.length, PCM_SAMPLE_RATE);
        audioBuffer.copyToChannel(float32, 0);
        const source = ctx.createBufferSource();
        source.buffer = audioBuffer;
        source.connect(ctx.destination);
        const now = ctx.currentTime;
        const startAt = Math.max(now, this.nextStartTime);
        const endAt = startAt + audioBuffer.duration;
        this.nextStartTime = endAt;
        this.scheduledChunks = this.scheduledChunks.filter((c) => c.endTime > now);
        this.scheduledChunks.push({ pcm: pcm16, startTime: startAt, endTime: endAt });
        this.sources.add(source);
        source.onended = () => {
            this.sources.delete(source);
            if (!this.paused && this.activePlayGeneration === playGeneration && this.sources.size === 0) {
                if (this.synthesisFinished && this.activePlaybackId) {
                    this.maybeFinishDrain(this.activePlaybackId, playGeneration);
                } else if (!this.ws) {
                    this.onPlayingChange?.(false);
                }
            }
        };
        source.start(startAt);
    }
}
