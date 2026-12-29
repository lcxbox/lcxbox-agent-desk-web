export const MAX_PAUSE_MS = 3_000;
/** 5 seconds of 24 kHz 16-bit mono PCM. */
export const MAX_BUFFERED_PCM_BYTES = 240_000;
export const MAX_RESUMES_PER_GENERATION = 1;

export type ResumablePauseSnapshot = {
    observationId: string;
    answerId: string;
    playGeneration: number;
    inputVersion: number;
    pausedAtMs: number;
    bufferedBytes: number;
};

export type PauseOutcomeInput = {
    nowMs: number;
    empty: boolean;
    suspectedEcho: boolean;
    failed: boolean;
    currentObservationId: string | null;
    currentInputVersion: number;
    currentPlayGeneration: number;
    sessionValid: boolean;
};

export type PauseOutcome = 'resume' | 'cancel' | 'cancel_degrade';

/**
 * Pure single-shot resumable-pause state machine for optional barge-in recovery.
 * Default-off in the UI: pauses local TTS playback on VAD start, and resumes
 * from the retained PCM offset at most once per `playGeneration` only when ASR
 * returns an explicit empty transcript within the time and buffer bounds.
 */
export class ResumablePauseController {
    private paused: ResumablePauseSnapshot | null = null;
    private resumesByGeneration = new Map<number, number>();

    get isPaused(): boolean {
        return this.paused !== null;
    }

    get snapshot(): ResumablePauseSnapshot | null {
        return this.paused;
    }

    beginPause(snapshot: ResumablePauseSnapshot): boolean {
        if (this.paused !== null) return false;
        if (snapshot.playGeneration <= 0 || !snapshot.observationId || !snapshot.answerId) {
            return false;
        }
        if (snapshot.bufferedBytes > MAX_BUFFERED_PCM_BYTES) {
            return false;
        }
        const used = this.resumesByGeneration.get(snapshot.playGeneration) ?? 0;
        if (used >= MAX_RESUMES_PER_GENERATION) {
            return false;
        }
        this.paused = { ...snapshot };
        return true;
    }

    addBufferedBytes(bytes: number): { ok: true } | { ok: false; reason: 'buffer_overflow' } {
        if (!this.paused || bytes <= 0) return { ok: true };
        const next = this.paused.bufferedBytes + bytes;
        if (next > MAX_BUFFERED_PCM_BYTES) {
            this.paused = null;
            return { ok: false, reason: 'buffer_overflow' };
        }
        this.paused = { ...this.paused, bufferedBytes: next };
        return { ok: true };
    }

    evaluateOutcome(input: PauseOutcomeInput): PauseOutcome {
        const snap = this.paused;
        this.paused = null;
        if (!snap) return 'cancel';

        const generationMatches =
            input.currentObservationId === snap.observationId
            && input.currentInputVersion === snap.inputVersion
            && input.currentPlayGeneration === snap.playGeneration;

        if (!input.sessionValid || !generationMatches) {
            return 'cancel';
        }
        if (input.failed || input.suspectedEcho || !input.empty) {
            return 'cancel';
        }
        if (input.nowMs - snap.pausedAtMs > MAX_PAUSE_MS || snap.bufferedBytes > MAX_BUFFERED_PCM_BYTES) {
            return 'cancel_degrade';
        }
        const used = this.resumesByGeneration.get(snap.playGeneration) ?? 0;
        if (used >= MAX_RESUMES_PER_GENERATION) {
            return 'cancel_degrade';
        }
        this.resumesByGeneration.set(snap.playGeneration, used + 1);
        return 'resume';
    }

    clear(): void {
        this.paused = null;
    }

    resetAll(): void {
        this.paused = null;
        this.resumesByGeneration.clear();
    }
}
