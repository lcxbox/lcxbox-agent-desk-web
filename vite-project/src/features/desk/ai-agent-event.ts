import type { ContentRef, ToolAuthorization, ToolStatus } from '@/services/types';
import type { AiProvenance } from '@/components/ai-generated-mark';

export type AiAgentEventKind =
    | 'status'
    | 'partial'
    | 'reasoning_partial'
    | 'partial_committed'
    | 'partial_discarded'
    | 'retracted'
    | 'message_retracted'
    | 'error'
    | 'turn_started'
    | 'tool_started'
    | 'tool_finished'
    | 'tool_model_output_projected'
    | 'visual_evidence'
    | 'document_preview'
    | 'permission_required'
    | 'answer';

export type AgentDraftState =
    | { kind: 'idle' }
    | { kind: 'streaming'; stepId: number }
    | { kind: 'awaiting_snapshot'; stepId: number; commitOrder: number }
    | { kind: 'resyncing'; minStepId: number };

export type AiAgentEvent = {
    request_id: string;
    seq: number;
    kind: AiAgentEventKind;
    turn_id?: string | null;
    model_step_id?: number | null;
    status?: string | null;
    main_request_id?: string | null;
    main_request_session_id?: string | null;
    client_message_id?: string | null;
    input_revision?: number | null;
    retraction_reason?: string | null;
    /** Whether a newly queued input waits behind other work; omitted on replay. */
    main_request_waiting?: boolean | null;
    partial_summary?: string | null;
    display_delta?: import('./openui').DisplayDelta;
    /** `retryable` with `ACTION_NEED_RETRY` asks for the same input to be sent again. */
    error?: { message?: string | null; error_code?: number | null; retryable?: boolean | null } | null;
    tool_name?: string | null;
    tool_arguments_json?: string | null;
    tool_call_id?: string | null;
    awaiting_approval?: boolean;
    tool_ok?: boolean | null;
    tool_status?: ToolStatus | null;
    authorization?: ToolAuthorization | null;
    background_task_id?: string | null;
    message_id?: string | null;
    tool_output?: string | null;
    tool_model_output?: string | null;
    tool_model_output_stage?: 'preview' | 'final' | null;
    visual_evidence?: AiAgentVisualEvidence | null;
    document_preview?: AiAgentDocumentPreview | null;
    document_preview_target_ref?: string | null;
    answer?: string | null;
    desktop_annotations?: { frame_ref_id: string; items: import('./desktop-assistance/annotation-state').DesktopAssistanceAnnotation[] } | null;
    provenance?: AiProvenance | null;
};

export type AiAgentDocumentWarning = {
    code: string;
    page?: number | null;
    detail: string;
};

export type AiAgentDocumentPreview = {
    deviceRef?: string;
    loading?: boolean;
    error?: string | null;
    descriptor: {
        preview_id: string;
        source_digest_sha256: string;
        page_count: number;
        template_version: string;
        font_set_sha256: string;
        engine: string;
        warnings: AiAgentDocumentWarning[];
    };
    page: {
        preview_id: string;
        page: number;
        page_count: number;
        width: number;
        height: number;
        pixels_per_point_milli: number;
    };
    preview_data_url: string;
};

export type AiAgentDocumentPreviewPageResponse = {
    conversation_id: string;
    preview_id: string;
    page: number;
    frame?: {
        page: AiAgentDocumentPreview['page'];
        preview_data_url: string;
    } | null;
    error?: string | null;
};

export type AiAgentVisualEvidence = {
    content?: ContentRef | null;
    schema_version: number;
    evidence_id: string;
    conversation_id: string;
    focus_input_revision: number;
    turn_id: string;
    tool_call_id: string;
    frame_id: string;
    phase: 'before' | 'observation' | 'after';
    status: 'available' | 'expired' | 'not_retained' | 'failed' | 'blocked';
    captured_at_unix_ms: number;
    frame_observation?: {
        received_at_unix_ms: number;
        receipt_age_ms: number;
        source_timestamp_ns?: number | null;
        freshness: 'fresh' | 'latest_observed' | 'unchanged_verified';
    } | null;
    expires_at_unix_ms?: number | null;
    device_id: string;
    display_summary?: string | null;
    application_summary?: string | null;
    digest_sha256?: string | null;
    size_bytes: number;
    media_type?: string | null;
    preview_data_url?: string | null;
};
