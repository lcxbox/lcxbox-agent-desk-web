import { describe, expect, it } from 'vitest';
import { computeVideoContentRectInOverlay } from '../video-content-rect';
import {
    ASK_ONCE_MAX_LOCAL_TTL_MS,
    clampAnnotationLabelOffset,
    computeAskOnceLocalTtlMs,
    focusRegionFromOverlayDrag,
    generationMatches,
    isValidFocusRegion,
    mapAnnotationToRect,
    stripSecretPlaceholders,
    type CaptureGeneration,
    type DesktopAssistanceAnnotation,
} from './annotation-state';

const baseGen: CaptureGeneration = {
    observationId: 'obs-1',
    inputVersion: 2,
    frameSeq: 3,
    videoTrackId: 'track-1',
    connectionEpoch: 'ep-1',
    captureTargetKey: 'dev-pub-1',
    rawVideoWidth: 1920,
    rawVideoHeight: 1080,
    orientation: 0,
};

describe('desktop-assistance annotation state', () => {
    it('strips secret placeholders case-insensitively without mangling newlines', () => {
        expect(stripSecretPlaceholders('Click <secret:in1> button')).toBe('Click button');
        expect(stripSecretPlaceholders('Line 1 <SECRET : api_key>\nLine 2  ok')).toBe('Line 1\nLine 2 ok');
        expect(stripSecretPlaceholders('Unclosed <secret:leak')).toBe('Unclosed');
        expect(stripSecretPlaceholders('Keep <b>html</b>?')).toBe('Keep <b>html</b>?');
    });

    it('bounds ask_once post-completion local watcher TTL to 60 seconds', () => {
        expect(computeAskOnceLocalTtlMs(100_000, 10_000)).toBe(ASK_ONCE_MAX_LOCAL_TTL_MS);
        expect(computeAskOnceLocalTtlMs(25_000, 10_000)).toBe(15_000);
        expect(computeAskOnceLocalTtlMs(5_000, 10_000)).toBe(0);
    });

    it('invalidates capture generation on any structural mismatch', () => {
        expect(generationMatches(baseGen, baseGen)).toBe(true);
        expect(generationMatches(baseGen, { ...baseGen, rawVideoWidth: 1280 })).toBe(false);
        expect(generationMatches(baseGen, { ...baseGen, captureTargetKey: 'dev-pub-2' })).toBe(false);
        expect(generationMatches(baseGen, { ...baseGen, connectionEpoch: 'ep-2' })).toBe(false);
        expect(generationMatches(baseGen, { ...baseGen, videoTrackId: 'track-2' })).toBe(false);
        expect(generationMatches(baseGen, { ...baseGen, inputVersion: 3 })).toBe(false);
        expect(generationMatches(baseGen, { ...baseGen, orientation: 90 })).toBe(false);
    });

    it('maps permille coordinates accurately across letterbox, pillarbox, and transformed video rects', () => {
        const box: DesktopAssistanceAnnotation = {
            id: 'a1',
            order: 1,
            kind: 'box',
            label: 'Submit',
            x: 500,
            y: 250,
            width: 200,
            height: 100,
        };
        const point: DesktopAssistanceAnnotation = {
            id: 'a2',
            order: 2,
            kind: 'point',
            label: 'Icon',
            x: 100,
            y: 500,
            width: 99,
            height: 99,
        };

        // Letterboxed 16:9 inside 1600x1200 -> content rect is 1600x900 offset (0, 150)
        const letterbox = computeVideoContentRectInOverlay(
            { left: 0, top: 0, width: 1600, height: 1200 },
            { left: 0, top: 0, width: 1600, height: 1200 },
            1920,
            1080,
        )!;
        expect(mapAnnotationToRect(box, letterbox)).toEqual({
            x: 800,
            y: 150 + 225,
            width: 320,
            height: 90,
        });
        expect(mapAnnotationToRect(point, letterbox)).toEqual({
            x: 160,
            y: 150 + 450,
            width: 0,
            height: 0,
        });

        // Pillarbox + CSS transform offset (zoomed/panned video)
        const transformed = computeVideoContentRectInOverlay(
            { left: 10, top: 20, width: 800, height: 600 },
            { left: -40, top: 50, width: 1200, height: 900 },
            1200,
            900,
        )!;
        expect(mapAnnotationToRect(box, transformed)).toEqual({
            x: -50 + 600,
            y: 30 + 225,
            width: 240,
            height: 90,
        });
    });

    it('clamps annotation labels inside the viewport rect', () => {
        const rect = { offsetX: 10, offsetY: 20, width: 400, height: 300 };
        const rightEdge = clampAnnotationLabelOffset({ x: 390, y: 20, width: 10, height: 10 }, rect, 200, 24);
        expect(rightEdge.left).toBe(10 + 400 - 200 - 4);
        expect(rightEdge.top).toBeGreaterThanOrEqual(20);
        const topEdge = clampAnnotationLabelOffset({ x: 0, y: 15, width: 20, height: 20 }, rect, 200, 24);
        expect(topEdge.left).toBe(14);
        expect(topEdge.top).toBeGreaterThanOrEqual(20);
    });

    it('converts drag gestures into normalized 0..=1000 focus regions and validates bounds', () => {
        const rect = { offsetX: 100, offsetY: 50, width: 800, height: 400 };
        const region = focusRegionFromOverlayDrag({ x: 180, y: 90 }, { x: 580, y: 290 }, rect);
        expect(region).toEqual({ x: 100, y: 100, width: 500, height: 500 });
        expect(isValidFocusRegion(region)).toBe(true);
        expect(focusRegionFromOverlayDrag({ x: 100, y: 100 }, { x: 104, y: 104 }, rect)).toBeNull();
        expect(isValidFocusRegion({ x: 900, y: 0, width: 200, height: 100 })).toBe(false);
        expect(isValidFocusRegion({ x: 0, y: 0, width: 0, height: 100 })).toBe(false);
    });
});
