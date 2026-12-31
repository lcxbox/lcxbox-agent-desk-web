/**
 * Captures JPEG snapshots and detects visual changes strictly from the active
 * WebRTC `remoteStream` video track (never `getDisplayMedia`).
 *
 * Separates observation liveness (`readyState === 'live'`), frame availability
 * (static screens may emit transient `mute`), and source validity (switching
 * displays/tracks clears `hasFreshFrame` until a new decoded frame arrives).
 */

const DIFF_WIDTH = 96;
const DIFF_HEIGHT = 54;
const CHANGE_THRESHOLD = 0.035;
const CHECK_INTERVAL_MS = 500; // <= 2 Hz local frame change detection
const DEFAULT_MAX_JPEG_BYTES = 400_000;
const EDGE_LADDER = [1280, 960, 720, 512];
const QUALITY_LADDER = [0.78, 0.65, 0.5, 0.35];

export interface CapturedJpeg {
    blob: Blob;
    width: number;
    height: number;
    rawVideoWidth: number;
    rawVideoHeight: number;
    videoTrackId: string;
}

type VideoWithRvfc = HTMLVideoElement & {
    requestVideoFrameCallback?: (cb: () => void) => number;
    cancelVideoFrameCallback?: (id: number) => void;
};

function dataUrlToBlob(dataUrl: string): Blob | null {
    const prefix = 'data:image/jpeg;base64,';
    if (!dataUrl.startsWith(prefix)) return null;
    const binary = atob(dataUrl.slice(prefix.length));
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) {
        bytes[i] = binary.charCodeAt(i);
    }
    return new Blob([bytes], { type: 'image/jpeg' });
}

function canvasToJpegBlob(canvas: HTMLCanvasElement, quality: number): Promise<Blob | null> {
    if (typeof canvas.toBlob === 'function') {
        return new Promise((resolve) => {
            canvas.toBlob((blob) => resolve(blob), 'image/jpeg', quality);
        });
    }
    return Promise.resolve(dataUrlToBlob(canvas.toDataURL('image/jpeg', quality)));
}

export class RemoteFrameMonitor {
    private video: VideoWithRvfc | null = null;
    private diffCanvas: HTMLCanvasElement;
    private diffCtx: CanvasRenderingContext2D | null;
    private captureCanvas: HTMLCanvasElement | null = null;
    private prevLuma: Uint8Array | null = null;
    private timer: number | null = null;
    private track: MediaStreamTrack | null = null;
    private lastVideoTrackId: string | null = null;
    private hasFreshFrame = false;
    private rvfcId: number | null = null;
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
        const prevTrackId = this.lastVideoTrackId;
        this.detach();
        const videoTrack = stream.getVideoTracks()[0];
        if (!videoTrack || videoTrack.readyState !== 'live') {
            return false;
        }
        this.video = videoElement as VideoWithRvfc;
        this.track = videoTrack;
        this.onChange = callbacks.onChange;
        this.onTrackLost = callbacks.onTrackLost;

        const sameTrack = prevTrackId !== null && prevTrackId === videoTrack.id;
        this.lastVideoTrackId = videoTrack.id;
        this.hasFreshFrame = (
            (sameTrack || !videoTrack.muted)
            && videoElement.videoWidth > 0
            && videoElement.videoHeight > 0
        );

