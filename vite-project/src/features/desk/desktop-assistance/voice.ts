import { buildTtsWsUrl, cancelObservationTts } from './api';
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
                    if (this.disposed || audio.length === 0) return;
                    if (audio.length > (MAX_UTTERANCE_MS / 1000) * 16_000) return;
                    callbacks.onUtterance(encodePcm16WavBase64(audio, 16_000));
                },
                onVADMisfire: () => {
                    this.clearUtteranceTimer();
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

/**
 * Authenticated host TTS WebSocket player for 24 kHz mono 16-bit PCM chunks.
 * Immediately stops local audio output and notifies host cancellation on barge-in.
 */
export class DesktopTtsPlayer {
    private ws: WebSocket | null = null;
    private ctx: AudioContext | null = null;
    private nextStartTime = 0;
    private activeObservationId: string | null = null;
    private activePlayGeneration = 0;
    private onPlayingChange?: (playing: boolean) => void;
    private sources = new Set<AudioBufferSourceNode>();

    constructor(onPlayingChange?: (playing: boolean) => void) {
        this.onPlayingChange = onPlayingChange;
    }

    play(observationId: string, answerId: string, playGeneration: number): void {
        this.stop(true, true);
        this.activeObservationId = observationId;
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
                        if (this.sources.size === 0) {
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
            if (this.activePlayGeneration === playGeneration && this.sources.size === 0) {
                this.onPlayingChange?.(false);
            }
        };
    }

    stop(notifyHost: boolean, suppressCallback = false): void {
        const obsId = this.activeObservationId;
        const gen = this.activePlayGeneration;
        this.activeObservationId = null;
        this.activePlayGeneration += 1;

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

    private enqueuePcm(buffer: ArrayBuffer, playGeneration: number): void {
        const ctx = this.ctx;
        if (!ctx || this.activePlayGeneration !== playGeneration) return;
        const pcm16 = new Int16Array(buffer);
        if (pcm16.length === 0) return;
        const float32 = new Float32Array(pcm16.length);
        for (let i = 0; i < pcm16.length; i += 1) {
            float32[i] = pcm16[i] / 0x8000;
        }
        const audioBuffer = ctx.createBuffer(1, float32.length, PCM_SAMPLE_RATE);
        audioBuffer.copyToChannel(float32, 0);
        const source = ctx.createBufferSource();
        source.buffer = audioBuffer;
        source.connect(ctx.destination);
        const startAt = Math.max(ctx.currentTime, this.nextStartTime);
        this.nextStartTime = startAt + audioBuffer.duration;
        this.sources.add(source);
        source.onended = () => {
            this.sources.delete(source);
            if (this.activePlayGeneration === playGeneration && !this.ws && this.sources.size === 0) {
                this.onPlayingChange?.(false);
            }
        };
        source.start(startAt);
    }
}
