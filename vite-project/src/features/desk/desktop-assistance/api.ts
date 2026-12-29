import { deskErrorCodeEnum } from '@/services/types';
import type {
    DesktopAssistanceAnnotation,
    DesktopAssistanceHandoffProposal,
} from './annotation-state';

export type DesktopAssistanceMode = 'ask_once' | 'continuous_observe';
export type DesktopAssistanceStatus = 'active' | 'completed' | 'stopped' | 'expired' | 'revoked';
export type DesktopAssistanceTrigger = 'initial' | 'change' | 'follow_up';

export interface DesktopAssistanceCapabilities {
    available: boolean;
    vision_available: boolean;
    asr_available: boolean;
    tts_available: boolean;
    unavailable_reason: string | null;
    asr_unavailable_reason: string | null;
    tts_unavailable_reason: string | null;
    max_duration_secs: number;
    max_images: number;
    min_image_interval_secs: number;
    lease_renew_secs: number;
    lease_ttl_secs: number;
    annotations_supported?: boolean;
}

export interface DesktopAssistanceSessionView {
    observation_id: string;
    device_id: string;
    mode: DesktopAssistanceMode;
    prompt: string;
    input_version: number;
    expires_at_unix_ms: number;
    remaining_images: number;
    status: DesktopAssistanceStatus;
    video_source_key: string | null;
    last_answer_id: string | null;
    last_answer_text: string | null;
}

export interface SubmitFrameResponse {
    observation_id: string;
    answer_id: string;
    answer_text: string;
    input_version: number;
    remaining_images: number;
    completed: boolean;
    tts_available: boolean;
    play_generation: number;
    frame_seq?: number;
    frame_width?: number;
    frame_height?: number;
    video_source_key?: string | null;
    annotations?: DesktopAssistanceAnnotation[];
    handoff_proposal?: DesktopAssistanceHandoffProposal | null;
}

export interface UtteranceResponse {
    utterance_id: string;
    text: string;
    duration_ms: number;
    empty: boolean;
    suspected_echo: boolean;
    allow_auto_submit: boolean;
}

interface RestEnvelope<T> {
    success: boolean;
    code: number;
    message?: string | null;
    data?: T | null;
}

export class DesktopAssistanceApiError extends Error {
    readonly code: number;
    constructor(code: number, message: string) {
        super(message);
        this.code = code;
    }
}

async function requestJson<T>(url: string, init?: RequestInit, orgId?: number): Promise<T> {
    const headers: Record<string, string> = {
        'Content-Type': 'application/json',
        ...(init?.headers as Record<string, string> | undefined),
    };
    if (orgId != null) {
        headers['X-Org-Id'] = String(orgId);
    }
    const res = await fetch(url, {
        ...init,
        credentials: 'same-origin',
        headers,
    });
    if (!res.ok) {
        throw new DesktopAssistanceApiError(res.status, `HTTP ${res.status}`);
    }
    const envelope = (await res.json()) as RestEnvelope<T>;
    if (!envelope.success || envelope.code !== deskErrorCodeEnum.SUCCESS || envelope.data == null) {
        throw new DesktopAssistanceApiError(
            envelope.code,
            envelope.message && envelope.message.length > 0
                ? envelope.message
                : `Request failed (${envelope.code})`,
        );
    }
    return envelope.data;
}

export function fetchCapabilities(signal?: AbortSignal) {
    return requestJson<DesktopAssistanceCapabilities>('/api/desktop-assistance/capabilities', {
        method: 'GET',
        signal,
    });
}

export function startObservation(
    body: {
        device_id: string;
        controller_connection_id: string;
        connection_epoch: string;
        mode: DesktopAssistanceMode;
        prompt: string;
        utterance_id?: string | null;
        input_version?: number;
    },
    orgId?: number,
    signal?: AbortSignal,
) {
    return requestJson<DesktopAssistanceSessionView>(
        '/api/desktop-assistance/start',
        { method: 'POST', body: JSON.stringify(body), signal },
        orgId,
    );
}

export function renewObservation(
    body: {
        observation_id: string;
        controller_connection_id: string;
        connection_epoch: string;
    },
    signal?: AbortSignal,
) {
    return requestJson<DesktopAssistanceSessionView>('/api/desktop-assistance/renew', {
        method: 'POST',
        body: JSON.stringify(body),
        signal,
    });
}

export function stopObservation(observationId: string, reason?: string) {
    return requestJson<{ observation_id: string; status: DesktopAssistanceStatus }>(
        '/api/desktop-assistance/stop',
        {
            method: 'POST',
            body: JSON.stringify({ observation_id: observationId, reason }),
            keepalive: true,
        },
    );
}

export function submitObservationFrame(
    body: {
        observation_id: string;
        controller_connection_id: string;
        connection_epoch: string;
        frame_seq: number;
        input_version: number;
        trigger: DesktopAssistanceTrigger;
        prompt_override?: string | null;
        utterance_id?: string | null;
        image_base64_jpeg: string;
        width: number;
        height: number;
        include_annotations?: boolean;
    },
    signal?: AbortSignal,
) {
    return requestJson<SubmitFrameResponse>('/api/desktop-assistance/frame', {
        method: 'POST',
        body: JSON.stringify(body),
        signal,
    });
}

export function transcribeUtterance(
    body: {
        observation_id?: string | null;
        wav_base64: string;
        filename?: string;
    },
    signal?: AbortSignal,
) {
    return requestJson<UtteranceResponse>('/api/desktop-assistance/asr', {
        method: 'POST',
        body: JSON.stringify(body),
        signal,
    });
}

export function cancelObservationTts(observationId: string, playGeneration: number) {
    return requestJson<{ cancelled: boolean }>('/api/desktop-assistance/tts/cancel', {
        method: 'POST',
        body: JSON.stringify({
            observation_id: observationId,
            play_generation: playGeneration,
        }),
    });
}

export function buildTtsWsUrl(): string {
    const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    return `${proto}//${window.location.host}/api/desktop-assistance/tts/ws`;
}