        // Only `ended` indicates permanent track loss; WebRTC static screens
        // emit transient `mute` events while keeping the observation alive.
        videoTrack.addEventListener('ended', this.handleTrackLost);
        videoTrack.addEventListener('unmute', this.handleFreshFrame);
        videoElement.addEventListener('loadeddata', this.handleFreshFrame);
        videoElement.addEventListener('resize', this.handleFreshFrame);
        this.scheduleRvfc();
        this.prevLuma = this.hasFreshFrame ? this.sampleLuma() : null;
        this.timer = window.setInterval(this.tick, CHECK_INTERVAL_MS);
        return true;
    }

    /** Mark that the remote capture source switched; blocks stale frames until a new frame decodes. */
    markSourceChanged(): void {
        this.hasFreshFrame = false;
        this.prevLuma = null;
        this.scheduleRvfc();
    }

    detach(): void {
        if (this.timer !== null) {
            window.clearInterval(this.timer);
            this.timer = null;
        }
        if (this.video && this.rvfcId !== null && typeof this.video.cancelVideoFrameCallback === 'function') {
            this.video.cancelVideoFrameCallback(this.rvfcId);
        }
        this.rvfcId = null;
        if (this.track) {
            this.track.removeEventListener('ended', this.handleTrackLost);
            this.track.removeEventListener('unmute', this.handleFreshFrame);
            this.track = null;
        }
        if (this.video) {
            this.video.removeEventListener('loadeddata', this.handleFreshFrame);
            this.video.removeEventListener('resize', this.handleFreshFrame);
            this.video = null;
        }
        if (this.captureCanvas) {
            this.captureCanvas.width = 0;
            this.captureCanvas.height = 0;
            this.captureCanvas = null;
        }
        this.prevLuma = null;
        this.hasFreshFrame = false;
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

    canCaptureFrame(): boolean {
        return Boolean(
            this.video
            && this.track
            && this.track.readyState === 'live'
            && this.hasFreshFrame
            && this.video.videoWidth > 0
            && this.video.videoHeight > 0,
        );
    }

    async captureJpegBlob(maxBytes = DEFAULT_MAX_JPEG_BYTES): Promise<CapturedJpeg | null> {
        const video = this.video;
        const track = this.track;
        if (!video || !track || track.readyState !== 'live' || !this.hasFreshFrame) {
            return null;
        }
        const srcW = video.videoWidth;
        const srcH = video.videoHeight;
        if (srcW <= 0 || srcH <= 0) return null;

        if (!this.captureCanvas) {
            this.captureCanvas = document.createElement('canvas');
        }
        const canvas = this.captureCanvas;

        const original = document.createElement('canvas');
        original.width = srcW;
        original.height = srcH;
        const initial = original.getContext('2d');
        if (!initial) return null;
        initial.drawImage(video, 0, 0, srcW, srcH);

        for (const maxEdge of EDGE_LADDER) {
            const scale = Math.min(1, maxEdge / Math.max(srcW, srcH));
            const width = Math.max(1, Math.round(srcW * scale));
            const height = Math.max(1, Math.round(srcH * scale));
            if (canvas.width !== width) canvas.width = width;
            if (canvas.height !== height) canvas.height = height;
            const ctx = canvas.getContext('2d');
            if (!ctx) return null;
            ctx.drawImage(original, 0, 0, width, height);

            for (const quality of QUALITY_LADDER) {
                const blob = await canvasToJpegBlob(canvas, quality);
                if (!blob) continue;
                if (blob.size > 0 && blob.size <= maxBytes) {
                    return {
                        blob,
                        width,
                        height,
                        rawVideoWidth: srcW,
                        rawVideoHeight: srcH,
                        videoTrackId: track.id,
                    };
                }
            }
        }
        return null;
    }

    private scheduleRvfc(): void {
        if (!this.video || typeof this.video.requestVideoFrameCallback !== 'function') {
            return;
        }
        if (this.rvfcId !== null && typeof this.video.cancelVideoFrameCallback === 'function') {
            this.video.cancelVideoFrameCallback(this.rvfcId);
        }
        this.rvfcId = this.video.requestVideoFrameCallback(() => {
            this.rvfcId = null;
            this.handleFreshFrame();
        });
    }

    private handleFreshFrame = () => {
        if (!this.video || this.video.videoWidth <= 0 || this.video.videoHeight <= 0) {
            return;
        }
        this.hasFreshFrame = true;
        if (!this.prevLuma) {
            this.prevLuma = this.sampleLuma();
        }
    };

    private handleTrackLost = () => {
        this.onTrackLost?.();
    };

    private tick = () => {
        if (!this.track || this.track.readyState !== 'live') {
            this.onTrackLost?.();
            return;
        }
        // Transient WebRTC mute on a static frame skips sampling without tearing
        // down the observation session.
        if (this.track.muted || !this.hasFreshFrame) {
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
