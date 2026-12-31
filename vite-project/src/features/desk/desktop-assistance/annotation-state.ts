import type { VideoContentRect } from '../video-content-rect';

export type DesktopAssistanceAnnotationKind = 'box' | 'point';

export interface DesktopAssistanceAnnotation {
    id: string;
    order: number;
    kind: DesktopAssistanceAnnotationKind;
    label: string;
    /** Permille integer coordinates in `0..=1000`. */
    x: number;
    y: number;
    width: number;
    height: number;
}

/** Normalized permille focus rectangle drawn by the owner (`0..=1000`). */
export interface DesktopAssistanceFocusRegion {
    x: number;
    y: number;
    width: number;
    height: number;
}

export interface CaptureGeneration {
    observationId: string;
    inputVersion: number;
    frameSeq: number;
    videoTrackId: string;
    connectionEpoch: string;
    captureTargetKey: string;
    rawVideoWidth: number;
    rawVideoHeight: number;
    orientation: number;
}

export interface ActiveAnnotationState {
    generation: CaptureGeneration;
    annotations: DesktopAssistanceAnnotation[];
    /** Local upper bound for `ask_once` post-completion watching. */
    expiresAtMs: number;
    isCompletedWatcher: boolean;
}

export const ASK_ONCE_MAX_LOCAL_TTL_MS = 60_000;

/**
 * Strip `<secret:...>` placeholders case-insensitively so model-originated text
 * can never trigger in-memory secret binding in `serializeSecretTexts()`.
 */
export function stripSecretPlaceholders(input: string): string {
    return input
        .replace(/<\s*secret\s*:[^>]*>/gi, '')
        .replace(/<\s*secret\s*:.*$/gis, '')
        .replace(/[ \t]{2,}/g, ' ')
        .replace(/[ \t]+\n/g, '\n')
        .replace(/\n[ \t]+/g, '\n')
        .trim();
}

export function computeAskOnceLocalTtlMs(sessionExpiresAtUnixMs: number, nowMs: number): number {
    return Math.max(0, Math.min(sessionExpiresAtUnixMs - nowMs, ASK_ONCE_MAX_LOCAL_TTL_MS));
}

export function generationMatches(
    captured: CaptureGeneration,
    live: Pick<
        CaptureGeneration,
        | 'observationId'
        | 'inputVersion'
        | 'videoTrackId'
        | 'connectionEpoch'
        | 'captureTargetKey'
        | 'rawVideoWidth'
        | 'rawVideoHeight'
        | 'orientation'
    >,
): boolean {
    return (
        captured.observationId === live.observationId &&
        captured.inputVersion === live.inputVersion &&
        captured.videoTrackId === live.videoTrackId &&
        captured.connectionEpoch === live.connectionEpoch &&
        captured.captureTargetKey === live.captureTargetKey &&
        captured.rawVideoWidth === live.rawVideoWidth &&
        captured.rawVideoHeight === live.rawVideoHeight &&
        captured.orientation === live.orientation
    );
}

export function mapAnnotationToRect(
    ann: DesktopAssistanceAnnotation,
    rect: VideoContentRect,
): { x: number; y: number; width: number; height: number } {
    const x = rect.offsetX + (ann.x / 1000) * rect.width;
    const y = rect.offsetY + (ann.y / 1000) * rect.height;
    const width = ann.kind === 'box' ? (ann.width / 1000) * rect.width : 0;
    const height = ann.kind === 'box' ? (ann.height / 1000) * rect.height : 0;
    return { x, y, width, height };
}

/** Clamp a mapped annotation label position so it stays inside the viewport rect. */
export function clampAnnotationLabelOffset(
    mapped: { x: number; y: number; width: number; height: number },
    rect: VideoContentRect,
    labelWidth = 200,
    labelHeight = 24,
): { left: number; top: number; placeAbove: boolean } {
    const minLeft = rect.offsetX + 4;
    const maxLeft = Math.max(minLeft, rect.offsetX + rect.width - labelWidth - 4);
    const left = Math.min(maxLeft, Math.max(minLeft, mapped.x));
    const placeAbove = mapped.y >= rect.offsetY + labelHeight + 6
        || mapped.y + mapped.height + labelHeight + 6 > rect.offsetY + rect.height;
    const top = placeAbove
        ? Math.max(rect.offsetY + 2, mapped.y - labelHeight - 4)
        : Math.min(rect.offsetY + rect.height - labelHeight - 2, mapped.y + mapped.height + 4);
    return { left, top, placeAbove };
}

/** Convert a pointer drag rectangle (overlay coordinates) into a clamped `0..=1000` permille focus region. */
export function focusRegionFromOverlayDrag(
    start: { x: number; y: number },
    end: { x: number; y: number },
    rect: VideoContentRect,
): DesktopAssistanceFocusRegion | null {
    if (rect.width <= 0 || rect.height <= 0) return null;
    const leftPx = Math.max(rect.offsetX, Math.min(start.x, end.x));
    const topPx = Math.max(rect.offsetY, Math.min(start.y, end.y));
    const rightPx = Math.min(rect.offsetX + rect.width, Math.max(start.x, end.x));
    const bottomPx = Math.min(rect.offsetY + rect.height, Math.max(start.y, end.y));
    if (rightPx - leftPx < 8 || bottomPx - topPx < 8) return null;

    const x = Math.min(999, Math.max(0, Math.round(((leftPx - rect.offsetX) / rect.width) * 1000)));
    const y = Math.min(999, Math.max(0, Math.round(((topPx - rect.offsetY) / rect.height) * 1000)));
    const width = Math.min(1000 - x, Math.max(1, Math.round(((rightPx - leftPx) / rect.width) * 1000)));
    const height = Math.min(1000 - y, Math.max(1, Math.round(((bottomPx - topPx) / rect.height) * 1000)));
    return { x, y, width, height };
}

export function isValidFocusRegion(region: DesktopAssistanceFocusRegion | null | undefined): boolean {
    if (!region) return false;
    return (
        region.width > 0
        && region.height > 0
        && region.x >= 0
        && region.y >= 0
        && region.x <= 1000
        && region.y <= 1000
        && region.x + region.width <= 1000
        && region.y + region.height <= 1000
    );
}

/** Retained for standalone `AiAgentWorkspace` compatibility. */
export interface IncomingAgentHandoff {
    handoffId: string;
    accountKey: string;
    orgId: null;
    stableDeviceId: string;
    draftText: string;
}
