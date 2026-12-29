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

export interface DesktopAssistanceHandoffProposal {
    summary: string;
    instruction: string;
    target_hint?: string | null;
    annotation_order?: number | null;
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

export interface IncomingAgentHandoff {
    handoffId: string;
    accountKey: string;
    orgId: null;
    stableDeviceId: string;
    draftText: string;
}
