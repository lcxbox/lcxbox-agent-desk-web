import { buildTtsWsUrl, cancelObservationTts } from './api';
import { MAX_BUFFERED_PCM_BYTES, MAX_PAUSE_MS } from './resumable-pause';
import { vadAssetFiles } from './vad-url';

const MAX_UTTERANCE_MS = 30_000;
const PCM_SAMPLE_RATE = 24_000;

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
    let binary = '';
    for (let i = 0; i < bytes.length; i += 1) {
        binary += String.fromCharCode(bytes[i]);
    }
    return btoa(binary);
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

/**
 * Authenticated host TTS WebSocket player for 24 kHz mono 16-bit PCM chunks.
 * Defaults to immediate local stop and host cancellation on barge-in. Also
 * supports optional sample-offset pause/resume without re-requesting TTS.
 */
export class DesktopTtsPlayer {
    private ws: WebSocket | null = null;
    private ctx: AudioContext | null = null;
    private nextStartTime = 0;
    private activeObservationId: string | null = null;
    private activeAnswerId: string | null = null;
    private activePlayGeneration = 0;
    private onPlayingChange?: (playing: boolean) => void;
    private sources = new Set<AudioBufferSourceNode>();
    private scheduledChunks: ScheduledPcmChunk[] = [];
    private pausedPcm: Int16Array[] = [];
    private pausedBytes = 0;
    private paused = false;
    private pauseTimer: number | null = null;
    private onPauseAbort?: () => void;

    constructor(onPlayingChange?: (playing: boolean) => void) {
        this.onPlayingChange = onPlayingChange;
    }

    get isPlaying(): boolean {
        return this.ctx !== null && (this.ws !== null || this.sources.size > 0 || this.paused);
    }

    get currentPlayback(): { observationId: string; answerId: string; playGeneration: number } | null {
        if (!this.activeObservationId || !this.activeAnswerId || this.activePlayGeneration <= 0) {
            return null;
        }
        return {
            observationId: this.activeObservationId,
            answerId: this.activeAnswerId,
            playGeneration: this.activePlayGeneration,
        };
    }

    play(observationId: string, answerId: string, playGeneration: number): void {
        this.stop(true, true);
        this.activeObservationId = observationId;
        this.activeAnswerId = answerId;
        this.activePlayGeneration = playGeneration;
        const ctx = new AudioContext({ sampleRate: PCM_SAMPLE_RATE });
        this.ctx = ctx;
        this.nextStartTime = ctx.currentTime;

        const ws = new WebSocket(buildTtsWsUrl());
        ws.binaryType = 'arraybuffer';
        this.ws = ws;
        this.onPlayingChange?.(true);

        ws.onopen = () => {
            if (this.activePlayGeneration !== playGeneration) {
                ws.close();
                return;
            }
            ws.send(
                JSON.stringify({
                    type: 'start',
                    observation_id: observationId,
                    answer_id: answerId,
                    play_generation: playGeneration,
                }),
            );
        };
        ws.onmessage = (event) => {
            if (this.activePlayGeneration !== playGeneration) return;
            if (event.data instanceof ArrayBuffer) {
                this.enqueuePcm(event.data, playGeneration);
                return;
            }
            if (typeof event.data === 'string') {
                try {
                    const msg = JSON.parse(event.data) as { type?: string };
                    if (msg.type === 'finish' || msg.type === 'error') {
                        ws.close();
                        this.ws = null;
                        if (!this.paused && this.sources.size === 0) {
                            this.onPlayingChange?.(false);
                        }
                    }
                } catch {
                    // Ignore malformed control frames.
                }
            }
        };
        ws.onclose = () => {
            if (this.ws === ws) this.ws = null;
            if (!this.paused && this.activePlayGeneration === playGeneration && this.sources.size === 0) {
                this.onPlayingChange?.(false);
            }
        };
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
        if (chunks.length === 0 && !this.ws && this.sources.size === 0) {
            this.onPlayingChange?.(false);
        }
        return true;
    }

    stop(notifyHost: boolean, suppressCallback = false): void {
        const obsId = this.activeObservationId;
        const gen = this.activePlayGeneration;
        this.activeObservationId = null;
        this.activeAnswerId = null;
        this.activePlayGeneration += 1;
        this.clearPauseTimer();
        this.paused = false;
        this.pausedPcm = [];
        this.pausedBytes = 0;
        this.scheduledChunks = [];
        this.onPauseAbort = undefined;

        if (this.ws) {
            if (notifyHost && this.ws.readyState === WebSocket.OPEN && gen > 0) {
                this.ws.send(JSON.stringify({ type: 'cancel', play_generation: gen }));
            }
            this.ws.close();
            this.ws = null;
        }
        if (notifyHost && obsId && gen > 0) {
            void cancelObservationTts(obsId, gen).catch(() => {});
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
            if (
                !this.paused
                && this.activePlayGeneration === playGeneration
                && !this.ws
                && this.sources.size === 0
            ) {
                this.onPlayingChange?.(false);
            }
        };
        source.start(startAt);
    }
}
