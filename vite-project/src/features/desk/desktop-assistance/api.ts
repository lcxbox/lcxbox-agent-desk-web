import { deskErrorCodeEnum, type DecisionPauseDto, type AiAgentAsk, type SnapshotToolCallDto } from '@/services/types';
import type {
    DesktopAssistanceFocusRegion,
} from './annotation-state';

export interface CollaborationAskContext {
    observation_id: string;
    request_id: string;
    input_kind: CollaborationInputKind;
    mode_revision: number;
    frame_ref_id?: string | null;
    user_focus_region?: DesktopAssistanceFocusRegion | null;
}

export type CollaborationAiAgentAsk = AiAgentAsk & {
    collaboration?: CollaborationAskContext | null;
};

export type DesktopAssistanceMode = 'ask_once' | 'continuous_observe';
export type DesktopAssistanceStatus = 'active' | 'completed' | 'stopped' | 'expired' | 'revoked';
export type DesktopAssistanceTrigger = 'initial' | 'change' | 'follow_up';

export type CollaborationExecutionScope = 'executable' | 'explain_only';
export type CollaborationInputKind =
    | 'owner_new_request'
    | 'owner_follow_up'
    | 'auto_observation_update';
export type CollaborationApprovalMode = 'no_review' | 'ai_review';

export interface EphemeralCollaborationFrameRef {
    frame_ref_id: string;
    observation_id: string;
    frame_seq: number;
    width: number;
    height: number;
    video_source_key: string | null;
    expires_at_unix_ms: number;
    request_id: string;
}

export interface InitCollaborationSessionRequest {
    device_id: string;
    controller_connection_id: string;
    connection_epoch: string;
    execution_scope: CollaborationExecutionScope;
    approval_mode?: CollaborationApprovalMode | null;
    client_conversation_id?: string | null;
    confirmed_no_review_id?: string | null;
}

export interface InitCollaborationSessionResponse {
    root_conversation_id: string;
    device_id: string;
    execution_scope: CollaborationExecutionScope;
    mode_revision: number;
    start_generation: number;
    observation_id: string | null;
    source_generation: number;
}

export interface UpdateCollaborationScopeRequest {
    root_conversation_id: string;
    device_id: string;
    expected_mode_revision: number;
    execution_scope: CollaborationExecutionScope;
    approval_mode?: CollaborationApprovalMode | null;
    confirmed_no_review_id?: string | null;
}

export interface UpdateCollaborationScopeResponse {
    root_conversation_id: string;
    execution_scope: CollaborationExecutionScope;
    mode_revision: number;
}

export interface IssueDesktopAssistanceTtsTicketRequest {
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
    lease_renew_secs: number;
    lease_ttl_secs: number;
    annotations_supported?: boolean;
    unattended_desktop_actions?: boolean;
    unattended_output_input?: boolean;
    unattended_downgrade_reason?: string | null;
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
    request_id: string;
    input_kind: CollaborationInputKind;
    frame_ref: EphemeralCollaborationFrameRef;
    input_version: number;
    remaining_images: number;
    completed: boolean;
    tts_available: boolean;
    play_generation: number;
    root_conversation_id?: string | null;
    execution_scope?: CollaborationExecutionScope | null;
    mode_revision?: number | null;
    expires_at_unix_ms?: number;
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

export function initCollaborationSession(
    body: InitCollaborationSessionRequest,
    orgId?: number,
    signal?: AbortSignal,
) {
    return requestJson<InitCollaborationSessionResponse>(
        '/api/desktop-assistance/session/init',
        { method: 'POST', body: JSON.stringify(body), signal },
        orgId,
    );
}

export function updateCollaborationScope(
    body: UpdateCollaborationScopeRequest,
    signal?: AbortSignal,
) {
    return requestJson<UpdateCollaborationScopeResponse>(
        '/api/desktop-assistance/session/scope',
        { method: 'POST', body: JSON.stringify(body), signal },
    );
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

export async function submitObservationFrame(
    meta: {
        observation_id: string;
        request_id: string;
        input_kind: CollaborationInputKind;
        controller_connection_id: string;
        connection_epoch: string;
        frame_seq: number;
        input_version: number;
        trigger: DesktopAssistanceTrigger;
        prompt_override?: string | null;
        utterance_id?: string | null;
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

/** Extract the canonical owning conversation id from a streamed `AgentEvent` payload. */
export function extractAiAgentEventConversationId(
    data: { main_request_session_id?: unknown; conversation_id?: unknown } | null | undefined,
): string | null {
    if (!data) return null;
    if (typeof data.main_request_session_id === 'string' && data.main_request_session_id.length > 0) {
        return data.main_request_session_id;
    }
    if (typeof data.conversation_id === 'string' && data.conversation_id.length > 0) {
        return data.conversation_id;
    }
    return null;
}

export interface CollaborationSnapshotMessage {
    id: string;
    role: string;
    text?: string;
    finalAnswer?: boolean;
    toolCalls?: Pick<SnapshotToolCallDto, 'id' | 'name'>[];
    toolCallId?: string | null;
    toolOk?: boolean | null;
    toolStatus?: string | null;
}

export interface CollaborationSessionSnapshot {
    sessionId: string;
    active: boolean;
    mainStopped?: boolean;
    decisionPause?: DecisionPauseDto | null;
    terminalError?: { message?: string | null; error_code?: number | null } | null;
    messages?: CollaborationSnapshotMessage[];
}

const META_FENCE_RE = /```desktop_assist_meta\b[\s\S]*?(?:```|$)/g;
const SECRET_TAG_RE = /<secret:[^>]*>/g;

/** Strip `desktop_assist_meta` fenced blocks and `<secret:...>` placeholders from snapshot text. */
export function stripCollaborationMeta(text: string): string {
    return text.replace(META_FENCE_RE, '').replace(SECRET_TAG_RE, '').trim();
}

/** Fetch the authoritative server snapshot for a collaboration root session. */
export async function fetchCollaborationSessionSnapshot(
    sessionId: string,
    signal?: AbortSignal,
): Promise<CollaborationSessionSnapshot | null> {
    const url = `/api/my/ai-agent-session?session=${encodeURIComponent(sessionId)}`;
    const res = await fetch(url, {
        method: 'GET',
        credentials: 'same-origin',
        cache: 'no-store',
        headers: { Accept: 'application/json' },
        signal,
    }).catch(() => null);
    if (!res || !res.ok) return null;
    let envelope: RestEnvelope<CollaborationSessionSnapshot> | null = null;
    try {
        envelope = (await res.json()) as RestEnvelope<CollaborationSessionSnapshot>;
    } catch {
        return null;
    }
    if (!envelope?.success || envelope.code !== deskErrorCodeEnum.SUCCESS || !envelope.data) {
        return null;
    }
    return envelope.data;
}

export function buildTtsWsUrl(ticket?: string): string {
    const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    const base = `${proto}//${window.location.host}/api/desktop-assistance/tts/ws`;
    return ticket ? `${base}?ticket=${encodeURIComponent(ticket)}` : base;
}
