import { describe, expect, it } from 'vitest';
import {
    MAX_BUFFERED_PCM_BYTES,
    MAX_PAUSE_MS,
    ResumablePauseController,
} from './resumable-pause';

const baseSnap = {
    observationId: 'obs-1',
    answerId: 'ans-1',
    playGeneration: 3,
    inputVersion: 2,
    pausedAtMs: 1_000,
    bufferedBytes: 48_000,
};

const validSilence = {
    nowMs: 2_500,
    empty: true,
    suspectedEcho: false,
    failed: false,
    currentObservationId: 'obs-1',
    currentInputVersion: 2,
    currentPlayGeneration: 3,
    sessionValid: true,
};

describe('ResumablePauseController', () => {
    it('allows one silence resume per playGeneration and denies a second misfire', () => {
        const ctrl = new ResumablePauseController();
        expect(ctrl.beginPause(baseSnap)).toBe(true);
        expect(ctrl.evaluateOutcome(validSilence)).toBe('resume');
        // Second pause on the same playGeneration is rejected so caller stops and degrades.
        expect(ctrl.beginPause({ ...baseSnap, pausedAtMs: 3_000 })).toBe(false);
        // A newer playGeneration starts with a fresh resume budget.
        expect(ctrl.beginPause({ ...baseSnap, playGeneration: 4, pausedAtMs: 4_000 })).toBe(true);
    });

    it('cancels and degrades when pause exceeds 3s or buffered PCM exceeds 240000 bytes', () => {
        const ctrl = new ResumablePauseController();
        expect(ctrl.beginPause(baseSnap)).toBe(true);
        expect(
            ctrl.evaluateOutcome({ ...validSilence, nowMs: baseSnap.pausedAtMs + MAX_PAUSE_MS + 1 }),
        ).toBe('cancel_degrade');

        expect(ctrl.beginPause({ ...baseSnap, playGeneration: 5, bufferedBytes: MAX_BUFFERED_PCM_BYTES })).toBe(true);
        expect(ctrl.addBufferedBytes(2)).toEqual({ ok: false, reason: 'buffer_overflow' });
        expect(ctrl.isPaused).toBe(false);
    });

    it('cancels without resume on ASR error, suspected echo, non-empty speech, or stale generation', () => {
        const ctrl = new ResumablePauseController();
        for (const variant of [
            { ...validSilence, failed: true },
            { ...validSilence, suspectedEcho: true },
            { ...validSilence, empty: false },
            { ...validSilence, sessionValid: false },
            { ...validSilence, currentInputVersion: 3 },
            { ...validSilence, currentObservationId: 'obs-2' },
            { ...validSilence, currentPlayGeneration: 4 },
        ]) {
            expect(ctrl.beginPause(baseSnap)).toBe(true);
            expect(ctrl.evaluateOutcome(variant)).toBe('cancel');
        }
    });
});
