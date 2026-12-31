import { deskErrorCodeEnum } from '@/services/types';
import type { DesktopAssistanceFocusRegion } from './annotation-state';

export type ExecutionScope = 'executable' | 'explain_only';

export interface DesktopSource {
    controller_connection_id: string;
    connection_epoch: string;
}

export interface DesktopTarget extends DesktopSource {
    device_id: string;
    conversation_id: string;
}

export interface DesktopControl {
    execution_scope: ExecutionScope;
    mode_revision: number;
    control_revision: number;
    paused: boolean;
}

export interface DesktopInput extends DesktopSource, Omit<DesktopControl, 'paused'> {
    frame_ref_id?: string;
    utterance_id?: string;
}

export type DesktopSubmission = { conversation: string; message: string; desktop: DesktopInput };

export type ControlAction = 'status' | 'set_scope' | 'pause' | 'resume' | 'emergency_stop';

export function desktopControl(target: DesktopTarget, action: ControlAction, state: DesktopControl,
    scope = state.execution_scope, signal?: AbortSignal) {
    return requestJson<DesktopControl>('/api/desktop-assistance/control', {
        method: 'POST', body: JSON.stringify({ ...target, action, execution_scope: scope,
            expected_mode_revision: state.mode_revision, expected_control_revision: state.control_revision }), signal,
    });
}

export function previewFrame(target: DesktopTarget, signal: AbortSignal) {
    return requestJson<DesktopAssistanceSessionView>('/api/desktop-assistance/preview', {
        method: 'POST', body: JSON.stringify(target), signal,
    });
}

export interface IssueDesktopAssistanceTtsTicketRequest extends DesktopSource {
    observation_id: string;
    root_conversation_id: string;
    turn_id: string;
    message_id: string;
    play_generation: number;
}

export interface IssueDesktopAssistanceTtsTicketResponse {
    ticket: string;
    expires_at_unix_ms: number;
    observation_id: string;
    play_generation: number;
}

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
    annotations_supported?: boolean;
    unattended_desktop_actions?: boolean;
    unattended_output_input?: boolean;
    unattended_downgrade_reason?: string | null;
}

export interface DesktopAssistanceSessionView {
    observation_id: string;
    device_id: string;
    expires_at_unix_ms: number;
    video_source_key: string | null;
}

export interface SubmitFrameResponse {
    observation_id: string;
    request_id: string;
    frame_ref: { frame_ref_id: string };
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

async function requestJson<T>(url: string, init?: RequestInit): Promise<T> {
    const headers: Record<string, string> = {
        'Content-Type': 'application/json',
        ...(init?.headers as Record<string, string> | undefined),
    };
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

export function issueTtsTicket(
    body: IssueDesktopAssistanceTtsTicketRequest,
    signal?: AbortSignal,
) {
    return requestJson<IssueDesktopAssistanceTtsTicketResponse>(
        '/api/desktop-assistance/tts/ticket',
        { method: 'POST', body: JSON.stringify(body), signal },
    );
}

export async function submitObservationFrame(
    meta: {
        observation_id: string;
        request_id: string;
        input_kind: 'owner_new_request';
        controller_connection_id: string;
        connection_epoch: string;
        frame_seq: number;
        input_version: number;
        trigger: 'initial';
        prompt_override?: string | null;
        width: number;
        height: number;
        include_annotations?: boolean;
        user_focus_region?: DesktopAssistanceFocusRegion | null;
    },
    imageBlob: Blob,
    signal?: AbortSignal,
): Promise<SubmitFrameResponse> {
    const form = new FormData();
    form.append('meta', new Blob([JSON.stringify(meta)], { type: 'application/json' }));
    form.append('image', imageBlob, 'frame.jpg');
    const res = await fetch('/api/desktop-assistance/frame', {
        method: 'POST',
        credentials: 'same-origin',
        body: form,
        signal,
    });
    if (!res.ok) {
        throw new DesktopAssistanceApiError(res.status, `HTTP ${res.status}`);
    }
    const envelope = (await res.json()) as RestEnvelope<SubmitFrameResponse>;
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

export function transcribeUtterance(
    body: {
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

export function cancelObservationTts(
    observationId: string,
    playGeneration: number,
    playbackId?: string | null,
) {
    return requestJson<{ cancelled: boolean }>('/api/desktop-assistance/tts/cancel', {
        method: 'POST',
        body: JSON.stringify({
            observation_id: observationId,
            playback_id: playbackId ?? null,
            play_generation: playGeneration,
        }),
    });
}

export function buildTtsWsUrl(ticket?: string): string {
    const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    const base = `${proto}//${window.location.host}/api/desktop-assistance/tts/ws`;
    return ticket ? `${base}?ticket=${encodeURIComponent(ticket)}` : base;
}
