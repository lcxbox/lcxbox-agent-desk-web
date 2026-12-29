/**
 * Captures JPEG snapshots and detects visual changes strictly from the active
 * WebRTC `remoteStream` video track (never `getDisplayMedia`).
 */

const DIFF_WIDTH = 96;
const DIFF_HEIGHT = 54;
const MAX_CAPTURE_EDGE = 1280;
const CHANGE_THRESHOLD = 0.035;
const CHECK_INTERVAL_MS = 500; // <= 2 Hz local frame change detection

export interface CapturedJpeg {
    base64: string;
    width: number;
    height: number;
    rawVideoWidth: number;
    rawVideoHeight: number;
    videoTrackId: string;
}

export class RemoteFrameMonitor {
    private video: HTMLVideoElement | null = null;
    private diffCanvas: HTMLCanvasElement;
    private diffCtx: CanvasRenderingContext2D | null;
    private prevLuma: Uint8Array | null = null;
    private timer: number | null = null;
    private track: MediaStreamTrack | null = null;
    private onTrackLost?: () => void;
    private onChange?: () => void;

    constructor() {
        this.diffCanvas = document.createElement('canvas');
        this.diffCanvas.width = DIFF_WIDTH;
        this.diffCanvas.height = DIFF_HEIGHT;
        this.diffCtx = this.diffCanvas.getContext('2d', { willReadFrequently: true });
    }

    attach(
        videoElement: HTMLVideoElement,
        stream: MediaStream,
        callbacks: { onChange: () => void; onTrackLost: () => void },
    ): boolean {
        this.detach();
        const videoTrack = stream.getVideoTracks()[0];
        if (!videoTrack || videoTrack.readyState !== 'live' || videoTrack.muted) {
            return false;
        }
        this.video = videoElement;
        this.track = videoTrack;
        this.onChange = callbacks.onChange;
        this.onTrackLost = callbacks.onTrackLost;

        videoTrack.addEventListener('ended', this.handleTrackLost);
        videoTrack.addEventListener('mute', this.handleTrackLost);
        this.prevLuma = this.sampleLuma();
        this.timer = window.setInterval(this.tick, CHECK_INTERVAL_MS);
        return true;
    }

    detach(): void {
        if (this.timer !== null) {
            window.clearInterval(this.timer);
            this.timer = null;
        }
        if (this.track) {
            this.track.removeEventListener('ended', this.handleTrackLost);
            this.track.removeEventListener('mute', this.handleTrackLost);
            this.track = null;
        }
        this.video = null;
        this.prevLuma = null;
        this.onChange = undefined;
        this.onTrackLost = undefined;
    }

    getRawDimensions(): { width: number; height: number } | null {
        const video = this.video;
        if (!video || video.videoWidth <= 0 || video.videoHeight <= 0) return null;
        return { width: video.videoWidth, height: video.videoHeight };
    }

    getVideoTrackId(): string | null {
        return this.track?.id ?? null;
    }

    captureJpeg(quality = 0.78): CapturedJpeg | null {
        const video = this.video;
        if (!video || !this.track || this.track.readyState !== 'live' || this.track.muted) {
            return null;
        }
        const srcW = video.videoWidth;
        const srcH = video.videoHeight;
        if (srcW <= 0 || srcH <= 0) return null;

        const scale = Math.min(1, MAX_CAPTURE_EDGE / Math.max(srcW, srcH));
        const width = Math.max(1, Math.round(srcW * scale));
        const height = Math.max(1, Math.round(srcH * scale));
        const canvas = document.createElement('canvas');
        canvas.width = width;
        canvas.height = height;
        const ctx = canvas.getContext('2d');
        if (!ctx) return null;
        ctx.drawImage(video, 0, 0, width, height);
        const dataUrl = canvas.toDataURL('image/jpeg', quality);
        const prefix = 'data:image/jpeg;base64,';
        if (!dataUrl.startsWith(prefix)) return null;
        return {
            base64: dataUrl.slice(prefix.length),
            width,
            height,
            rawVideoWidth: srcW,
            rawVideoHeight: srcH,
            videoTrackId: this.track.id,
        };
    }

    private handleTrackLost = () => {
        this.onTrackLost?.();
    };

    private tick = () => {
        if (!this.track || this.track.readyState !== 'live' || this.track.muted) {
            this.onTrackLost?.();
            return;
        }
        const next = this.sampleLuma();
        if (!next) return;
        const prev = this.prevLuma;
        this.prevLuma = next;
        if (!prev || prev.length !== next.length) return;

        let changed = 0;
        for (let i = 0; i < next.length; i += 1) {
            if (Math.abs(next[i] - prev[i]) > 18) changed += 1;
        }
        if (changed / next.length >= CHANGE_THRESHOLD) {
            this.onChange?.();
        }
    };

    private sampleLuma(): Uint8Array | null {
        const video = this.video;
        const ctx = this.diffCtx;
        if (!video || !ctx || video.videoWidth <= 0 || video.videoHeight <= 0) {
            return null;
        }
        ctx.drawImage(video, 0, 0, DIFF_WIDTH, DIFF_HEIGHT);
        const data = ctx.getImageData(0, 0, DIFF_WIDTH, DIFF_HEIGHT).data;
        const luma = new Uint8Array(DIFF_WIDTH * DIFF_HEIGHT);
        for (let i = 0, p = 0; i < luma.length; i += 1, p += 4) {
            luma[i] = Math.round(data[p] * 0.299 + data[p + 1] * 0.587 + data[p + 2] * 0.114);
        }
        return luma;
    }
}
