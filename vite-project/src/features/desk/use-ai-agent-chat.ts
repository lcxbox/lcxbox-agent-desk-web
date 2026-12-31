import type { DesktopSource, DesktopInput, DesktopSubmission } from './desktop-assistance/api';
import { updatePreview, type Preview, type DisplayPart } from './openui';
import { matchesAgentMessage, mergeAgentMessages } from './agent-message-history';
import { projectGoalReviewReceipt } from './agent-goal-review-receipt';
import { decisionPauseResuming, decisionRequestOf, decisionResolver, type AgentDecisionReceipt } from './agent-decision-receipt';
import type { AgentContextUsage } from './agent-context-meter';
import type { AgentFileScopeView, AgentDirectoryOperation } from './agent-file-scope';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { agentErrorMessage } from '@/lib/agent-error-i18n';
import { useToast } from '@/hooks/use-toast';
import { isTargetGoneCode } from './target-refresh';
import { v4 } from 'uuid';
import { sameSteerTarget } from './agent-input-steering';
import { REQUEST_QUEUE_PATH, lookupInput, readInputIdentities, storeInputIdentity, forgetInputIdentities,
    type PendingInputIdentity, type Promotion } from './agent-input-recovery';
import { bindSubmittedDraft, submittedDraft } from './agent-draft';
import { agentMessageId } from './agent-native-ids';

import type {
    AiAgentAsk,
    ObjectRef,
    AiAgentMainRequestSteerBody,
    SteerMember,
    SteerTarget,
    ExplicitSkillInvocation,
    IssueSelection,
    AgentCitation,
    BackgroundTaskDto,
    AiAgentDelegationSnapshot,
    AiAgentStopControl,
    CommandTaskDto,
    CapabilityGrantDto,
    ContextNoticeDto,
    DecisionPauseDto,
    PermissionDecisionBody,
    PermissionRequestDto,
    AiAgentMainRequestsDto,
    ToolAuthorization,
    ToolStatus,
} from '@/services/types';
import type { AgentUploadAttachmentPreview } from './use-agent-uploads';
import type { AgentDeviceUploadInput, AgentDeviceUploadPreview } from './use-agent-device-uploads';
import type { SkillProposalView } from '@/services/types';
import { deskErrorCodeEnum } from '@/services/types';
import {
    completeSnapshot, knownSectionsParam, requireCompleteSnapshot, reuseUnchangedCore, reuseUnchangedSections, sameOrNext,
    sectionBaseOf, type SnapshotSectionBase,
} from './agent-snapshot-sections';
import type { AgentDraftState, AiAgentDocumentPreview, AiAgentDocumentPreviewPageResponse, AiAgentEvent, AiAgentVisualEvidence } from './ai-agent-event';
import {
    SIGNALING_TYPE_CODE_ERROR,
    SIGNALING_TYPE_CODE_ASK_AI_AGENT,
    SIGNALING_TYPE_CODE_AI_AGENT_CONTEXT_UPDATED,
    SIGNALING_TYPE_CODE_AI_AGENT_OBJECT_CONTEXT_UPDATED,
    SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED,
    SIGNALING_TYPE_CODE_AI_AGENT_UPDATED,
    SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED,
    SIGNALING_TYPE_CODE_DOCUMENT_PREVIEW_PAGE_UPDATED,
    SIGNALING_TYPE_CODE_REQUEST_DOCUMENT_PREVIEW_PAGE,
    SIGNALING_TYPE_CODE_SELECT_AI_AGENT_SESSION,
    SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_CONTEXT,
    SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
} from './constants';
import type { SignalingMessage, SignalingSubscriber } from './use-desk-signaling';
import {
    parseSessionTargetList,
    type SessionTargetDescriptor,
} from './session-target-selection';

const PREVIEW_TOOL = 'desktop_preview_action';

function currentDraftStepId(state: AgentDraftState): number {
    return state.kind === 'streaming' || state.kind === 'awaiting_snapshot' ? state.stepId : 0;
}

const SNAPSHOT_TIMEOUT_MS = 30_000;
/** Earlier pages a source jump may load before giving up. */
const REVEAL_PAGE_LIMIT = 5;
type MessagePage = { hasMore: boolean; nextBeforeMessageId: string | null };
/**
 * Waits before resending an input the host asked to retry (it was still
 * deciding about the same message). About a minute in total; afterwards the
 * outcome is reported as unknown.
 */
export const DELIVERY_RETRY_DELAYS_MS = [1_000, 2_000, 4_000, 8_000, 15_000, 15_000, 15_000];
const DELIVERY_RETRY_WINDOW_MS = 75_000;

/** Whether an intake error asks the browser to resend the same input. */
export function isDeliveryRetry(error: AiAgentEvent['error']): boolean {
    return error?.error_code === deskErrorCodeEnum.ACTION_NEED_RETRY && error.retryable === true;
}


export type AiAgentMessage = {
    displayParts?: DisplayPart[];
    citations?: AgentCitation[];
    citationsIncomplete?: boolean;
    permissionReason?: string;
    contextBoundaryIds?: string[];
    id: string;
    role: 'user' | 'assistant' | 'tool_result' | 'tool_call' | 'goal_decision';
    goalDecision?: { status: 'approved' | 'denied' | 'expired'; reviewer: 'approval_ai' | 'system' };
    toolCallId?: string;
    turnId?: string | null;
    text: string;
    modelOutput?: string | null;
    modelOutputStage?: 'preview' | 'final' | null;
    reasoning?: string | null;
    finalAnswer?: boolean;
    uploads?: AgentUploadAttachmentPreview[];
    deviceUploads?: AgentDeviceUploadPreview[];
};

/** An owner input waiting outside the saved conversation. */
export type AiAgentQueuedMessage = {
    id: string;
    text: string;
    requestId: string | null;
    state: 'queued' | 'activated' | null;
};

/**
 * Input sent from this page until the saved conversation contains it.
 * `busy` places it after running work instead of at the end of the
 * conversation; `confirmedOrder` is the snapshot order at acknowledgement.
 */
type SentInput = {
    id: string;
    question: string;
    conversation: string;
    streamId: string;
    busy: boolean;
    inputRevision?: number;
    requestId?: string;
    confirmedOrder?: number;
    uploads?: AgentUploadAttachmentPreview[];
    deviceUploads?: AgentDeviceUploadPreview[];
};

const isWaitingReceipt = (state: string) => state === 'queued' || state === 'activated';

export type AiAgentToolActivity = {
    permissionReason?: string;
    permissionReview?: { state: PermissionRequestDto['state']; source?: NonNullable<PermissionRequestDto['decision']>['source'] };
    /** A submitted request whose result reaches the agent only after a decision. */
    decision?: AgentDecisionReceipt;
    callId: string;
    name: string;
    status: 'running' | 'ok' | 'failed' | 'returned';
    resultMessageId?: string;
    toolStatus?: ToolStatus | null;
    authorization?: ToolAuthorization | null;
    backgroundTaskId?: string | null;
    argumentsJson: string;
    output: string | null;
    modelOutput?: string | null;
    modelOutputStage?: 'preview' | 'final' | null;
};

export type AiAgentContextAttachment = {
    id: string;
    deviceRef?: string | null;
    kind: string;
    providerId: string;
    capabilityId: string;
    displaySummary: string;
    createdAtUnixMs: number;
    expiresAtUnixMs: number;
    state: 'active' | 'stale';
    staleReason?: string;
};

export type AiAgentWindowRef = {
    token: string;
    snapshot_id: string;
    object_kind: 'window';
};

export type ComputerActionDraftPreview = {
    schema_version: number;
    adapter: { kind: string; version: string };
    risk: string;
    reversible: boolean;
    data_egress: boolean;
    actions: Array<{
        target: Record<string, unknown>;
        action: Record<string, unknown>;
        before_summary: string;
        after_intent: string;
        verification: string;
    }>;
};

type Props = {
    desktopSource?: DesktopSource | null;
    desktopEvents?: { current: ((event: AiAgentEvent) => void) | undefined };
    deskId: string;
    targetRefs?: readonly string[];
    terminalOutput?: (sessionTargetId?: string) => ObjectRef | undefined;
    connected?: boolean;
    queueOnly?: boolean;
    /// Stable device identity for browser-side conversation intent. The OSS
    /// connection id changes after a server restart, while client_id does not.
    conversationStorageScope?: string;
    initialConversationId?: string | null;
    subscribe: (handler: SignalingSubscriber) => () => void;
    sendMessage: (
        type: number,
        data: unknown,
        connectionId?: string,
        requestId?: string,
    ) => string;
};

function storageKey(scope: string) {
    return `ai-agent-conversation:${scope}`;
}

function sessionQuery(
    deskId: string,
    identifier: string,
    knownSections?: string,
    mode: 'conversation' | 'saved_session' = 'conversation',
) {
    const known = knownSections ? `&known_sections=${encodeURIComponent(knownSections)}` : '';
    if (mode === 'saved_session') {
        return `/api/my/ai-agent-session?session=${encodeURIComponent(identifier)}${known}`;
    }
    const target = deskId ? `connection=${encodeURIComponent(deskId)}&` : '';
    return `/api/my/ai-agent-session?${target}conversation=${encodeURIComponent(identifier)}${known}`;
}

function sameEvidence(current: AiAgentVisualEvidence[], next: AiAgentVisualEvidence[]) {
    // Preview strings compare by identity; they can be large.
    const plain = ({ preview_data_url: _preview, ...rest }: AiAgentVisualEvidence) => rest;
    return current.length === next.length && current.every((item, index) =>
        item.preview_data_url === next[index].preview_data_url
        && JSON.stringify(plain(item)) === JSON.stringify(plain(next[index])));
}

function parseDraft(raw: string | null | undefined): ComputerActionDraftPreview | null {
    if (!raw) return null;
    try {
        const value = JSON.parse(raw) as ComputerActionDraftPreview;
        if (value.schema_version !== 1 || !Array.isArray(value.actions)) return null;
        return value;
    } catch {
        return null;
    }
}

function resultStatus(status?: ToolStatus | null, ok?: boolean | null): AiAgentToolActivity['status'] {
    switch (status) {
        case 'running': case 'waiting': return 'running';
        case 'completed': return 'ok';
        case 'failed': case 'partial': return 'failed';
        case null: case undefined: return ok == null ? 'returned' : ok ? 'ok' : 'failed';
        default: return 'returned';
    }
}

type ToolOutcome = Pick<AiAgentToolActivity, 'status' | 'toolStatus' | 'backgroundTaskId'>;

function progress(tool: ToolOutcome) {
    if (tool.toolStatus === 'unknown') return 3;
    if (tool.toolStatus === 'running') return 2;
    if (tool.toolStatus === 'waiting') return 1;
    if (tool.toolStatus || tool.status === 'ok' || tool.status === 'failed') return 4;
    return tool.status === 'returned' ? 1 : 0;
}

function acceptsResult(existing: ToolOutcome, next: ToolOutcome) {
    if (existing.backgroundTaskId && next.backgroundTaskId && existing.backgroundTaskId !== next.backgroundTaskId) return false;
    if (existing.toolStatus === 'unknown' && ((existing.backgroundTaskId ?? null) !== (next.backgroundTaskId ?? null)
        || !next.toolStatus || ['denied', 'skipped', 'superseded', 'not_loaded', 'unavailable', 'invalid_input'].includes(next.toolStatus))) return false;
    if (progress(existing) === 4 && existing.toolStatus && existing.toolStatus !== next.toolStatus) return false;
    return progress(existing) <= progress(next);
}

function mergeTool(existing: AiAgentToolActivity, next: AiAgentToolActivity): AiAgentToolActivity {
    const result = acceptsResult(existing, next) ? next : existing;
    const call = next.name === 'unknown' ? existing : next;
    const sameResult = Boolean(
        result.resultMessageId
        && existing.resultMessageId === result.resultMessageId
        && result.output === existing.output,
    );
    const existingStage = existing.modelOutputStage ?? null;
    const nextStage = result.modelOutputStage ?? null;
    // Strict stage ordering: `final` always beats `preview` or absent, and late
    // `preview` events/snapshots never overwrite an already-frozen `final` value.
    let modelOutput: string | null;
    let modelOutputStage: 'preview' | 'final' | null;
    if (sameResult && existingStage === 'final' && nextStage !== 'final') {
        modelOutput = existing.modelOutput ?? null;
        modelOutputStage = 'final';
    } else if (nextStage === 'final') {
        modelOutput = result.modelOutput ?? null;
        modelOutputStage = 'final';
    } else {
        modelOutput = result.modelOutput ?? (sameResult ? (existing.modelOutput ?? null) : null);
        modelOutputStage = nextStage ?? (sameResult ? existingStage : null);
    }
    return { ...result, name: call.name, argumentsJson: call.argumentsJson,
        modelOutput,
        modelOutputStage,
        authorization: result.authorization ?? existing.authorization,
        backgroundTaskId: result.backgroundTaskId ?? existing.backgroundTaskId };
}

function mergeHistory(earlier: AiAgentMessage[], latest: AiAgentMessage[], tools: AiAgentToolActivity[]) {
    const byCall = new Map(tools.map(tool => [tool.callId, tool]));
    return mergeAgentMessages(earlier, latest).filter(message => {
        if (message.role !== 'tool_result' || !message.toolCallId) return true;
        return byCall.get(message.toolCallId)?.resultMessageId === message.id;
    });
}

function upsertTool(
    tools: AiAgentToolActivity[],
    next: AiAgentToolActivity,
) {
    const index = tools.findIndex((tool) => tool.callId === next.callId);
    if (index === -1) return [...tools, next];
    const existing = tools[index];
    const merged = mergeTool(existing, next);
    return tools.map((tool, current) => current === index ? merged : tool);
}

function upsertVisualEvidence(
    current: AiAgentVisualEvidence[],
    next: AiAgentVisualEvidence,
) {
    const existing = current.find((item) => item.evidence_id === next.evidence_id);
    const merged = existing?.preview_data_url && !next.preview_data_url
        ? { ...next, status: existing.status, preview_data_url: existing.preview_data_url }
        : next;
    const without = current.filter((item) => item.evidence_id !== next.evidence_id);
    return [...without, merged].slice(-32);
}

type PersistedToolCall = {
    id: string;
    name: string;
    argumentsJson: string;
};

export type AiAgentTaskStatusProjection = {
    schemaVersion: number;
    revision: number;
    updatedAt: string;
    items: Array<{
        itemId: string;
        description: string;
        status: 'todo' | 'in_progress' | 'blocked' | 'done' | 'skipped';
        note?: string | null;
        lastUpdatedStepId: string;
    }>;
};

type PersistedSnapshotMessage = {
    displayParts?: DisplayPart[];
    citations?: AgentCitation[];
    citationsIncomplete?: boolean;
    reasoning?: string | null;
    id: string;
    turnId?: string | null;
    role: string;
    text: string;
    modelOutput?: string | null;
    modelOutputStage?: 'preview' | 'final' | null;
    finalAnswer?: boolean;
    toolCallId?: string | null;
    toolOk?: boolean | null;
    toolStatus?: ToolStatus | null;
    authorization?: ToolAuthorization | null;
    backgroundTaskId?: string | null;
    toolCalls?: PersistedToolCall[];
    uploads?: AgentUploadAttachmentPreview[];
    deviceUploads?: AgentDeviceUploadPreview[];
};

export type AiAgentGoal = {
    goalId: string;
    previousCompletedGoalId?: string | null;
    previousCompletionSummary?: string | null;
    goalRevision: number;
    goalText: string;
    deviceId: string;
    state: string;
    stateVersion: number;
    statusReason?: string | null;
    pauseReason?: string | null;
    sliceSeq: number;
    usedSlices: number;
    limitSlices: number | null;
    usedModelTokens: number;
    limitModelTokens: number | null;
    usedModelCalls: number;
    usedToolCalls: number;
    usedActiveTimeMs: number;
    limits: AiAgentGoalLimits;
    createdAtUnixMs: number;
    deadlineUnixMs: number | null;
    nextAttemptUnixMs?: number | null;
    updatedAtUnixMs: number;
    checkpointSummary?: string | null;
};

export type AiAgentGoalOpenRequest = {
    requestId: string;
    goalText: string;
    previousCompletedGoalId?: string | null;
    targetGoalId?: string | null;
    targetGoalRevision?: number | null;
    deviceId: string;
    inputRevision: number;
    limits: AiAgentGoalLimits;
    expiresAtUnixMs: number;
};

export type AiAgentGoalLimits = {
    activeTimeMs: number | null;
    modelTokens: number | null;
    modelCalls: number | null;
    toolCalls: number | null;
    slices: number | null;
    stalledSlices: number | null;
};

export type AiAgentGoalOwnerAction = 'pause' | 'resume' | 'retry_stalled' | 'cancel';

export type AiAgentApprovalDelegation = {
    delegationId: string;
    status: string;
    reviewsUsed: number;
    tokensUsed: number;
    costUsedMicros?: number | null;
    createdAtUnixMs: number;
};

export type AiAgentApprovalModelReadiness = {
    available: boolean;
    reason?: string | null;
};

const EMPTY_DEVICE_ALIASES: Record<string, string> = {};

function retractMessageInList(items: AiAgentMessage[], messageId: string): AiAgentMessage[] {
    let changed = false;
    const next = items.map(item => {
        if (item.id !== messageId) return item;
        changed = true;
        return {
            ...item,
            text: '',
            finalAnswer: false,
            displayParts: undefined, reasoning: null,
            citations: undefined,
            citationsIncomplete: undefined,
        };
    });
    return changed ? next : items;
}

export type PersistedSnapshot = {
    interactiveMessageId?: string | null;
    temporaryConversation?: boolean | null;
    pendingSafetyReview?: boolean;
    pendingSafetyMessageIds?: string[];
    safetyRetractionRevision?: number;
    controlRevision: number;
    mainStopped: boolean;
    subagents: AiAgentDelegationSnapshot;
    actionPermissionReasons?: Record<string, string>;
    requestId?: string;
    fileScope?: AgentFileScopeView;
    deviceAliases?: Record<string, string>;
    terminalError?: { message: string; error_code?: number | null } | null;
    goal?: AiAgentGoal | null;
    pendingGoalOpenRequest?: AiAgentGoalOpenRequest | null;
    approvalDelegation?: AiAgentApprovalDelegation | null;
    approvalModelReadiness?: AiAgentApprovalModelReadiness | null;
    skillProposals?: SkillProposalView[];
    decisionPause?: DecisionPauseDto | null;
    contextNotices?: ContextNoticeDto[];
    contextUsage?: AgentContextUsage | null;
    sessionId: string;
    sessionGeneration?: number;
    seq: number;
    active: boolean;
    latestInputSeq?: number;
    inputRevision?: number;
    handledInputSeq?: number;
    steerTarget?: SteerTarget | null;
    steeringMembers?: SteerMember[];
    mainRequests?: AiAgentMainRequestsDto['items'];
    taskStatusProjection?: AiAgentTaskStatusProjection | null;
    permissionRequests?: PermissionRequestDto[];
    backgroundTasks?: BackgroundTaskDto[];
    commandTasks?: CommandTaskDto[];
    capabilityGrants?: CapabilityGrantDto[];
    messages: PersistedSnapshotMessage[];
    messagePage?: {
        hasMore: boolean;
        nextBeforeMessageId?: string | null;
        limit: number;
    };
    contextAttachments?: AiAgentContextAttachment[];
    visualEvidence?: AiAgentVisualEvidence[];
};

export function projectPersistedSnapshot(snapshot: Pick<PersistedSnapshot, 'messages' | 'actionPermissionReasons' | 'contextAttachments' | 'taskStatusProjection' | 'permissionRequests' | 'backgroundTasks' | 'capabilityGrants' | 'latestInputSeq' | 'handledInputSeq' | 'skillProposals' | 'fileScope' | 'decisionPause'>) {
    const messages: AiAgentMessage[] = [];
    const resolveDecision = decisionResolver(snapshot);
    let tools: AiAgentToolActivity[] = [];
    let draft: ComputerActionDraftPreview | null = null;
    // A direct call waiting for approval has no result yet; its request item
    // carries the call id, so the row shows the pending decision instead of
    // a running tool.
    const waitingCalls = new Map(snapshot.permissionRequests
        ?.filter(request => request.state === 'pending' || request.state === 'needs_revalidation')
        .flatMap(request => request.items.map(item => [item.itemId, request] as const)));
    // A background receipt can arrive on a later page or after an unknown placeholder.
    const results = new Map<string, PersistedSnapshotMessage>();
    const authorities = new Map<string, ToolAuthorization>();
    for (const message of snapshot.messages) {
        if (!message.toolCallId || (message.role !== 'tool' && message.role !== 'untrusted_output')) continue;
        const previous = results.get(message.toolCallId);
        if (previous) {
            const outcome = (item: PersistedSnapshotMessage): ToolOutcome => ({
                toolStatus: item.toolStatus, status: resultStatus(item.toolStatus, item.toolOk),
                backgroundTaskId: item.backgroundTaskId,
            });
            if (!acceptsResult(outcome(previous), outcome(message))) continue;
        }
        if (message.authorization) authorities.set(message.toolCallId, message.authorization);
        results.set(message.toolCallId, message);
    }
    const announced = new Set<string>();
    for (const message of snapshot.messages) {
        const goalReceipt = projectGoalReviewReceipt(message);
        if (goalReceipt) messages.push(goalReceipt);
        if ((message.role === 'user' || message.role === 'assistant') && (message.text || (message.role === 'assistant' && (message.reasoning || message.displayParts?.length)))) {
            messages.push({
                id: message.id,
                role: message.role,
                text: message.text,
                turnId: message.turnId,
                ...(message.displayParts?.length ? { displayParts: message.displayParts } : {}),
                citations: message.citations,
                citationsIncomplete: message.citationsIncomplete,
                reasoning: message.role === 'assistant' ? message.reasoning : undefined,
                ...(message.role === 'assistant' && message.finalAnswer ? { finalAnswer: true } : {}),
                ...(message.role === 'user' && message.uploads?.length ? { uploads: message.uploads } : {}),
                ...(message.role === 'user' && message.deviceUploads?.length ? { deviceUploads: message.deviceUploads } : {}),
            });
        }
        for (const call of message.toolCalls ?? []) {
            if (!announced.has(call.id)) messages.push({ id: `tool-call-${call.id}`, role: 'tool_call', toolCallId: call.id, turnId: message.turnId, text: '', contextBoundaryIds: [message.id] });
            announced.add(call.id);
            const waiting = waitingCalls.get(call.id);
            tools = upsertTool(tools, {
                callId: call.id,
                name: call.name,
                ...(waiting && { permissionReview: { state: waiting.state, source: waiting.decision?.source } }),
                status: 'running',
                argumentsJson: call.argumentsJson,
                output: null,
                modelOutput: null,
            });
            if (call.name === PREVIEW_TOOL) {
                draft = parseDraft(call.argumentsJson) ?? draft;
            }
        }
        if ((message.role === 'tool' || message.role === 'untrusted_output') && message.toolCallId) {
            if (results.get(message.toolCallId) !== message) continue;
            announced.add(message.toolCallId);
            const existing = tools.find((tool) => tool.callId === message.toolCallId);
            if (!existing) {
                messages.push({ id: `tool-call-${message.toolCallId}`, role: 'tool_call', toolCallId: message.toolCallId, turnId: message.turnId, text: '', contextBoundaryIds: [message.id] });
            }
            let permissionReason: string | undefined;
            const status = resultStatus(message.toolStatus, message.toolOk);
            let nativeFileResult = false;
            let decision: AgentDecisionReceipt | undefined;
            try {
                const native = JSON.parse(message.text);
                permissionReason = snapshot.actionPermissionReasons?.[String(native.work_id)];
                // A decision receipt is not the tool result: the agent
                // receives the decision when the server resumes the turn.
                const submitted = native && typeof native === 'object' ? decisionRequestOf(existing?.name, native) : null;
                if (submitted) decision = resolveDecision(submitted.kind, submitted.requestId);
                nativeFileResult = ['file_artifact', 'text_file_mutation', 'text_create', 'restore_changes'].includes(native.output?.kind);
            } catch { /* Non-native results have no work binding. */ }
            tools = upsertTool(tools, {
                callId: message.toolCallId,
                permissionReason,
                ...(decision && { decision }),
                name: existing?.name ?? 'unknown',
                status,
                toolStatus: message.toolStatus,
                authorization: authorities.get(message.toolCallId),
                resultMessageId: message.id,
                backgroundTaskId: message.backgroundTaskId,
                argumentsJson: existing?.argumentsJson ?? '{}',
                output: message.text,
                modelOutput: message.modelOutput ?? null,
                modelOutputStage: message.modelOutputStage ?? null,
            });
            if (status !== 'running' && message.text && (existing?.name === 'command_run' || nativeFileResult || message.backgroundTaskId || (status === 'failed' && permissionReason))) {
                messages.push({
                    id: message.id,
                    role: 'tool_result',
                    toolCallId: message.toolCallId,
                    turnId: message.turnId,
                    text: message.text,
                    ...(message.modelOutput != null ? { modelOutput: message.modelOutput } : {}),
                    ...(message.modelOutputStage != null ? { modelOutputStage: message.modelOutputStage } : {}),
                    permissionReason,
                });
            }
        }
    }
    let lastVisible: AiAgentMessage | undefined;
    for (const raw of snapshot.messages) {
        lastVisible = messages.find(message => message.id === raw.id || message.contextBoundaryIds?.includes(raw.id)) ?? lastVisible;
        if (lastVisible && lastVisible.id !== raw.id) {
            lastVisible.contextBoundaryIds = [...new Set([...(lastVisible.contextBoundaryIds ?? []), raw.id])];
        }
    }
    return {
        messages,
        tools,
        draft,
        attachments: Array.isArray(snapshot.contextAttachments)
            ? snapshot.contextAttachments
            : [],
        taskStatusProjection: snapshot.taskStatusProjection ?? null,
        permissionRequests: Array.isArray(snapshot.permissionRequests)
            ? snapshot.permissionRequests
            : [],
        backgroundTasks: Array.isArray(snapshot.backgroundTasks)
            ? snapshot.backgroundTasks
            : [],
        capabilityGrants: Array.isArray(snapshot.capabilityGrants)
            ? snapshot.capabilityGrants
            : [],
        pendingInputCount: Math.max(
            0,
            (snapshot.latestInputSeq ?? 0) - (snapshot.handledInputSeq ?? 0),
        ),
        decisionResuming: decisionPauseResuming(snapshot),
    };
}

export function useAiAgentChat({
    desktopSource, desktopEvents,
    deskId,
    targetRefs,
    terminalOutput,
    connected,
    queueOnly = false,
    conversationStorageScope = deskId,
    initialConversationId,
    subscribe,
    sendMessage,
}: Props) {
    const { t } = useTranslation();
    // Changing language must not reset the conversation or its snapshot requests.
    const translate = useRef(t);
    const { toast } = useToast();
    const toastRef = useRef(toast);
    toastRef.current = toast;
    translate.current = t;
    const targetSelectionEnabled = Boolean(deskId) && connected !== undefined;
    const temporaryConversationRef = useRef(false);
    const [temporaryConversation, setTemporaryConversation] = useState(false);
    const sessionModeRef = useRef<'conversation' | 'saved_session'>('conversation');
    const [readOnlySessionId, setReadOnlySessionId] = useState<string | null>(null);
    const [contextUsage, setContextUsage] = useState<AgentContextUsage | null>(null);
    const [contextNotices, setContextNotices] = useState<ContextNoticeDto[]>([]);
    const [messages, setMessages] = useState<AiAgentMessage[]>([]);
    const [tools, setTools] = useState<AiAgentToolActivity[]>([]);
    const [draft, setDraft] = useState<ComputerActionDraftPreview | null>(null);
    const [preview, setPreviewState] = useState<Preview | null>(null);
    const previewRef = useRef<Preview | null>(null);
    const setPreview = useCallback((value: Preview | null) => {
        previewRef.current = value;
        setPreviewState(value);
    }, []);
    const withdrawn = useRef(new Set<string>());
    const [interactiveId, setInteractiveId] = useState<string | null>(null);
    const [partial, setPartialState] = useState('');
    const partialRef = useRef('');
    const [reasoningPartial, setReasoningPartialState] = useState('');
    const reasoningPartialRef = useRef('');
    const [draftState, setDraftState] = useState<AgentDraftState>({ kind: 'idle' });
    const draftStateRef = useRef<AgentDraftState>({ kind: 'idle' });
    const maxSeenStepIdRef = useRef(0);
    const setPartial = useCallback((next: string | ((current: string) => string)) => {
        const value = typeof next === 'function' ? next(partialRef.current) : next;
        partialRef.current = value;
        setPartialState(value);
    }, []);
    const setReasoningPartial = useCallback((next: string | ((current: string) => string)) => {
        const value = typeof next === 'function' ? next(reasoningPartialRef.current) : next;
        reasoningPartialRef.current = value;
        setReasoningPartialState(value);
    }, []);
    const setDraftPhase = useCallback((next: AgentDraftState) => {
        draftStateRef.current = next;
        setDraftState(next);
    }, []);
    const clearDraft = useCallback(() => {
        setPreview(null);
        setPartial('');
        setReasoningPartial('');
        setDraftPhase({ kind: 'idle' });
    }, [setDraftPhase, setPartial, setReasoningPartial]);
    const resetDraftStream = useCallback(() => {
        maxSeenStepIdRef.current = 0;
        clearDraft();
    }, [clearDraft]);
    const holdDraftForSnapshot = useCallback((overrideText?: string | null) => {
        const hasOverride = typeof overrideText === 'string' && overrideText.length > 0;
        if (hasOverride) setPartial(overrideText);
        const current = draftStateRef.current;
        if (current.kind === 'streaming' || hasOverride) {
            const stepId = current.kind === 'streaming' || current.kind === 'awaiting_snapshot'
                ? current.stepId
                : maxSeenStepIdRef.current;
            const commitOrder = current.kind === 'awaiting_snapshot' && !hasOverride
                ? current.commitOrder
                : snapshotRequestOrder.current;
            setDraftPhase({ kind: 'awaiting_snapshot', stepId, commitOrder });
        }
    }, [setDraftPhase, setPartial]);
    const applyDraftDelta = useCallback((channel: 'text' | 'reasoning', delta: string, eventStep: number | null) => {
        if (eventStep !== null && previewRef.current && eventStep > previewRef.current.step) setPreview(null);
        const setTarget = channel === 'text' ? setPartial : setReasoningPartial;
        const setOther = channel === 'text' ? setReasoningPartial : setPartial;
        const current = draftStateRef.current;
        switch (current.kind) {
            case 'resyncing':
                if (eventStep !== null && eventStep > current.minStepId) {
                    if (eventStep > maxSeenStepIdRef.current) maxSeenStepIdRef.current = eventStep;
                    setDraftPhase({ kind: 'streaming', stepId: eventStep });
                    setTarget(delta);
                    setOther('');
                }
                break;
            case 'streaming':
                if (eventStep !== null && eventStep < current.stepId) break;
                if (eventStep !== null && eventStep > current.stepId) {
                    if (eventStep > maxSeenStepIdRef.current) maxSeenStepIdRef.current = eventStep;
                    setDraftPhase({ kind: 'streaming', stepId: eventStep });
                    setTarget(delta);
                    setOther('');
                } else {
                    setTarget(existing => existing + delta);
                }
                break;
            case 'awaiting_snapshot': {
                if (eventStep !== null && eventStep < current.stepId) break;
                const nextStep = eventStep ?? current.stepId;
                if (nextStep > maxSeenStepIdRef.current) maxSeenStepIdRef.current = nextStep;
                setDraftPhase({ kind: 'streaming', stepId: nextStep });
                setTarget(delta);
                setOther('');
                break;
            }
            case 'idle': {
                if (eventStep !== null && eventStep < maxSeenStepIdRef.current) break;
                const nextStep = eventStep ?? maxSeenStepIdRef.current;
                if (nextStep > maxSeenStepIdRef.current) maxSeenStepIdRef.current = nextStep;
                setDraftPhase({ kind: 'streaming', stepId: nextStep });
                setTarget(delta);
                break;
            }
        }
    }, [setDraftPhase, setPartial, setReasoningPartial]);
    const [status, setStatus] = useState('idle');
    const [error, setError] = useState<string | null>(null);
    const [directoryError, setDirectoryError] = useState<string | null>(null);
    const currentDesktop = useRef(desktopSource);
    currentDesktop.current = desktopSource;
    const pendingDelivery = useRef<{
        id: string; question: string; conversation: string; requestId: string;
        payload: AiAgentAsk & { desktop?: DesktopInput | null }; sentAt: number; draftGeneration?: object; cardId?: string;
        /** Resends the host asked for, and when it first asked. */
        hostRetries?: { count: number; since: number };
    } | null>(null);
    const deliveryRetryTimer = useRef<number | null>(null);
    const clearDeliveryRetry = useCallback(() => {
        if (deliveryRetryTimer.current !== null) window.clearTimeout(deliveryRetryTimer.current);
        deliveryRetryTimer.current = null;
    }, []);
    const deliveryFailure = useRef<string | null>(null);
    const suppressedTerminalErrorRef = useRef<{
        conversationId: string;
        clientMessageId: string;
        streamId: string | null;
        baselineInputRevision: number;
        baselineHandledInputSeq: number;
        acknowledged: boolean;
        baselineSnapshotSeq: number;
        baselineRequestId: string | null;
    } | null>(null);
    const deliveryStateRef = useRef<'sending' | 'unconfirmed' | null>(null);
    // A rejected approval stays visible while its card is still pending; a
    // snapshot refresh of that pending state must not hide why it failed.
    const decisionFailure = useRef<{ requestId: string; message: string } | null>(null);
    const [deliveryState, setDeliveryStateRaw] = useState<'sending' | 'unconfirmed' | null>(null);
    const setDeliveryState = useCallback((value: 'sending' | 'unconfirmed' | null) => {
        deliveryStateRef.current = value;
        if (value === 'unconfirmed') {
            suppressedTerminalErrorRef.current = null;
        }
        setDeliveryStateRaw(value);
    }, []);
    const [acceptedInput, setAcceptedInput] = useState<{ id: string; question: string; draftGeneration?: object } | null>(null);
    const sentInputs = useRef<SentInput[]>([]);
    const [sentInputView, setSentInputView] = useState<SentInput[]>([]);
    const updateSentInputs = useCallback((update: (items: SentInput[]) => SentInput[]) => {
        const next = update(sentInputs.current);
        if (next.length === sentInputs.current.length && next.every((item, index) => item === sentInputs.current[index])) return;
        sentInputs.current = next;
        setSentInputView(next);
    }, []);
    const patchSentInput = useCallback((matches: (item: SentInput) => boolean, patch: (item: SentInput) => Partial<SentInput>) =>
        updateSentInputs(items => items.map(item => matches(item) ? { ...item, ...patch(item) } : item)), [updateSentInputs]);
    const removeSentInputs = useCallback((matches: (item: SentInput) => boolean) =>
        updateSentInputs(items => items.filter(item => !matches(item))), [updateSentInputs]);
    const acknowledgeDelivery = useCallback(() => {
        const pending = pendingDelivery.current;
        if (!pending) return;
        console.info('[agent-input] accepted', { messageId: pending.id, requestId: pending.requestId });
        const order = snapshotRequestOrder.current;
        patchSentInput(item => item.id === pending.id && item.confirmedOrder === undefined, () => ({ confirmedOrder: order }));
        storeInputIdentity(conversationStorageScope, pending.conversation, pending.id);
        if (!pending.cardId) setAcceptedInput({ id: pending.id, question: pending.question, draftGeneration: pending.draftGeneration });
        clearDeliveryRetry();
        pendingDelivery.current = null;
        deliveryFailure.current = null;
        // A parallel snapshot may lose the queue read race after this acknowledgement.
        const baseline = suppressedTerminalErrorRef.current;
        if (baseline?.clientMessageId === pending.id && baseline.conversationId === pending.conversation) {
            baseline.acknowledged = true;
        }
        setDeliveryState(null);
    }, [clearDeliveryRetry, conversationStorageScope, patchSentInput]);
    useEffect(() => {
        if (deliveryState !== 'sending') return;
        const timer = window.setInterval(() => {
            const pending = pendingDelivery.current;
            if (pending && deliveryRetryTimer.current === null && Date.now() - pending.sentAt >= 15_000) {
                console.warn('[agent-input] receipt timeout', { messageId: pending.id, requestId: pending.requestId });
                setDeliveryState('unconfirmed');
            }
        }, 1_000);
        return () => window.clearInterval(timer);
    }, [deliveryState]);
    const [attachments, setAttachments] = useState<AiAgentContextAttachment[]>([]);
    const [fileScope, setFileScope] = useState<AgentFileScopeView>({ revision: 0, directories: [] });
    const [deviceAliases, setDeviceAliases] = useState<Record<string, string>>(EMPTY_DEVICE_ALIASES);
    const directorySelectors = useRef<{ conversationId: string; clientRequestId: string } | null>(null);
    const [hydrating, setHydrating] = useState(false);
    const [historyRestoreFailed, setHistoryRestoreFailed] = useState(false);
    const [pendingSafetyReview, setPendingSafetyReview] = useState(false);
    const [remoteActive, setRemoteActive] = useState(false);
    const [contextUpdating, setContextUpdating] = useState(false);
    const [approvalInitializing, setApprovalInitializing] = useState(false);
    const [approvalInitializationFailed, setApprovalInitializationFailed] = useState(false);
    const approvalInitializationAttempt = useRef<string | null>(null);
    const approvalContextRequest = useRef<string | null>(null);
    const [taskStatusProjection, setTaskStatusProjection] =
        useState<AiAgentTaskStatusProjection | null>(null);
    const [goal, setGoal] = useState<AiAgentGoal | null>(null);
    const [goalUpdating, setGoalUpdating] = useState(false);
    const [pendingGoalOpenRequest, setPendingGoalOpenRequest] = useState<AiAgentGoalOpenRequest | null>(null);
    const [goalOpenUpdating, setGoalOpenUpdating] = useState(false);
    const [approvalDelegation, setApprovalDelegation] = useState<AiAgentApprovalDelegation | null>(null);
    const [approvalModelReadiness, setApprovalModelReadiness] = useState<AiAgentApprovalModelReadiness | null>(null);
    const [skillProposals, setSkillProposals] = useState<SkillProposalView[]>([]);
    const [decisionPause, setDecisionPause] = useState<DecisionPauseDto | null>(null);
    const [approvalUpdating, setApprovalUpdating] = useState(false);
    const [permissionRequests, setPermissionRequests] = useState<PermissionRequestDto[]>([]);
    const [backgroundTasks, setBackgroundTasks] = useState<BackgroundTaskDto[]>([]);
    const [commandTasks, setCommandTasks] = useState<CommandTaskDto[]>([]);
    const [subagents, setSubagents] = useState<AiAgentDelegationSnapshot>({ subagents: [], parent_session_id: null, subagent_id: null });
    const [mainStopped, setMainStopped] = useState(false);
    const [taskCancelling, setTaskCancelling] = useState<string | null>(null);
    const [capabilityGrants, setCapabilityGrants] = useState<CapabilityGrantDto[]>([]);
    const [outcomeDisposing, setOutcomeDisposing] = useState(false);
    const [permissionUpdating, setPermissionUpdating] = useState(false);
    const [browserConnectionId, setBrowserConnectionId] = useState<string | null>(null);
    const permissionSubmission = useRef<{ epoch: number } | null>(null);
    useEffect(() => {
        permissionSubmission.current = null;
        setPermissionUpdating(false);
        return () => { permissionSubmission.current = null; };
    }, [deskId, connected]);
    const [grantRevoking, setGrantRevoking] = useState<string | null>(null);
    const [pendingInputCount, setPendingInputCount] = useState(0);
    const [requestQueue, setRequestQueue] = useState<(AiAgentMainRequestsDto & { conversation: string }) | null>(null);
    const [steerTarget, setSteerTarget] = useState<SteerTarget | null>(null);
    const [steerWaiting, setSteerWaiting] = useState(false);
    const [recoveringInput, setRecoveringInput] = useState(false);
    const [retryingLookup, setRetryingLookup] = useState(false);
    const lookupController = useRef<AbortController | null>(null);
    const restoredInputs = useRef(new Map<string, PendingInputIdentity>());
    const [promotions, setPromotions] = useState<Record<string, Promotion>>({});
    const promotionLocks = useRef(new Map<string, PendingInputIdentity>());
    const appliedSteers = useRef(new Map<string, number>());
    const joinedRequests = useRef(new Set<string>());
    const stream = useRef<{ id: string; turn?: string | null; revision: number } | null>(null);
    const earlyProgress = useRef(new Map<string, SignalingMessage[]>());
    const priorTurns = useRef(new Set<string>());
    const resetSteering = useCallback(() => {
        stream.current = null;
        earlyProgress.current.clear();
        priorTurns.current.clear();
        appliedSteers.current.clear();
        joinedRequests.current.clear();
        promotionLocks.current.clear();
        restoredInputs.current.clear();
        lookupController.current?.abort();
        setRetryingLookup(false);
        setPromotions({});
        setSteerTarget(null);
        setSteerWaiting(false);
        setRecoveringInput(false);
    }, []);
    const [resumingQueue, setResumingQueue] = useState(false);
    // Sending reads the latest rendered state, not the one its callback captured.
    const visibleWork = useRef({ remoteActive, mainStopped, decisionPause, permissionRequests, requestQueue });
    visibleWork.current = { remoteActive, mainStopped, decisionPause, permissionRequests, requestQueue };
    const queueReadOrder = useRef(0);
    const queuedSession = useRef<{ conversation: string; sessionId: string } | null>(null);
    const queueStreamIds = useRef(new Set<string>());
    const rememberQueueStream = useCallback((id: string) => {
        const ids = queueStreamIds.current;
        ids.add(id);
        if (ids.size > 64) {
            const oldest = ids.values().next().value;
            if (oldest !== undefined) ids.delete(oldest);
        }
    }, []);
    const [messagePage, setMessagePageState] = useState<MessagePage>({ hasMore: false, nextBeforeMessageId: null });
    // Paging reads the latest cursor before React renders the previous page.
    const messagePageRef = useRef<MessagePage>(messagePage);
    const setMessagePage = useCallback((page: MessagePage) => {
        messagePageRef.current = page;
        setMessagePageState(page);
    }, []);
    // Set while the model summarizes earlier history; any later event ends it.
    const [contextCompressing, setContextCompressing] = useState(false);
    const [loadingOlderMessages, setLoadingOlderMessages] = useState(false);
    const [visualEvidence, setVisualEvidence] = useState<AiAgentVisualEvidence[]>([]);
    const [documentPreviews, setDocumentPreviews] = useState<AiAgentDocumentPreview[]>([]);
    const documentPreviewPageRequests = useRef(new Map<string, { previewId: string; deviceRef?: string; sessionId: string; page: number }>());
    const [sessionTarget, setSessionTarget] = useState<SessionTargetDescriptor | null>(null);
    const [sessionTargets, setSessionTargets] = useState<SessionTargetDescriptor[]>([]);
    const [sessionTargetReady, setSessionTargetReady] = useState(!targetSelectionEnabled);
    const [sessionTargetResolving, setSessionTargetResolving] = useState(false);
    const activeRequest = useRef<string | null>(null);
    const snapshotActiveRequest = useRef<string | null>(null);
    const answeredTurnRef = useRef<{ requestId?: string | null; turnId?: string | null } | null>(null);
    const [stopping, setStopping] = useState(false);
    const [stopConfirmation, setStopConfirmation] = useState<{
        session: string; conversation: string; inputRevision: number; controlRevision: number;
    } | null>(null);
    const stopPending = useRef(false);
    const stopOperation = useRef<object | null>(null);
    const clearStopping = useCallback((force = false) => {
        if (stopOperation.current && !force) return;
        if (force) stopOperation.current = null;
        stopPending.current = false;
        setStopping(false);
    }, []);
    const contextRequest = useRef<string | null>(null);
    const contextTimer = useRef<number | null>(null);
    const conversationId = useRef<string | null>(null);
    const conversationKeySeq = useRef(1);
    const conversationKey = useRef('new:1');
    const snapshotEpoch = useRef(0);
    const snapshotRequestOrder = useRef(0);
    /**
     * The local request the server has acknowledged, with the snapshot order
     * current at that moment. Only a snapshot requested after the
     * acknowledgement can prove that request ended; an older one may predate it.
     */
    const activeRequestAck = useRef<{ requestId: string; order: number } | null>(null);
    const stoppingRequest = useRef<string | null>(null);
    const acknowledgeActiveRequest = (requestId: string) => {
        if (activeRequestAck.current?.requestId !== requestId) {
            activeRequestAck.current = { requestId, order: snapshotRequestOrder.current };
        }
    };
    const snapshotAcceptanceFloor = useRef(0);
    // Sections of the last applied tail snapshot, sent back as `known_sections`.
    const snapshotSections = useRef<{ conversationId: string; epoch: number; base: SnapshotSectionBase } | null>(null);
    // The last applied tail snapshot, whose unchanged values are reused.
    const appliedSnapshot = useRef<Record<string, unknown> | null>(null);
    // Message and tool projections, kept while their inputs are the same objects.
    const projectionCache = useRef<{
        inputs: unknown[];
        output: Pick<ReturnType<typeof projectPersistedSnapshot>, 'messages' | 'tools' | 'draft'>;
    } | null>(null);
    const snapshotWatermark = useRef<{
        conversationId: string;
        sessionId: string;
        sessionGeneration: number;
        seq: number;
        requestOrder: number;
        inputRevision?: number;
        controlRevision: number;
        settledRequestIds: Set<string>;
        pendingSafetyReview?: boolean;
        pendingSafetyMessageIds?: string[];
        safetyRetractionRevision?: number;
    } | null>(null);
    const safetyRetractionWatermarkRef = useRef(0);
    const observedPendingSafetyIdsRef = useRef<Set<string>>(new Set());
    const refreshTimelineRef = useRef<(invalidated?: boolean) => void>(() => undefined);
    // Retain only durable snapshots, not optimistic/streaming messages. Once
    // history is expanded, tail polling must not collapse the loaded window.
    const historyWindow = useRef<{
        conversationId: string;
        sessionId: string;
        sessionGeneration: number;
        expanded: boolean;
        messages: AiAgentMessage[];
        tools: AiAgentToolActivity[];
        page: { hasMore: boolean; nextBeforeMessageId: string | null };
    } | null>(null);
    const olderRequest = useRef<object | null>(null);
    const lastSeq = useRef(-1);
    const applySteer = useCallback((conversation: string, requestId: string, id: string, revision: number, head?: string | null) => {
        if (conversationId.current !== conversation || appliedSteers.current.has(requestId)) return;
        appliedSteers.current.set(requestId, revision);
        if (head && head !== requestId) joinedRequests.current.add(requestId);
        rememberQueueStream(head ?? requestId);
        const previous = snapshotWatermark.current;
        if (revision > (previous?.inputRevision ?? 0) && revision > (stream.current?.revision ?? 0)) {
            snapshotAcceptanceFloor.current = snapshotRequestOrder.current + 1;
            if (activeRequest.current !== (head ?? requestId)) {
                if (activeRequest.current) previous?.settledRequestIds.add(activeRequest.current);
                if (snapshotActiveRequest.current) previous?.settledRequestIds.add(snapshotActiveRequest.current);
                activeRequest.current = null;
                activeRequestAck.current = null;
                snapshotActiveRequest.current = null;
                answeredTurnRef.current = null;
                resetDraftStream();
                setSteerWaiting(true);
                setRemoteActive(true);
                setDraft(null);
            }
        }
        queueReadOrder.current++;
        const receipt = visibleWork.current.requestQueue?.items.find(item => item.requestId === requestId);
        setRequestQueue(current => current && { ...current, items: current.items.filter(item => item.requestId !== requestId) });
        updateSentInputs(items => {
            if (items.some(item => item.id === id)) return items.map(item => item.id === id
                ? { ...item, busy: false, inputRevision: revision, requestId } : item);
            return receipt?.question ? [...items, { id, conversation, streamId: requestId, requestId, busy: false,
                inputRevision: revision, question: receipt.question, confirmedOrder: snapshotRequestOrder.current }] : items;
        });
    }, [rememberQueueStream, resetDraftStream, updateSentInputs]);

    const acknowledgeRestoredInput = useCallback((conversation: string, id: string) => {
        const question = submittedDraft(conversationStorageScope, id);
        if (question) setAcceptedInput({ id, question });
        restoredInputs.current.delete(id);
        storeInputIdentity(conversationStorageScope, conversation, id);
        setRecoveringInput(restoredInputs.current.size > 0);
    }, [conversationStorageScope]);

    const sessionTargetRequest = useRef<string | null>(null);

    /**
     * A snapshot (`snapshotOrder` set) replaces the queue view as a whole; a
     * separate list read only adds or updates receipts, because it can
     * return after a newer snapshot already settled some of them.
     */
    const observeQueue = useCallback((conversation: string, queue: AiAgentMainRequestsDto, snapshotOrder?: number) => {
        queuedSession.current = { conversation, sessionId: queue.sessionId };
        for (const item of queue.items) {
            // A matching queue receipt can arrive after the exact lookup failed.
            const restored = restoredInputs.current.get(item.clientMessageId);
            if (restored?.intent.kind === 'queue' && (!restored.session || restored.session === queue.sessionId)) {
                acknowledgeRestoredInput(conversation, item.clientMessageId);
            }
            if (item.steerTarget && item.inputRevision != null) {
                applySteer(conversation, item.requestId, item.clientMessageId, item.inputRevision, item.steeringHeadId);
            }
        }
        queue = { ...queue, items: queue.items.filter(item => !appliedSteers.current.has(item.requestId)) };
        setRequestQueue(current => {
            if (snapshotOrder !== undefined || current?.conversation !== conversation
                || current.sessionId !== queue.sessionId) return { ...queue, conversation };
            const items = [...current.items];
            for (const item of queue.items) {
                const index = items.findIndex(existing => existing.requestId === item.requestId);
                if (index === -1) items.push(item);
                else items[index] = item;
            }
            return { ...current, items: items.sort((left, right) => left.acceptedAtMs - right.acceptedAtMs) };
        });
        for (const item of queue.items) {
            if (isWaitingReceipt(item.state)) rememberQueueStream(item.requestId);
            else queueStreamIds.current.delete(item.requestId);
        }
        const pending = pendingDelivery.current;
        if (pending?.conversation === conversation
            && queue.items.some(item => item.clientMessageId === pending.id)
            && pending.payload.intent.kind === 'queue') {
            acknowledgeDelivery();
        }
        const baseline = suppressedTerminalErrorRef.current;
        if (baseline?.conversationId === conversation && queue.items.some(item =>
            item.clientMessageId === baseline.clientMessageId && ['failed', 'cancelled', 'superseded'].includes(item.state))) {
            suppressedTerminalErrorRef.current = null;
        }
        const failed = new Set(queue.items.filter(item => item.state === 'failed').map(item => item.clientMessageId));
        // Server reads receipts before messages, so a snapshot requested after
        // the acknowledgement without this input's text has already saved it.
        const waiting = new Set(queue.items.filter(item => item.question != null).map(item => item.clientMessageId));
        removeSentInputs(item => item.conversation === conversation && (failed.has(item.id)
            || (snapshotOrder !== undefined && item.confirmedOrder !== undefined
                && snapshotOrder > item.confirmedOrder && !waiting.has(item.id))));
    }, [acknowledgeDelivery, acknowledgeRestoredInput, applySteer, rememberQueueStream, removeSentInputs]);

    const loadRequestQueue = useCallback(async (expectedConversation: string) => {
        const order = ++queueReadOrder.current;
        const epoch = snapshotEpoch.current;
        const expectedGeneration = snapshotWatermark.current?.conversationId === expectedConversation
            ? snapshotWatermark.current.sessionGeneration : null;
        const saved = queuedSession.current;
        const query = saved?.conversation === expectedConversation
            ? new URLSearchParams({ session: saved.sessionId })
            : new URLSearchParams(deskId
                ? { connection: deskId, conversation: expectedConversation }
                : { conversation: expectedConversation });
        try {
            const response = await fetch(`${REQUEST_QUEUE_PATH}?${query}`, {
                credentials: 'include', cache: 'no-store', headers: { Accept: 'application/json' },
                signal: AbortSignal.timeout(SNAPSHOT_TIMEOUT_MS),
            });
            const body = response.ok ? await response.json() : null;
            if (conversationId.current !== expectedConversation || epoch !== snapshotEpoch.current
                || order !== queueReadOrder.current
                || (expectedGeneration !== null && snapshotWatermark.current
                    && snapshotWatermark.current.conversationId === expectedConversation
                    && snapshotWatermark.current.sessionGeneration !== expectedGeneration)) return;
            // An unresolved selector is not an authoritative empty queue.
            if (body?.success === false) return body.code === deskErrorCodeEnum.PERMISSION_ERROR ? null : undefined;
            const queue = body?.data as AiAgentMainRequestsDto | undefined;
            if (!Array.isArray(queue?.items) || typeof queue.sessionId !== 'string') return;
            observeQueue(expectedConversation, queue);
            return queue;
        } catch { /* Keep the last authoritative queue view on a failed read. */ }
    }, [deskId, observeQueue]);

    const cancelQueuedRequest = useCallback(async (requestId: string) => {
        if (sessionModeRef.current === 'saved_session') return;
        if (promotionLocks.current.has(requestId) || appliedSteers.current.has(requestId)) return;
        const saved = queuedSession.current;
        if (!saved || conversationId.current !== saved.conversation) return;
        try {
            const response = await fetch(`${REQUEST_QUEUE_PATH}/cancel`, {
                method: 'POST', credentials: 'include',
                headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
                body: JSON.stringify({ session: saved.sessionId, requestId }),
                signal: AbortSignal.timeout(SNAPSHOT_TIMEOUT_MS),
            });
            const body = response.ok ? await response.json() : null;
            if (conversationId.current !== saved.conversation) return;
            if (body?.success !== true) {
                setError(agentErrorMessage(translate.current, body?.code, body?.message,
                    'The AI Agent request could not be cancelled.'));
            } else {
                // Snapshots and list reads already in flight predate the cancel.
                queueReadOrder.current += 1;
                const clientMessageId = visibleWork.current.requestQueue?.items
                    .find(item => item.requestId === requestId)?.clientMessageId;
                setRequestQueue(current => current && { ...current,
                    items: current.items.filter(item => item.requestId !== requestId) });
                queueStreamIds.current.delete(requestId);
                removeSentInputs(item => item.requestId === requestId || item.id === clientMessageId);
            }
        } catch {
            if (conversationId.current === saved.conversation) setError('The AI Agent request could not be cancelled.');
        }
        if (conversationId.current === saved.conversation) await loadRequestQueue(saved.conversation);
    }, [loadRequestQueue, removeSentInputs]);

    const selectSessionTarget = useCallback((targetId?: string) => {
        if (!targetSelectionEnabled || !connected || sessionTargetRequest.current) return false;
        setSessionTargetResolving(true);
        setError(null);
        sessionTargetRequest.current = sendMessage(
            SIGNALING_TYPE_CODE_SELECT_AI_AGENT_SESSION,
            targetId ? { session_target_id: targetId } : {},
            deskId,
        );
        return true;
    }, [connected, deskId, sendMessage, targetSelectionEnabled]);

    const requestDocumentPreviewPage = useCallback((previewId: string, page: number, deviceRef?: string) => {
        const sessionId = snapshotWatermark.current?.conversationId === conversationId.current
            ? snapshotWatermark.current.sessionId : undefined;
        const preview = documentPreviews.find(item => item.descriptor.preview_id === previewId && item.deviceRef === deviceRef);
        const device = deskId || preview?.deviceRef;
        if (!device || connected === false || !sessionId || !preview || preview.loading
            || !Number.isInteger(page) || page < 1 || page > preview.descriptor.page_count) return false;
        const requestId = sendMessage(
            SIGNALING_TYPE_CODE_REQUEST_DOCUMENT_PREVIEW_PAGE,
            { conversation_id: sessionId, conversation_target: deskId ? 'fixed_device' : 'selectable_devices', preview_id: previewId, page, spec_version: 1 },
            device,
        );
        documentPreviewPageRequests.current.set(requestId, { previewId, deviceRef, sessionId, page });
        setDocumentPreviews(current => current.map(item => item.descriptor.preview_id === previewId && item.deviceRef === deviceRef
            ? { ...item, loading: true, error: null } : item));
        return true;
    }, [connected, deskId, documentPreviews, sendMessage]);

    useEffect(() => {
        if (!targetSelectionEnabled) return;
        if (!connected) {
            sessionTargetRequest.current = null;
            setSessionTarget(null);
            setSessionTargets([]);
            setSessionTargetReady(false);
            setSessionTargetResolving(false);
            return;
        }
        selectSessionTarget();
    }, [connected, selectSessionTarget, targetSelectionEnabled]);

    const loadSnapshot = useCallback(async (
        expectedConversationId: string,
        showHydrating = false,
        reportFailure = false,
        requireApprovalState = false,
        externalSignal?: AbortSignal,
    ): Promise<'ready' | 'missing' | 'ignored' | 'failed'> => {
        // A workbench root accepts durable requests but has no chat turn of its own.
        if (queueOnly) return 'missing';
        if (externalSignal?.aborted) return 'ignored';
        const expectedEpoch = snapshotEpoch.current;
        const expectedRequestOrder = ++snapshotRequestOrder.current;
        const expectedQueueOrder = queueReadOrder.current;
        const held = snapshotSections.current;
        const sectionBase = held?.conversationId === expectedConversationId && held.epoch === expectedEpoch
            ? held.base : null;
        if (showHydrating) setHydrating(true);
        const failed = () => {
            if ((reportFailure || showHydrating) && snapshotEpoch.current === expectedEpoch
                && conversationId.current === expectedConversationId
                && expectedRequestOrder >= snapshotAcceptanceFloor.current
                && expectedRequestOrder >= (snapshotWatermark.current?.requestOrder ?? 0)) {
                setHistoryRestoreFailed(true);
            }
            return 'failed' as const;
        };
        const controller = new AbortController();
        let timedOut = false;
        const onExternalAbort = () => controller.abort();
        externalSignal?.addEventListener('abort', onExternalAbort, { once: true });
        const timeout = window.setTimeout(() => {
            timedOut = true;
            controller.abort();
        }, SNAPSHOT_TIMEOUT_MS);
        try {
            const response = await fetch(
                sessionQuery(deskId, expectedConversationId, sectionBase ? knownSectionsParam(sectionBase) : undefined, sessionModeRef.current),
            { credentials: 'include', cache: 'no-store', headers: { Accept: 'application/json' }, signal: controller.signal },
            );
            const body = response.ok ? await response.json() : null;
            if (
                externalSignal?.aborted
                || snapshotEpoch.current !== expectedEpoch
                || expectedRequestOrder < snapshotAcceptanceFloor.current
                || conversationId.current !== expectedConversationId
            ) return 'ignored';
            // Omitted sections come from the base held when this read was sent.
            const completed = body?.success === false ? null : completeSnapshot(body?.data, sectionBase);
            if (!Array.isArray(completed?.messages)) {
                if (sectionBase && body?.data != null && snapshotSections.current?.base === sectionBase) {
                    snapshotSections.current = null;
                }
                const missing = response.ok && body?.success === false
                    && body?.code === deskErrorCodeEnum.PERMISSION_ERROR && body.data == null;
                // Keep visible history in place if it disappears on another client.
                // The owner can retry or explicitly start a new conversation.
                if (missing && deskId && snapshotWatermark.current?.conversationId === expectedConversationId
                    && expectedRequestOrder >= snapshotWatermark.current.requestOrder) {
                    setHistoryRestoreFailed(true);
                    return 'failed';
                }
                return missing && !reportFailure ? 'missing' : failed();
            }
            let snapshot = completed as unknown as PersistedSnapshot;
            if (
                typeof snapshot.sessionId !== 'string'
                || snapshot.sessionId.length === 0
                || (snapshot.sessionGeneration !== undefined
                    && (!Number.isSafeInteger(snapshot.sessionGeneration) || snapshot.sessionGeneration < 1))
                || (snapshot.safetyRetractionRevision !== undefined
                    && (!Number.isSafeInteger(snapshot.safetyRetractionRevision) || snapshot.safetyRetractionRevision < 0))
                || !Number.isSafeInteger(snapshot.seq)
                || snapshot.seq < 0
                || !Number.isSafeInteger(snapshot.controlRevision) || snapshot.controlRevision < 1
                || typeof snapshot.mainStopped !== 'boolean'
                || !snapshot.subagents || !Array.isArray(snapshot.subagents.subagents)
                || snapshot.subagents.subagent_id != null || snapshot.subagents.parent_session_id != null
                || (requireApprovalState && typeof snapshot.approvalModelReadiness?.available !== 'boolean')
            ) return failed();
            const nextGeneration = snapshot.sessionGeneration ?? 1;
            const nextPendingSafetyReview = Boolean(snapshot.pendingSafetyReview);
            const nextPendingSafetyMessageIds = Array.isArray(snapshot.pendingSafetyMessageIds)
                ? snapshot.pendingSafetyMessageIds
                : [];
            const nextRetractionRev = snapshot.safetyRetractionRevision ?? 0;
            const watermark = snapshotWatermark.current;
            const sameConversationWatermark = watermark && watermark.conversationId === expectedConversationId ? watermark : null;
            if (sameConversationWatermark && nextGeneration < sameConversationWatermark.sessionGeneration) {
                return 'ignored';
            }
            const generationAdvanced = Boolean(
                sameConversationWatermark && nextGeneration > sameConversationWatermark.sessionGeneration,
            );
            if (!generationAdvanced && watermark) {
                if (
                    watermark.conversationId !== expectedConversationId
                    || (
                        watermark.sessionId === snapshot.sessionId
                        && (
                            nextRetractionRev < (watermark.safetyRetractionRevision ?? 0)
                            || snapshot.seq < watermark.seq
                            || (snapshot.seq === watermark.seq && expectedRequestOrder <= watermark.requestOrder)
                        )
                    )
                    || (
                        watermark.sessionId !== snapshot.sessionId
                        && expectedRequestOrder <= watermark.requestOrder
                    )
                ) return 'ignored';
                if (watermark.sessionId === snapshot.sessionId
                    && (snapshot.inputRevision ?? 0) < Math.max(0, ...appliedSteers.current.values(), stream.current?.revision ?? 0)) {
                    return 'ignored';
                }
            }
            const retractionAdvanced = !generationAdvanced
                && sameConversationWatermark?.sessionId === snapshot.sessionId
                && nextRetractionRev > (sameConversationWatermark.safetyRetractionRevision ?? 0);
            if (generationAdvanced) {
                resetSteering();
                activeRequest.current = null;
                activeRequestAck.current = null;
                snapshotActiveRequest.current = null;
                answeredTurnRef.current = null;
                resetDraftStream();
                setDraft(null);
                snapshotSections.current = null;
                appliedSnapshot.current = null;
                projectionCache.current = null;
                historyWindow.current = null;
                olderRequest.current = null;
                setLoadingOlderMessages(false);
                safetyRetractionWatermarkRef.current += 1;
                observedPendingSafetyIdsRef.current.clear();
                setPendingSafetyReview(false);
                suppressedTerminalErrorRef.current = null;
                lastSeq.current = -1;
                queueReadOrder.current += 1;
                snapshotAcceptanceFloor.current = expectedRequestOrder;
                removeSentInputs(item => item.conversation === expectedConversationId);
            } else if (watermark && watermark.sessionId !== snapshot.sessionId) {
                resetSteering();
                safetyRetractionWatermarkRef.current += 1;
                observedPendingSafetyIdsRef.current.clear();
            } else if (retractionAdvanced) {
                safetyRetractionWatermarkRef.current += 1;
                olderRequest.current = null;
                setLoadingOlderMessages(false);
            }
            const pending = pendingDelivery.current;
            if (pending?.conversation === expectedConversationId && pending.payload.intent.kind !== 'steer'
                && snapshot.messages.some(message => message.id === pending.id && message.role === 'user')) {
                if (pending.payload.intent.kind !== 'start_goal' && snapshot.requestId !== pending.requestId
                    && activeRequest.current === pending.requestId) {
                    activeRequest.current = null;
                    activeRequestAck.current = null;
                }
                acknowledgeDelivery();
            }
            // Unchanged content keeps the objects already applied, so it does
            // not re-render what shows it.
            const current = snapshotSections.current?.conversationId === expectedConversationId
                && snapshotSections.current.epoch === expectedEpoch ? snapshotSections.current.base : null;
            snapshot = reuseUnchangedCore(reuseUnchangedSections(completed!, current), appliedSnapshot.current) as unknown as PersistedSnapshot;
            if (watermark && (watermark.sessionId !== snapshot.sessionId || watermark.sessionGeneration !== (snapshot.sessionGeneration ?? 1))) {
                withdrawn.current.clear();
                setPreview(null);
            }
            setInteractiveId(!snapshot.active && !nextPendingSafetyMessageIds.includes(snapshot.interactiveMessageId ?? '')
                ? snapshot.interactiveMessageId ?? null : null);
            appliedSnapshot.current = snapshot as unknown as Record<string, unknown>;
            if (typeof snapshot.temporaryConversation === 'boolean') {
                temporaryConversationRef.current = snapshot.temporaryConversation;
                setTemporaryConversation(snapshot.temporaryConversation);
            }
            const settledRequestIds = new Set(!generationAdvanced && watermark?.sessionId === snapshot.sessionId ? watermark.settledRequestIds : []);
            const members = snapshot.steeringMembers ?? [];
            const head = members[0];
            if (head) rememberQueueStream(head.mainRequestId);
            for (const member of members) {
                appliedSteers.current.set(member.mainRequestId, member.inputRevision);
                if (member !== head) joinedRequests.current.add(member.mainRequestId);
            }
            if (members.length) patchSentInput(item => members.some(member => member.clientMessageId === item.id), item => ({
                busy: false, inputRevision: members.find(member => member.clientMessageId === item.id)?.inputRevision,
            }));
            setSteerTarget(snapshot.steerTarget ?? null);
            const inputHandled = !snapshot.active && (snapshot.latestInputSeq ?? 0) > 0
                && snapshot.handledInputSeq === snapshot.latestInputSeq;
            const waitingForClaim = !!head && !inputHandled && !snapshot.mainStopped && !snapshot.terminalError
                && (!snapshot.active || (snapshot.requestId !== head.mainRequestId
                    && (stream.current?.revision ?? 0) < head.inputRevision));
            // Allow baseline suppression to span sending -> queued -> activated
            // awaiting claim (even after `inputRevision` advances on activation),
            // exiting immediately on unconfirmed, failed/cancelled, claim, handled
            // watermark advance, or a newer request's terminal error.
            let pendingNewFollowup = false;
            const baseline = suppressedTerminalErrorRef.current;
            if (baseline) {
                const handledSeq = snapshot.handledInputSeq ?? 0;
                const receipt = expectedQueueOrder === queueReadOrder.current && Array.isArray(snapshot.mainRequests)
                    ? snapshot.mainRequests.find(item => item.clientMessageId === baseline.clientMessageId)
                    : undefined;
                const receiptTerminal = receipt?.state === 'failed'
                    || receipt?.state === 'cancelled'
                    || receipt?.state === 'superseded';
                const receiptWaiting = receipt?.state === 'queued' || receipt?.state === 'activated';
                const sendingBaseline = pendingDelivery.current?.id === baseline.clientMessageId
                    && deliveryStateRef.current === 'sending';
                const sameErrorOwner = !snapshot.terminalError
                    || (snapshot.requestId ?? null) === baseline.baselineRequestId;
                const shouldClear = baseline.conversationId !== expectedConversationId
                    || deliveryStateRef.current === 'unconfirmed'
                    || Boolean(snapshot.active)
                    || handledSeq > baseline.baselineHandledInputSeq
                    || receiptTerminal
                    || !sameErrorOwner;
                if (shouldClear) {
                    suppressedTerminalErrorRef.current = null;
                } else if (sendingBaseline || receiptWaiting || baseline.acknowledged) {
                    pendingNewFollowup = true;
                }
            }
            setSteerWaiting(waitingForClaim);
            if (head) {
                const previous = activeRequest.current ?? snapshotActiveRequest.current;
                if (previous && previous !== head.mainRequestId && (stream.current?.revision ?? 0) < head.inputRevision) {
                    settledRequestIds.add(previous);
                }
                if (waitingForClaim && snapshot.requestId && snapshot.requestId !== head.mainRequestId) {
                    settledRequestIds.add(snapshot.requestId);
                }
            }
            if (!snapshot.active && snapshot.requestId && snapshot.requestId !== head?.mainRequestId) {
                settledRequestIds.add(snapshot.requestId);
            }
            if (snapshot.active && snapshot.requestId && !waitingForClaim) settledRequestIds.delete(snapshot.requestId);
            // A continuation keeps the input revision and uses a new stream ID.
            if (typeof snapshot.inputRevision === 'number' && Array.isArray(snapshot.mainRequests)) {
                for (const item of snapshot.mainRequests) {
                    if (item.state === 'activated' && typeof item.inputRevision === 'number'
                        && item.inputRevision <= snapshot.inputRevision
                        && (inputHandled || (!item.steerTarget && !appliedSteers.current.has(item.requestId)
                            && snapshot.active && snapshot.requestId && snapshot.requestId !== item.requestId))) {
                        settledRequestIds.add(item.requestId);
                    }
                }
            }
            snapshotWatermark.current = {
                conversationId: expectedConversationId,
                sessionId: snapshot.sessionId,
                sessionGeneration: nextGeneration,
                seq: snapshot.seq,
                requestOrder: expectedRequestOrder,
                inputRevision: snapshot.inputRevision,
                controlRevision: snapshot.controlRevision,
                settledRequestIds,
                pendingSafetyReview: nextPendingSafetyReview,
                pendingSafetyMessageIds: nextPendingSafetyMessageIds,
                safetyRetractionRevision: nextRetractionRev,
            };
            setPendingSafetyReview(nextPendingSafetyReview);
            if (sessionModeRef.current !== 'saved_session'
                && (generationAdvanced || expectedQueueOrder === queueReadOrder.current)
                && Array.isArray(snapshot.mainRequests)) {
                queueReadOrder.current += 1;
                observeQueue(expectedConversationId, { sessionId: snapshot.sessionId, items: snapshot.mainRequests }, expectedRequestOrder);
            }
            setHistoryRestoreFailed(false);
            setStopConfirmation(current => current && (current.session !== snapshot.sessionId
                || current.inputRevision !== snapshot.inputRevision || current.controlRevision !== snapshot.controlRevision)
                ? null : current);
            const answered = answeredTurnRef.current;
            const snapshotIsDifferentRequest = Boolean(
                answered?.requestId && snapshot.requestId && snapshot.requestId !== answered.requestId,
            );
            const latestMessageTurnId = [...snapshot.messages].reverse().find(message => message.turnId)?.turnId ?? null;
            const answeredTurnLocked = Boolean(
                snapshot.active && !waitingForClaim && !snapshotIsDifferentRequest && answered && (
                    (answered.requestId && snapshot.requestId && snapshot.requestId === answered.requestId)
                    || (answered.turnId && answered.turnId === latestMessageTurnId && snapshot.messages.some(
                        message => message.role === 'assistant' && message.finalAnswer === true && message.turnId === answered.turnId,
                    ))
                ),
            );
            if (!snapshot.active || snapshotIsDifferentRequest) {
                answeredTurnRef.current = null;
            }
            snapshotActiveRequest.current = snapshot.active && !waitingForClaim && !answeredTurnLocked
                ? snapshot.requestId ?? null
                : null;
            const local = activeRequest.current;
            if (local && snapshot.active && snapshot.requestId === local) acknowledgeActiveRequest(local);
            const ack = activeRequestAck.current;
            if (local && (settledRequestIds.has(local) || (ack?.requestId === local
                && expectedRequestOrder > ack.order && (!snapshot.active || snapshot.requestId !== local)))) {
                // A snapshot newer than the acknowledgement shows the local
                // request is over (its terminal event was lost). Stop targeting
                // it: the server's active request, if any, is the current one.
                activeRequest.current = null;
                activeRequestAck.current = null;
                resetDraftStream();
                if (stoppingRequest.current === local) clearStopping();
            }
            if (!snapshot.active) {
                if (!stopPending.current) clearStopping();
            }
            setContextUsage(snapshot.contextUsage ?? null);
            const notices = [...new Map((snapshot.contextNotices ?? []).map(notice => [notice.id, notice])).values()];
            setContextNotices(currentNotices => sameOrNext(currentNotices, notices));
            // Everything the message and tool projection reads.
            const projectionInputs = [snapshot.messages, snapshot.actionPermissionReasons, snapshot.permissionRequests,
                snapshot.skillProposals, snapshot.fileScope, snapshot.decisionPause];
            const cached = projectionCache.current;
            const reusedProjection = cached !== null
                && cached.inputs.every((input, index) => input === projectionInputs[index]);
            const projected = projectPersistedSnapshot(reusedProjection ? { ...snapshot, messages: [] } : snapshot);
            if (reusedProjection) {
                projected.messages = cached.output.messages;
                projected.tools = cached.output.tools;
                projected.draft = cached.output.draft;
            } else {
                projectionCache.current = {
                    inputs: projectionInputs,
                    output: { messages: projected.messages, tools: projected.tools, draft: projected.draft },
                };
            }
            const previous = historyWindow.current;
            const expanded = !retractionAdvanced
                && previous?.conversationId === expectedConversationId
                && previous.sessionId === snapshot.sessionId
                && previous.expanded;
            const windowTools = expanded
                ? (reusedProjection ? previous.tools : projected.tools.reduce((items, tool) => upsertTool(items, tool), previous.tools))
                : projected.tools;
            const windowMessages = expanded
                ? (reusedProjection ? previous.messages : mergeHistory(previous.messages, projected.messages, windowTools))
                : projected.messages;
            const page = expanded ? previous.page : {
                hasMore: Boolean(snapshot.messagePage?.hasMore),
                nextBeforeMessageId: snapshot.messagePage?.nextBeforeMessageId ?? null,
            };
            historyWindow.current = {
                conversationId: expectedConversationId, sessionId: snapshot.sessionId,
                sessionGeneration: nextGeneration,
                expanded: Boolean(expanded), messages: windowMessages, tools: windowTools, page,
            };
            const nextPendingSafetyIds = new Set(nextPendingSafetyMessageIds);
            const disappearedIds: string[] = [];
            for (const id of observedPendingSafetyIdsRef.current) {
                if (!nextPendingSafetyIds.has(id)) disappearedIds.push(id);
            }
            observedPendingSafetyIdsRef.current = nextPendingSafetyIds;
            if (expanded && disappearedIds.length > 0) {
                const tailIds = new Set(projected.messages.map(message => message.id));
                const staleExpandedIds = disappearedIds.filter(id =>
                    !tailIds.has(id) && windowMessages.some(message => message.id === id));
                if (staleExpandedIds.length > 0) {
                    const expectedRetractionWatermark = safetyRetractionWatermarkRef.current;
                    const expectedSessionId = snapshot.sessionId;
                    const expectedMinSeq = snapshot.seq;
                    const expectedSafetyRev = nextRetractionRev;
                    const fallbackToTail = () => {
                        if (
                            snapshotEpoch.current !== expectedEpoch
                            || conversationId.current !== expectedConversationId
                            || safetyRetractionWatermarkRef.current !== expectedRetractionWatermark
                        ) return;
                        safetyRetractionWatermarkRef.current += 1;
                        olderRequest.current = null;
                        setLoadingOlderMessages(false);
                        snapshotSections.current = null;
                        appliedSnapshot.current = null;
                        projectionCache.current = null;
                        if (historyWindow.current) {
                            historyWindow.current = { ...historyWindow.current, expanded: false };
                        }
                        snapshotAcceptanceFloor.current = snapshotRequestOrder.current + 1;
                        refreshTimelineRef.current(true);
                    };
                    for (const id of staleExpandedIds) {
                        void (async () => {
                            try {
                                const response = await fetch(
                                    `${sessionQuery(deskId, expectedConversationId, undefined, sessionModeRef.current)}&message_around=${encodeURIComponent(id)}&message_limit=100`,
                                    {
                                        credentials: 'include',
                                        cache: 'no-store',
                                        headers: { Accept: 'application/json' },
                                        signal: AbortSignal.timeout(SNAPSHOT_TIMEOUT_MS),
                                    },
                                );
                                const body = response.ok ? await response.json() : null;
                                const around = body?.success === false
                                    ? null
                                    : requireCompleteSnapshot(body?.data as PersistedSnapshot | undefined);
                                const currentWatermark = snapshotWatermark.current;
                                if (
                                    snapshotEpoch.current !== expectedEpoch
                                    || conversationId.current !== expectedConversationId
                                    || safetyRetractionWatermarkRef.current !== expectedRetractionWatermark
                                    || !currentWatermark
                                    || currentWatermark.conversationId !== expectedConversationId
                                    || currentWatermark.sessionId !== expectedSessionId
                                    || currentWatermark.sessionGeneration !== nextGeneration
                                ) return;
                                if (
                                    !around
                                    || around.sessionId !== expectedSessionId
                                    || (around.sessionGeneration ?? 1) !== nextGeneration
                                    || !Number.isSafeInteger(around.seq) || around.seq < expectedMinSeq
                                    || (around.safetyRetractionRevision !== undefined
                                        && (!Number.isSafeInteger(around.safetyRetractionRevision) || around.safetyRetractionRevision < 0))
                                    || (around.safetyRetractionRevision ?? 0) < (currentWatermark.safetyRetractionRevision ?? 0)
                                    || (around.safetyRetractionRevision ?? 0) > expectedSafetyRev
                                    || !Array.isArray(around.messages)
                                ) {
                                    fallbackToTail();
                                    return;
                                }
                                const updated = around.messages.find(message => message.id === id);
                                if (!updated) {
                                    fallbackToTail();
                                    return;
                                }
                                const patchMessage = (items: AiAgentMessage[]) => {
                                    let changed = false;
                                    const next = items.map(item => {
                                        if (item.id !== id) return item;
                                        changed = true;
                                        return {
                                            ...item,
                                            text: updated.text,
                                            reasoning: item.role === 'assistant' ? (updated.reasoning ?? null) : item.reasoning,
                                            citations: updated.citations,
                                            citationsIncomplete: updated.citationsIncomplete,
                                        };
                                    });
                                    return changed ? next : items;
                                };
                                if (
                                    historyWindow.current
                                    && historyWindow.current.conversationId === expectedConversationId
                                    && historyWindow.current.sessionId === expectedSessionId
                                    && historyWindow.current.sessionGeneration === nextGeneration
                                ) {
                                    const nextWindowMessages = patchMessage(historyWindow.current.messages);
                                    if (nextWindowMessages !== historyWindow.current.messages) {
                                        historyWindow.current = { ...historyWindow.current, messages: nextWindowMessages };
                                    }
                                }
                                setMessages(patchMessage);
                            } catch {
                                fallbackToTail();
                            }
                        })();
                    }
                }
            }

            setAttachments(projected.attachments);
            setFileScope(snapshot.fileScope ?? { revision: 0, directories: [] });
            setDeviceAliases(snapshot.deviceAliases ?? EMPTY_DEVICE_ALIASES);
            setTaskStatusProjection(projected.taskStatusProjection);
            setGoal(snapshot.goal ?? null);
            setPendingGoalOpenRequest(snapshot.pendingGoalOpenRequest ?? null);
            setApprovalDelegation(snapshot.approvalDelegation ?? null);
            setApprovalModelReadiness(snapshot.approvalModelReadiness ?? null);
            setSkillProposals(snapshot.skillProposals ?? []);
            setDecisionPause(snapshot.decisionPause ?? null);
            if (typeof snapshot.approvalModelReadiness?.available === 'boolean') setApprovalInitializationFailed(false);
            setPermissionRequests(projected.permissionRequests);
            setBackgroundTasks(projected.backgroundTasks);
            setCommandTasks(snapshot.commandTasks ?? []);
            setSubagents(snapshot.subagents);
            setMainStopped(snapshot.mainStopped);
            setCapabilityGrants(projected.capabilityGrants);
            setPendingInputCount(projected.pendingInputCount);
            setMessagePage(page);
            setVisualEvidence((current) => {
                const merged = (snapshot.visualEvidence ?? []).reduce(
                    (items, next) => upsertVisualEvidence(items, next),
                    [] as AiAgentVisualEvidence[],
                ).map((next) => {
                    if (generationAdvanced) return next;
                    const live = current.find((item) => item.evidence_id === next.evidence_id);
                    return live?.preview_data_url && !next.preview_data_url
                        ? { ...next, status: live.status, preview_data_url: live.preview_data_url }
                        : next;
                });
                return !generationAdvanced && sameEvidence(current, merged) ? current : merged;
            });
            // The stream can preview text, but only the snapshot orders
            // committed reasoning, tool calls, and results.
            setMessages(windowMessages);
            removeSentInputs(item => item.conversation === expectedConversationId
                && windowMessages.some(message => message.id === item.id));
            setTools(current => {
                if (previous?.sessionId !== snapshot.sessionId || previous.conversationId !== expectedConversationId) return windowTools;
                const live = new Map(current.map(tool => [tool.callId, tool]));
                return windowTools.map(tool => {
                    const earlier = live.get(tool.callId);
                    return earlier ? mergeTool(earlier, tool) : tool;
                });
            });
            setDraft(waitingForClaim ? null : projected.draft);
            if (activeRequest.current) {
                const snapshotAdvanced = !watermark
                    || snapshot.sessionId !== watermark.sessionId
                    || snapshot.seq > watermark.seq
                    || !reusedProjection;
                const previousIds = new Set(previous?.messages.map(message => message.id));
                const committedAssistant = projected.messages.filter(message => message.role === 'assistant'
                    && !previousIds.has(message.id));
                const currentDraft = draftStateRef.current;
                const matchesCommitted = () => {
                    if (previewRef.current) return projected.messages.some(m => m.id === previewRef.current?.id);
                    if (committedAssistant.length === 0) return false;
                    const partialTrimmed = partialRef.current.trim();
                    if (partialTrimmed) {
                        return committedAssistant.some(message => message.text.trim() === partialTrimmed);
                    }
                    const reasoningTrimmed = reasoningPartialRef.current.trim();
                    if (reasoningTrimmed) {
                        return committedAssistant.some(message => (message.reasoning ?? '').trim() === reasoningTrimmed);
                    }
                    return false;
                };
                if (currentDraft.kind === 'resyncing') {
                    if (snapshotAdvanced) clearDraft();
                } else if (currentDraft.kind === 'awaiting_snapshot') {
                    if (!previewRef.current && expectedRequestOrder > currentDraft.commitOrder && snapshotAdvanced) {
                        clearDraft();
                    } else if (matchesCommitted()) {
                        clearDraft();
                    }
                } else if (currentDraft.kind === 'streaming' && matchesCommitted()) {
                    clearDraft();
                }
            }
            setRemoteActive(Boolean((snapshot.active && !answeredTurnLocked) || activeRequest.current || waitingForClaim));
            if (!activeRequest.current) {
                resetDraftStream();
                const last = projected.messages.at(-1);
                const toolCallTailHasFinalAnswer = (() => {
                    if (last?.role !== 'tool_call') return false;
                    if (last.turnId) {
                        const sameTurnAssistants = projected.messages.filter(
                            message => message.role === 'assistant' && message.turnId === last.turnId,
                        );
                        return sameTurnAssistants.at(-1)?.finalAnswer === true;
                    }
                    const lastUserIndex = projected.messages.reduce(
                        (found, message, index) => (message.role === 'user' ? index : found),
                        -1,
                    );
                    const sameTurnAssistants = projected.messages
                        .slice(lastUserIndex + 1)
                        .filter(message => message.role === 'assistant');
                    return sameTurnAssistants.at(-1)?.finalAnswer === true;
                })();
                if (deliveryFailure.current) {
                    setStatus('error');
                    setError(deliveryFailure.current);
                } else if (answeredTurnLocked) {
                    setStatus('done');
                    setError(null);
                } else if (snapshot.mainStopped) {
                    setStatus('cancelled');
                    setError(null);
                } else if (snapshot.decisionPause) {
                    // The turn ended on a request; a decided one waits for the server to resume.
                    setStatus(projected.decisionResuming ? 'resuming' : 'decision_required');
                    setError(null);
                } else if (snapshot.goal && !['completed', 'failed', 'cancelled'].includes(snapshot.goal.state)) {
                    setStatus(snapshot.goal.state === 'waiting_approval' ? 'permission_required' : 'done');
                    setError(null);
                } else if (projected.permissionRequests.some((request) => request.state === 'pending')
                    || snapshot.fileScope?.directories.some(directory => directory.state === 'pending')) {
                    setStatus('permission_required');
                    const failure = decisionFailure.current;
                    const failedStillPending = failure && projected.permissionRequests.some((request) =>
                        request.requestId === failure.requestId && request.state === 'pending');
                    if (!failedStillPending) decisionFailure.current = null;
                    setError(failedStillPending ? failure.message : null);
                } else if (snapshot.active || waitingForClaim) {
                    setStatus('modeling');
                    setError(null);
                } else if (pendingNewFollowup) {
                    setStatus('starting');
                    setError(null);
                } else if (snapshot.terminalError) {
                    setStatus('error');
                    setError(agentErrorMessage(translate.current, snapshot.terminalError.error_code,
                        snapshot.terminalError.message, 'The AI Agent turn could not complete.'));
                } else if (projected.permissionRequests.some((request) =>
                    request.inputRevision === snapshot.inputRevision
                    && ['approved', 'partially_approved', 'denied'].includes(request.state),
                )) {
                    setStatus('done');
                    setError(null);
                } else if (last?.role === 'assistant' || last?.role === 'tool_result' || toolCallTailHasFinalAnswer) {
                    setStatus('done');
                    setError(null);
                } else if (last?.role === 'user') {
                    setStatus('error');
                    // A snapshot has no terminal error payload; keep the more
                    // specific failure already received for this turn.
                    setError((current) => current ?? 'The AI Agent turn ended before producing an answer.');
                } else {
                    setStatus('idle');
                    setError(null);
                }
            }
            const base = sectionBaseOf(snapshot as unknown as Record<string, unknown>);
            snapshotSections.current = base
                ? { conversationId: expectedConversationId, epoch: expectedEpoch, base }
                : null;
            return 'ready';
        } catch {
            if (externalSignal?.aborted && !timedOut) return 'ignored';
            // A transient poll failure must not erase the last durable view.
            return failed();
        } finally {
            window.clearTimeout(timeout);
            externalSignal?.removeEventListener('abort', onExternalAbort);
            if (
                showHydrating
                && snapshotEpoch.current === expectedEpoch
                && conversationId.current === expectedConversationId
            ) {
                setHydrating(false);
            }
        }
    }, [acknowledgeDelivery, clearDraft, deskId, observeQueue, patchSentInput, queueOnly, rememberQueueStream, removeSentInputs, resetDraftStream, resetSteering]);

    const timelineRead = useRef<{ conversation: string; epoch: number; invalidated: boolean; abortCurrent: (() => void) | null } | null>(null);
    const refreshTimeline = useCallback((invalidated = false) => {
        const conversation = conversationId.current;
        if (!conversation) return;
        const epoch = snapshotEpoch.current;
        const current = timelineRead.current;
        if (current?.conversation === conversation && current.epoch === epoch) {
            current.invalidated ||= invalidated;
            if (invalidated) {
                current.abortCurrent?.();
                current.abortCurrent = null;
            }
            return;
        }
        const read = { conversation, epoch, invalidated: false, abortCurrent: null as (() => void) | null };
        timelineRead.current = read;
        void (async () => {
            try {
                do {
                    read.invalidated = false;
                    const controller = new AbortController();
                    read.abortCurrent = () => controller.abort();
                    const outcome = await loadSnapshot(conversation, false, false, false, controller.signal);
                    read.abortCurrent = null;
                    if (timelineRead.current !== read || conversationId.current !== conversation
                        || snapshotEpoch.current !== epoch) return;
                    if (sessionModeRef.current !== 'saved_session' && !read.invalidated && (outcome === 'missing' || !snapshotWatermark.current)) {
                        await loadRequestQueue(conversation);
                    }
                } while (read.invalidated && timelineRead.current === read
                    && conversationId.current === conversation && snapshotEpoch.current === epoch);
            } finally {
                read.abortCurrent = null;
                if (timelineRead.current === read) timelineRead.current = null;
            }
        })();
    }, [loadRequestQueue, loadSnapshot]);
    refreshTimelineRef.current = refreshTimeline;

    const settlePromotion = useCallback((conversation: string, identity: PendingInputIdentity, failed: boolean) => {
        const { requestId, clientMessageId, intent } = identity;
        if (!requestId || intent.kind !== 'steer' || conversationId.current !== conversation) return;
        promotionLocks.current.delete(requestId);
        storeInputIdentity(conversationStorageScope, conversation, clientMessageId);
        setPromotions(current => {
            const next = { ...current };
            if (failed) next[requestId] = { expected: intent.expected, state: 'failed' };
            else delete next[requestId];
            return next;
        });
    }, [conversationStorageScope]);

    const restoreInputs = useCallback(() => {
        const conversation = conversationId.current;
        if (!conversation) return;
        for (const identity of readInputIdentities(conversationStorageScope, conversation)) {
            const { intent, requestId, clientMessageId } = identity;
            if (requestId && intent.kind === 'steer') {
                promotionLocks.current.set(requestId, identity);
                setPromotions(current => ({ ...current, [requestId]: { expected: intent.expected, state: 'checking' } }));
            } else {
                restoredInputs.current.set(clientMessageId, identity);
                setRecoveringInput(true);
            }
        }
    }, [conversationStorageScope]);

    const releaseInput = useCallback((conversation: string, id: string) => {
        const pending = pendingDelivery.current;
        if (pending?.id === id) {
            clearDeliveryRetry();
            pendingDelivery.current = null;
            setDeliveryState(null);
            removeSentInputs(item => item.id === id);
            if (activeRequest.current === pending.requestId) {
                activeRequest.current = null;
                activeRequestAck.current = null;
                if (!snapshotActiveRequest.current) setRemoteActive(false);
            }
            if (!activeRequest.current && !snapshotActiveRequest.current) {
                setStatus(current => current === 'starting' ? 'idle' : current);
            }
        }
        restoredInputs.current.delete(id);
        storeInputIdentity(conversationStorageScope, conversation, id);
        setRecoveringInput(restoredInputs.current.size > 0);
    }, [clearDeliveryRetry, conversationStorageScope, removeSentInputs, setDeliveryState]);

    const checkingInputs = deliveryState === 'unconfirmed' || recoveringInput
        || Object.values(promotions).some(value => value.state === 'checking');
    useEffect(() => {
        const conversation = conversationId.current;
        if (!conversation || !checkingInputs) return;
        const controller = new AbortController();
        lookupController.current = controller;
        const { signal } = controller;
        let timer: number | undefined;
        let attempts = 0;
        const pending = deliveryState === 'unconfirmed' ? pendingDelivery.current : null;
        const current = () => !signal.aborted && conversationId.current === conversation;
        const check = async () => {
            if (!current()) return;
            const entries = [...restoredInputs.current.values()];
            for (const [id, identity] of promotionLocks.current) {
                if (promotions[id]?.state === 'checking') entries.push(identity);
            }
            if (pending && pendingDelivery.current === pending && pending.payload.intent.kind !== 'start_goal') {
                entries.push({ clientMessageId: pending.id, intent: pending.payload.intent,
                    session: snapshotWatermark.current?.sessionId });
            }
            let retry = false;
            let missing = false;
            // Goals are native turns. Only their snapshot carries the user message.
            if (pending?.payload.intent.kind === 'start_goal' && pendingDelivery.current === pending) {
                const result = await loadSnapshot(conversation, false, false, false, signal);
                if (!current()) return;
                if (pendingDelivery.current === pending) {
                    if (result === 'ready' || result === 'missing') {
                        releaseInput(conversation, pending.id);
                        missing = true;
                    } else retry = true;
                }
            }
            await Promise.all(entries.map(async identity => {
                const { clientMessageId, requestId, intent } = identity;
                const receipt = await lookupInput(identity, conversation, deskId, signal);
                if (!current()) return;
                const live = pending?.id === clientMessageId && pendingDelivery.current === pending;
                if (requestId ? promotionLocks.current.get(requestId) !== identity
                    : !live && restoredInputs.current.get(clientMessageId) !== identity) return;
                if (receipt === undefined || (identity.session && snapshotWatermark.current
                    && identity.session !== snapshotWatermark.current.sessionId)) {
                    retry = true;
                    return;
                }
                const matched = receipt && (intent.kind !== 'steer' || sameSteerTarget(receipt.steerTarget, intent.expected));
                if (requestId) {
                    settlePromotion(conversation, identity, !matched);
                } else if (!matched) {
                    releaseInput(conversation, clientMessageId);
                    missing = true;
                } else if (live) {
                    acknowledgeDelivery();
                } else {
                    acknowledgeRestoredInput(conversation, clientMessageId);
                }
                if (matched && receipt.steerTarget && receipt.inputRevision != null) {
                    applySteer(conversation, receipt.requestId, clientMessageId, receipt.inputRevision, receipt.steeringHeadId);
                }
                if (receipt) refreshTimeline(true);
            }));
            if (!current()) return;
            if (missing) toastRef.current({ title: translate.current('pages.aiAgent.inputNotFound') });
            if (retry) {
                setRetryingLookup(true);
                const delay = DELIVERY_RETRY_DELAYS_MS[Math.min(attempts++, DELIVERY_RETRY_DELAYS_MS.length - 1)];
                timer = window.setTimeout(check, delay);
            }
        };
        setRetryingLookup(false);
        void check();
        return () => {
            controller.abort();
            window.clearTimeout(timer);
        };
    }, [checkingInputs, connected, deliveryState, recoveringInput, promotions, deskId, acknowledgeDelivery,
        acknowledgeRestoredInput, applySteer, loadSnapshot, refreshTimeline, releaseInput, settlePromotion]);

    const stopCheckingInputs = useCallback(() => {
        const conversation = conversationId.current;
        if (!conversation) return;
        lookupController.current?.abort();
        const pending = pendingDelivery.current;
        if (pending && deliveryStateRef.current === 'unconfirmed') releaseInput(conversation, pending.id);
        for (const id of restoredInputs.current.keys()) releaseInput(conversation, id);
        for (const [requestId, identity] of promotionLocks.current) {
            if (promotions[requestId]?.state === 'checking') settlePromotion(conversation, identity, false);
        }
        toastRef.current({ title: translate.current('pages.aiAgent.checkCancelled') });
    }, [promotions, releaseInput, settlePromotion]);

    const steerQueuedRequest = useCallback(async (requestId: string, expected: SteerTarget) => {
        if (sessionModeRef.current === 'saved_session') return;
        const saved = queuedSession.current;
        const receipt = visibleWork.current.requestQueue?.items.find(item => item.requestId === requestId);
        if (!saved || conversationId.current !== saved.conversation || !receipt?.canSteer || receipt.state !== 'queued'
            || promotionLocks.current.has(requestId) || appliedSteers.current.has(requestId)
            || !sameSteerTarget(steerTarget, expected) || stopPending.current || connected === false) return;
        const { sessionId: session, conversation } = saved;
        const identity: PendingInputIdentity = { requestId, session, clientMessageId: receipt.clientMessageId,
            intent: { kind: 'steer', expected } };
        promotionLocks.current.set(requestId, identity);
        setPromotions(current => ({ ...current, [requestId]: { expected, state: 'sending' } }));
        if (!temporaryConversationRef.current) storeInputIdentity(conversationStorageScope, conversation, receipt.clientMessageId, identity);
        const current = () => conversationId.current === conversation && queuedSession.current?.sessionId === session
            && promotionLocks.current.get(requestId) === identity;
        try {
            const response = await fetch(REQUEST_QUEUE_PATH + '/steer', {
                method: 'POST', credentials: 'include',
                headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
                body: JSON.stringify({ session, requestId, expected } satisfies AiAgentMainRequestSteerBody),
                signal: AbortSignal.timeout(SNAPSHOT_TIMEOUT_MS),
            });
            const body = response.ok ? await response.json() : null;
            if (!current()) return;
            const result = body?.data;
            if (body?.success === false) {
                settlePromotion(conversation, identity, true);
            } else if (body?.success && result?.requestId === requestId && result.clientMessageId === receipt.clientMessageId
                && sameSteerTarget(result.steerTarget, expected) && result.inputRevision != null) {
                applySteer(conversation, requestId, receipt.clientMessageId, result.inputRevision, result.steeringHeadId);
                settlePromotion(conversation, identity, false);
            } else throw new Error('Unknown promotion outcome');
        } catch {
            if (!current()) return;
            setPromotions(current => ({ ...current, [requestId]: { expected, state: 'checking' } }));
        }
        if (conversationId.current === conversation) refreshTimeline(true);
    }, [applySteer, connected, conversationStorageScope, refreshTimeline, settlePromotion, steerTarget]);

    useEffect(() => {
        const retryAt = Math.min(...(requestQueue?.items.flatMap(item => item.steerRetryAtMs
            && !item.canSteer && item.steerRetryAtMs > Date.now() ? [item.steerRetryAtMs] : []) ?? []));
        if (!Number.isFinite(retryAt)) return;
        const timer = window.setTimeout(() => refreshTimeline(true), Math.max(1, retryAt - Date.now()));
        return () => window.clearTimeout(timer);
    }, [refreshTimeline, requestQueue]);

    const loadOlderMessages = useCallback(async (): Promise<boolean> => {
        const cursor = messagePageRef.current.nextBeforeMessageId;
        const expectedConversationId = conversationId.current;
        const watermark = snapshotWatermark.current;
        if (!messagePageRef.current.hasMore || !cursor || !expectedConversationId || !watermark || olderRequest.current) {
            return false;
        }
        const expectedEpoch = snapshotEpoch.current;
        const expectedRetractionWatermark = safetyRetractionWatermarkRef.current;
        const expectedSafetyRev = watermark.safetyRetractionRevision ?? 0;
        const request = {};
        olderRequest.current = request;
        setLoadingOlderMessages(true);
        try {
            const response = await fetch(
                sessionQuery(deskId, expectedConversationId, undefined, sessionModeRef.current)
                + `&message_before=${encodeURIComponent(cursor)}&message_limit=100`,
                { credentials: 'include', headers: { Accept: 'application/json' } },
            );
            const body = response.ok ? await response.json() : null;
            const snapshot = requireCompleteSnapshot(body?.data as PersistedSnapshot | undefined);
            if (
                !snapshot
                || snapshotEpoch.current !== expectedEpoch
                || safetyRetractionWatermarkRef.current !== expectedRetractionWatermark
                || olderRequest.current !== request
                || snapshotWatermark.current?.sessionId !== watermark.sessionId
                || snapshotWatermark.current?.sessionGeneration !== watermark.sessionGeneration
                || (snapshot.sessionGeneration ?? 1) !== watermark.sessionGeneration
                || conversationId.current !== expectedConversationId
                || snapshot.sessionId !== watermark.sessionId
                || !Number.isSafeInteger(snapshot.seq) || snapshot.seq < watermark.seq
                || (snapshot.safetyRetractionRevision !== undefined
                    && (!Number.isSafeInteger(snapshot.safetyRetractionRevision) || snapshot.safetyRetractionRevision < 0))
                || (snapshot.safetyRetractionRevision ?? 0) < (snapshotWatermark.current?.safetyRetractionRevision ?? 0)
                || !Array.isArray(snapshot.messages)
            ) return false;
            if ((snapshot.safetyRetractionRevision ?? 0) > expectedSafetyRev) {
                safetyRetractionWatermarkRef.current += 1;
                snapshotSections.current = null;
                appliedSnapshot.current = null;
                projectionCache.current = null;
                if (historyWindow.current) {
                    historyWindow.current = { ...historyWindow.current, expanded: false };
                }
                snapshotAcceptanceFloor.current = snapshotRequestOrder.current + 1;
                refreshTimeline(true);
                return false;
            }
            const projected = projectPersistedSnapshot(snapshot);
            const current = historyWindow.current;
            if (!current || current.conversationId !== expectedConversationId
                || current.sessionId !== snapshot.sessionId
                || current.sessionGeneration !== watermark.sessionGeneration) return false;
            const page = {
                hasMore: Boolean(snapshot.messagePage?.hasMore),
                nextBeforeMessageId: snapshot.messagePage?.nextBeforeMessageId ?? null,
            };
            const merged = current.tools.reduce((items, tool) => upsertTool(items, tool), projected.tools);
            historyWindow.current = {
                ...current, expanded: true, page,
                messages: mergeHistory(projected.messages, current.messages, merged),
                tools: merged,
            };
            setMessages((messages) => mergeHistory(projected.messages, messages, merged));
            setTools((tools) => tools.reduce((items, tool) => upsertTool(items, tool), projected.tools));
            setMessagePage(page);
            return true;
        } finally {
            if (olderRequest.current === request) {
                olderRequest.current = null;
                setLoadingOlderMessages(false);
            }
        }
    }, [deskId, refreshTimeline, setMessagePage]);

    /** Loads earlier pages until a message is present, within a small page budget. */
    const revealMessage = useCallback(async (id: string): Promise<boolean> => {
        const conversation = conversationId.current;
        for (let page = 0; ; page += 1) {
            if (historyWindow.current?.messages.some(message => matchesAgentMessage(message, id))) return true;
            if (page >= REVEAL_PAGE_LIMIT || conversationId.current !== conversation || !await loadOlderMessages()) return false;
        }
    }, [loadOlderMessages]);

    // A device's cached conversation may have been deleted from another view.
    // Its first queued input can also precede the snapshot, so check both before
    // enabling the composer. Never change the destination of a pending send.
    const restoreCachedDevice = useCallback(async (id: string) => {
        const epoch = snapshotEpoch.current;
        const current = () => snapshotEpoch.current === epoch && conversationId.current === id;
        const hadPendingInput = readInputIdentities(conversationStorageScope, id).length > 0;
        setHydrating(true);
        const outcome = await loadSnapshot(id);
        if (!current()) return;
        const queue = outcome === 'missing' ? await loadRequestQueue(id) : undefined;
        if (!current()) return;
        setHydrating(false);
        if (snapshotWatermark.current || outcome === 'ignored' || queue === null) return;
        if (!queue) {
            setHistoryRestoreFailed(true);
            return;
        }
        setHistoryRestoreFailed(false);
        if (hadPendingInput || queue.items.length || pendingDelivery.current || restoredInputs.current.size || promotionLocks.current.size
            || readInputIdentities(conversationStorageScope, id).length) return;
        conversationId.current = null;
        conversationKey.current = `new:${++conversationKeySeq.current}`;
        queuedSession.current = null;
        setRequestQueue(null);
        try {
            const key = storageKey(conversationStorageScope);
            if (localStorage.getItem(key) === id) localStorage.removeItem(key);
        } catch { /* The next send still creates a fresh conversation in this tab. */ }
    }, [conversationStorageScope, loadRequestQueue, loadSnapshot]);

    useEffect(() => {
        let stored: string | null = null;
        try {
            stored = initialConversationId
                ?? localStorage.getItem(storageKey(conversationStorageScope));
        } catch {
            stored = null;
        }
        snapshotEpoch.current += 1;
        snapshotWatermark.current = null;
        safetyRetractionWatermarkRef.current += 1;
        observedPendingSafetyIdsRef.current.clear();
        setPendingSafetyReview(false);
        queuedSession.current = null;
        queueStreamIds.current.clear();
        resetSteering();
        setRequestQueue(null);
        historyWindow.current = null;
        olderRequest.current = null;
        setContextCompressing(false);
        clearDeliveryRetry();
        pendingDelivery.current = null;
        deliveryFailure.current = null;
        suppressedTerminalErrorRef.current = null;
        setDeliveryState(null);
        setAcceptedInput(null);
        removeSentInputs(() => true);
        conversationId.current = stored;
        conversationKey.current = stored ?? `new:${++conversationKeySeq.current}`;
        sessionModeRef.current = 'conversation';
        setReadOnlySessionId(null);
        temporaryConversationRef.current = false;
        setTemporaryConversation(false);
        setMessages([]);
        setInteractiveId(null);
        withdrawn.current.clear();
        setTools([]);
        setDraft(null);
        resetDraftStream();
        setStatus('idle');
        setError(null);
        setHistoryRestoreFailed(false);
        setAttachments([]);
        setFileScope({ revision: 0, directories: [] });
        setDeviceAliases(EMPTY_DEVICE_ALIASES);
        setDirectoryError(null);
        directorySelectors.current = null;
        setVisualEvidence([]);
        setContextUsage(null);
        setContextNotices([]);
        setRemoteActive(false);
        activeRequest.current = null;
        snapshotActiveRequest.current = null;
        answeredTurnRef.current = null;
        clearStopping(true);
        contextRequest.current = null;
        if (contextTimer.current !== null) window.clearTimeout(contextTimer.current);
        contextTimer.current = null;
        setContextUpdating(false);
        setTaskStatusProjection(null);
        setGoal(null);
        setPendingGoalOpenRequest(null);
        setApprovalDelegation(null);
        setApprovalModelReadiness(null);
        setSkillProposals([]);
        setDecisionPause(null);
        setApprovalInitializing(false);
        setApprovalInitializationFailed(false);
        approvalInitializationAttempt.current = null;
        approvalContextRequest.current = null;
        setPermissionRequests([]);
        setBackgroundTasks([]);
        setCommandTasks([]);
        setSubagents({ subagents: [], parent_session_id: null, subagent_id: null });
        setMainStopped(false);
        setStopConfirmation(null);
        setCapabilityGrants([]);
        setOutcomeDisposing(false);
        setPermissionUpdating(false);
        setGrantRevoking(null);
        setPendingInputCount(0);
        setMessagePage({ hasMore: false, nextBeforeMessageId: null });
        setLoadingOlderMessages(false);
        lastSeq.current = -1;
        if (!stored) {
            setHydrating(false);
            return;
        }
        if (deskId && !initialConversationId && !queueOnly) {
            void restoreCachedDevice(stored);
            return;
        }

        void loadSnapshot(stored, true).then(outcome => {
            if (outcome === 'missing') return loadRequestQueue(stored);
        });
    }, [conversationStorageScope, deskId, initialConversationId, loadRequestQueue, loadSnapshot, queueOnly, removeSentInputs, resetDraftStream, resetSteering, restoreCachedDevice]);

    useEffect(() => {
        restoreInputs();
    }, [initialConversationId, deskId, restoreInputs]);

    useEffect(() => {
        if (connected === false && pendingDelivery.current) {
            clearDeliveryRetry();
            setDeliveryState('unconfirmed');
        }
    }, [connected, clearDeliveryRetry, setDeliveryState]);

    useEffect(() => {
        const pollIfVisible = () => {
            if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
            refreshTimeline(false);
        };
        const interval = window.setInterval(pollIfVisible, 2_000);
        const onVisibilityChange = () => {
            if (typeof document !== 'undefined' && document.visibilityState === 'visible') {
                refreshTimeline(false);
            }
        };
        if (typeof document !== 'undefined') {
            document.addEventListener('visibilitychange', onVisibilityChange);
        }
        return () => {
            window.clearInterval(interval);
            if (typeof document !== 'undefined') {
                document.removeEventListener('visibilitychange', onVisibilityChange);
            }
            timelineRead.current?.abortCurrent?.();
            timelineRead.current = null;
        };
    }, [refreshTimeline]);

    useEffect(() => {
        const onStorage = (event: StorageEvent) => {
            // A tab switch cannot transfer a temporary conversation or a frozen request payload.
            if (
                event.key !== storageKey(conversationStorageScope)
                || event.newValue === conversationId.current
                || temporaryConversationRef.current
                || pendingDelivery.current
                || restoredInputs.current.size > 0
                || promotionLocks.current.size > 0
            ) {
                return;
            }
            activeRequest.current = null;
            snapshotActiveRequest.current = null;
            answeredTurnRef.current = null;
            clearStopping(true);
            contextRequest.current = null;
            if (contextTimer.current !== null) window.clearTimeout(contextTimer.current);
            contextTimer.current = null;
            setContextUpdating(false);
            setTaskStatusProjection(null);
            setGoal(null);
            setPendingGoalOpenRequest(null);
            setApprovalDelegation(null);
            setApprovalModelReadiness(null);
            setSkillProposals([]);
            setDecisionPause(null);
            setApprovalInitializing(false);
            setApprovalInitializationFailed(false);
            approvalInitializationAttempt.current = null;
            approvalContextRequest.current = null;
            setPermissionRequests([]);
            setBackgroundTasks([]);
            setCommandTasks([]);
            setSubagents({ subagents: [], parent_session_id: null, subagent_id: null });
            setMainStopped(false);
            setStopConfirmation(null);
            setCapabilityGrants([]);
            setPermissionUpdating(false);
            setGrantRevoking(null);
            setPendingInputCount(0);
            snapshotEpoch.current += 1;
            snapshotWatermark.current = null;
            safetyRetractionWatermarkRef.current += 1;
            observedPendingSafetyIdsRef.current.clear();
            setPendingSafetyReview(false);
            queuedSession.current = null;
            queueStreamIds.current.clear();
            resetSteering();
            clearDeliveryRetry();
            setAcceptedInput(null);
            removeSentInputs(() => true);
            setRequestQueue(null);
            historyWindow.current = null;
            olderRequest.current = null;
            setContextCompressing(false);
            setMessagePage({ hasMore: false, nextBeforeMessageId: null });
            setLoadingOlderMessages(false);
            conversationId.current = event.newValue;
            conversationKey.current = event.newValue ?? `new:${++conversationKeySeq.current}`;
            sessionModeRef.current = 'conversation';
            setReadOnlySessionId(null);
            lastSeq.current = -1;
            setMessages([]);
            setInteractiveId(null);
            withdrawn.current.clear();
            setTools([]);
            setDraft(null);
            resetDraftStream();
            setError(null);
            setHistoryRestoreFailed(false);
            setAttachments([]);
            setFileScope({ revision: 0, directories: [] });
            setDeviceAliases(EMPTY_DEVICE_ALIASES);
            setDirectoryError(null);
            directorySelectors.current = null;
            setVisualEvidence([]);
            setDocumentPreviews([]);
            documentPreviewPageRequests.current.clear();
            setContextUsage(null);
            setContextNotices([]);
            setRemoteActive(false);
            setStatus('idle');
            setHydrating(false);
            if (event.newValue) {
                const selected = event.newValue;
                restoreInputs();
                void loadSnapshot(selected, true).then(outcome => {
                    if (outcome === 'missing') return loadRequestQueue(selected);
                });
            }
        };
        window.addEventListener('storage', onStorage);
        return () => window.removeEventListener('storage', onStorage);
    }, [clearDeliveryRetry, conversationStorageScope, loadRequestQueue, loadSnapshot, resetDraftStream, restoreInputs,
        removeSentInputs, resetSteering]);

    useEffect(() => () => {
        if (contextTimer.current !== null) window.clearTimeout(contextTimer.current);
        clearDeliveryRetry();
    }, [clearDeliveryRetry]);

    const handleFrame = useCallback((message: SignalingMessage) => {
        // Inbound frames name this client's own signaling connection; an
        // interactive command's terminal carrier is bound to it.
        if (message.to_connection_id) setBrowserConnectionId(message.to_connection_id);
        // The server refused the input frame itself (for example, the device
        // reconnected): it will never be accepted, so report it instead of
        // waiting for a receipt.
        if (message.signaling_type === SIGNALING_TYPE_CODE_ERROR && message.request_id
            && pendingDelivery.current?.requestId === message.request_id) {
            const rejected = pendingDelivery.current;
            const failure = agentErrorMessage(translate.current, message.response_state?.error_code,
                message.response_state?.message, 'The message could not be delivered.');
            deliveryFailure.current = failure;
            storeInputIdentity(conversationStorageScope, rejected.conversation, rejected.id);
            pendingDelivery.current = null;
            setDeliveryState(null);
            removeSentInputs(item => item.id === rejected.id);
            setError(failure);
            return;
        }
        if (message.signaling_type === SIGNALING_TYPE_CODE_DOCUMENT_PREVIEW_PAGE_UPDATED) {
            if (!message.request_id) return;
            const pending = documentPreviewPageRequests.current.get(message.request_id);
            if (!pending) return;
            documentPreviewPageRequests.current.delete(message.request_id);
            const response = message.signaling_data as AiAgentDocumentPreviewPageResponse | null;
            setDocumentPreviews(current => current.map(item => {
                if (item.descriptor.preview_id !== pending.previewId || item.deviceRef !== pending.deviceRef) return item;
                if (!response || response.conversation_id !== pending.sessionId || response.preview_id !== pending.previewId
                    || response.page !== pending.page || !response.frame) {
                    return { ...item, loading: false,
                        error: response?.error ?? translate.current('pages.aiAgent.documentPreview.loadFailed') };
                }
                return { ...item, page: response.frame.page,
                    preview_data_url: response.frame.preview_data_url, loading: false, error: null };
            }));
            return;
        }
        if (
            message.signaling_type === SIGNALING_TYPE_CODE_AI_AGENT_SESSION_SELECTED
            && sessionTargetRequest.current
            && message.request_id === sessionTargetRequest.current
        ) {
            sessionTargetRequest.current = null;
            setSessionTargetResolving(false);
            const errorCode = message.response_state?.error_code;
            if (errorCode !== deskErrorCodeEnum.SUCCESS) {
                const list = parseSessionTargetList(message.signaling_data);
                setSessionTarget(null);
                setSessionTargetReady(false);
                setSessionTargets(list?.targets.filter((target) => target.agent_ready) ?? []);
                if (!list?.targets.length) {
                    setError(message.response_state?.message ?? 'No AI Agent desktop session is available.');
                }
                return;
            }
            const selected = message.signaling_data as {
                target?: SessionTargetDescriptor | null;
            } | null;
            setSessionTarget(selected?.target ?? null);
            setSessionTargets([]);
            setSessionTargetReady(true);
            return;
        }
        if (
            (
                message.signaling_type === SIGNALING_TYPE_CODE_AI_AGENT_CONTEXT_UPDATED
                || message.signaling_type ===
                    SIGNALING_TYPE_CODE_AI_AGENT_OBJECT_CONTEXT_UPDATED
            )
            && contextRequest.current
            && message.request_id === contextRequest.current
        ) {
            const ack = message.signaling_data as { error?: string | null; conversation_id?: string; client_request_id?: string };
            const isDirectoryAck = directorySelectors.current !== null;
            if (directorySelectors.current && (
                message.signaling_type !== SIGNALING_TYPE_CODE_AI_AGENT_OBJECT_CONTEXT_UPDATED
                || ack?.conversation_id !== directorySelectors.current.conversationId
                || ack?.client_request_id !== directorySelectors.current.clientRequestId
            )) return;
            directorySelectors.current = null;
            if (contextTimer.current !== null) window.clearTimeout(contextTimer.current);
            contextTimer.current = null;
            contextRequest.current = null;
            setContextUpdating(false);
            if (ack.error) {
                if (isDirectoryAck) setDirectoryError(ack.error);
                else setError(ack.error);
            }
            const initializingApproval = approvalContextRequest.current === message.request_id;
            if (initializingApproval) approvalContextRequest.current = null;
            if (conversationId.current) {
                const selected = conversationId.current;
                void loadSnapshot(selected, false, false, initializingApproval).then(outcome => {
                    if (initializingApproval && conversationId.current === selected && outcome !== 'ignored') {
                        setApprovalInitializationFailed(outcome !== 'ready' || Boolean(ack.error));
                    }
                });
            }
            return;
        }
        const progress = message.signaling_type === SIGNALING_TYPE_CODE_AI_AGENT_PROGRESS_CHANGED;
        if (!progress && message.signaling_type !== SIGNALING_TYPE_CODE_AI_AGENT_UPDATED) return;
        if (sessionModeRef.current === 'saved_session') return;
        const event = message.signaling_data as AiAgentEvent;
        if (!event?.request_id || (!progress && message.request_id !== event.request_id)) return;
        const pending = pendingDelivery.current;
        const currentSubmission = !progress && pending?.requestId === event.request_id;
        const currentSession = snapshotWatermark.current?.sessionId ?? queuedSession.current?.sessionId;
        if (event.main_request_session_id && currentSession && event.main_request_session_id !== currentSession) return;
        if (progress && event.kind === 'message_retracted') {
            if (!currentSession || !event.main_request_session_id || event.main_request_session_id !== currentSession) return;
            if (event.message_id) {
                const targetId = event.message_id;
                withdrawn.current.add(targetId);
                desktopEvents?.current?.(event);
                if (previewRef.current?.id === targetId) clearDraft();
                setInteractiveId(id => id === targetId ? null : id);
                if (historyWindow.current) {
                    const nextWindowMessages = retractMessageInList(historyWindow.current.messages, targetId);
                    if (nextWindowMessages !== historyWindow.current.messages) {
                        historyWindow.current = { ...historyWindow.current, messages: nextWindowMessages };
                    }
                }
                setMessages(current => retractMessageInList(current, targetId));
            }
            safetyRetractionWatermarkRef.current += 1;
            olderRequest.current = null;
            setLoadingOlderMessages(false);
            snapshotSections.current = null;
            appliedSnapshot.current = null;
            projectionCache.current = null;
            if (historyWindow.current) {
                historyWindow.current = { ...historyWindow.current, expanded: false };
            }
            snapshotAcceptanceFloor.current = snapshotRequestOrder.current + 1;
            refreshTimeline(true);
            return;
        }
        if (!progress && (!currentSubmission || (event.client_message_id && event.client_message_id !== pending.id)
            || (event.kind !== 'status' && event.kind !== 'error'))) return;
        if (progress && event.status === 'queued') return;
        if (currentSubmission && event.kind === 'status' && !['accepting', 'queued', 'accepted'].includes(event.status ?? '')) return;
        if (currentSubmission && pending.payload.intent.kind === 'steer' && event.kind === 'status') {
            if (event.status !== 'accepted' || !event.main_request_id || !event.main_request_session_id
                || event.client_message_id !== pending.id || event.input_revision == null) return;
            applySteer(pending.conversation, event.main_request_id, pending.id, event.input_revision);
            acknowledgeDelivery();
            refreshTimeline(true);
            return;
        }
        if (currentSubmission && event.status === 'accepting' && pending.payload.intent.kind !== 'start_goal') return;
        if (event.kind === 'status' && event.status === 'queued') {
            // The server's view of whether this input waits decides where it
            // shows; without it, the guess made at sending stays.
            const waiting = event.main_request_waiting;
            patchSentInput(item => item.streamId === event.request_id, item => ({
                requestId: event.main_request_id ?? item.requestId,
                busy: typeof waiting === 'boolean' ? waiting : item.busy,
            }));
        }
        if (event.kind === 'status' && event.status === 'queued' && currentSubmission
            && event.main_request_id && event.main_request_session_id && conversationId.current) {
            const selected = conversationId.current;
            queuedSession.current = { conversation: selected, sessionId: event.main_request_session_id };
            rememberQueueStream(event.main_request_id);
            // The intake status may have bound the submission stream. A queued
            // input runs under its durable request id, so release it.
            if (activeRequest.current === event.request_id) {
                activeRequest.current = null;
                activeRequestAck.current = null;
            }
            acknowledgeDelivery();
            if (!activeRequest.current && !snapshotActiveRequest.current) setStatus('queued');
            void loadRequestQueue(selected);
            void loadSnapshot(selected);
            return;
        }
        if (currentSubmission && event.kind === 'error' && event.seq <= 1 && !stopPending.current
            && isDeliveryRetry(event.error)) {
            // The host is still deciding about this same input: keep the
            // payload and business id, and check for a receipt before resending.
            const retries = pending.hostRetries ?? { count: 0, since: Date.now() };
            pending.hostRetries = { count: retries.count + 1, since: retries.since };
            const delay = DELIVERY_RETRY_DELAYS_MS[retries.count];
            clearDeliveryRetry();
            if (delay === undefined || Date.now() - retries.since + delay > DELIVERY_RETRY_WINDOW_MS) {
                const unknown = translate.current('pages.aiAgent.deliveryOutcomeUnknown');
                deliveryFailure.current = unknown;
                setDeliveryState('unconfirmed');
                removeSentInputs(item => item.id === pending.id);
                if (activeRequest.current === pending.requestId) {
                    activeRequest.current = null;
                    activeRequestAck.current = null;
                    setRemoteActive(false);
                }
                setError(unknown);
                if (!activeRequest.current && !snapshotActiveRequest.current) setStatus('error');
                return;
            }
            setDeliveryState('sending');
            deliveryRetryTimer.current = window.setTimeout(() => {
                deliveryRetryTimer.current = null;
                if (pendingDelivery.current === pending) void resendDelivery.current(pending);
            }, delay);
            return;
        }
        if (currentSubmission && pending.payload.intent.kind !== 'start_goal'
            && event.kind === 'error' && event.seq <= 1 && !stopPending.current) {
            const failure = agentErrorMessage(translate.current, event.error?.error_code,
                event.error?.message, 'The AI Agent turn could not complete.');
            // The page is about to look the device up again and remount; a
            // global notice outlives that, and the composer text is kept.
            if (isTargetGoneCode(event.error?.error_code)) {
                toastRef.current({ title: translate.current('pages.aiAgent.deviceReconnectedInputKept') });
            }
            deliveryFailure.current = failure;
            storeInputIdentity(conversationStorageScope, pending.conversation, pending.id);
            pendingDelivery.current = null;
            setDeliveryState(null);
            removeSentInputs(item => item.id === pending.id);
            setError(failure);
            if (!activeRequest.current && !snapshotActiveRequest.current) setStatus('error');
            if (conversationId.current) void loadSnapshot(conversationId.current);
            return;
        }
        const streamSettled = snapshotWatermark.current?.settledRequestIds.has(event.request_id);
        if (progress && (streamSettled || joinedRequests.current.has(event.request_id))) return;
        if (progress && event.kind !== 'turn_started' && event.turn_id && stream.current?.id === event.request_id
            && stream.current.turn && event.turn_id !== stream.current.turn) {
            if (!priorTurns.current.has(event.turn_id)) refreshTimeline(false);
            return;
        }
        if (progress && event.kind === 'turn_started' && event.turn_id && priorTurns.current.has(event.turn_id)) return;
        if (progress && event.input_revision != null && event.input_revision < (stream.current?.revision ?? 0)
            && event.request_id !== stream.current?.id) return;
        const mainId = event.main_request_id ?? event.request_id;
        const steeredRevision = appliedSteers.current.get(mainId);
        if (progress && event.request_id !== activeRequest.current
            && event.request_id !== snapshotActiveRequest.current && !steeredRevision
            && (pending?.payload.intent.kind === 'steer' || promotionLocks.current.has(mainId))) {
            const frames = earlyProgress.current.get(mainId) ?? [];
            if (frames.length < 64 && earlyProgress.current.size < 32) {
                frames.push(message);
                earlyProgress.current.set(mainId, frames);
            }
            if (frames.length === 1) {
                refreshTimeline(true);
                // Progress can precede intake. Only a positive receipt can settle a live steer here.
                const intent = pending?.payload.intent;
                if (pending && intent?.kind === 'steer' && deliveryStateRef.current === 'sending') {
                    void lookupInput({ clientMessageId: pending.id, intent, session: currentSession },
                        pending.conversation, deskId).then(receipt => {
                        if (pendingDelivery.current !== pending || !receipt || receipt.inputRevision == null
                            || !sameSteerTarget(receipt.steerTarget, intent.expected)) return;
                        acknowledgeDelivery();
                        applySteer(pending.conversation, receipt.requestId, pending.id, receipt.inputRevision, receipt.steeringHeadId);
                        refreshTimeline(true);
                    });
                }
            }
            return;
        }
        const resumesQueuedStream = event.kind === 'turn_started'
            && event.main_request_session_id === currentSession
            && !!event.main_request_id && queueStreamIds.current.has(event.main_request_id);
        const beginsQueuedStream = resumesQueuedStream || (queueStreamIds.current.has(event.request_id)
            && (event.kind === 'turn_started' || (event.kind === 'status' && event.status === 'accepted')));
        const observesSnapshotStream = snapshotActiveRequest.current === event.request_id;
        const isNewTurn = progress && event.kind === 'turn_started' && event.turn_id && event.turn_id !== stream.current?.turn;
        const matchesLocalStream = progress && pending?.requestId === event.request_id && pending.payload.intent.kind !== 'steer';
        if ((!activeRequest.current && (currentSubmission || matchesLocalStream || beginsQueuedStream || observesSnapshotStream))
            || (resumesQueuedStream && activeRequest.current === event.main_request_id && activeRequest.current !== event.request_id)
            || (isNewTurn && (observesSnapshotStream || (beginsQueuedStream && steeredRevision
                && steeredRevision >= (stream.current?.revision ?? 0))))) {
            activeRequest.current = event.request_id;
            lastSeq.current = -1;
            resetDraftStream();
            setRemoteActive(true);
        }
        if (event.request_id !== activeRequest.current) {
            if (progress) refreshTimeline(false);
            return;
        }
        if (progress && event.kind === 'turn_started') {
            if (answeredTurnRef.current && (
                (event.request_id && event.request_id !== answeredTurnRef.current.requestId)
                || (event.turn_id && event.turn_id !== answeredTurnRef.current.turnId)
            )) {
                answeredTurnRef.current = null;
            }
            if (event.turn_id) priorTurns.current.add(event.turn_id);
            stream.current = { id: event.request_id, turn: event.turn_id,
                revision: event.input_revision ?? steeredRevision ?? snapshotWatermark.current?.inputRevision ?? 0 };
            setSteerWaiting(false);
        }
        if (event.seq <= lastSeq.current) return;
        const hasSeqGap = progress && lastSeq.current >= 0 && event.seq > lastSeq.current + 1;
        lastSeq.current = event.seq;
        const eventStep = typeof event.model_step_id === 'number' ? event.model_step_id : null;
        // The linked resume starts after the native claim. An ordinary start
        // and its intake acknowledgement can precede the claim.
        if (resumesQueuedStream || (event.kind !== 'turn_started' && event.status !== 'accepting'
            && !(event.status === 'accepted' && queueStreamIds.current.has(event.request_id)))) {
            acknowledgeActiveRequest(event.request_id);
        }

        if (event.kind === 'status' && event.status === 'accepted' && currentSubmission) acknowledgeDelivery();
        if (event.kind === 'error' && event.seq <= 1 && currentSubmission && !stopPending.current) {
            deliveryFailure.current = agentErrorMessage(translate.current, event.error?.error_code,
                event.error?.message, 'The AI Agent turn could not complete.');
            const rejectedId = pending.id;
            pendingDelivery.current = null;
            setDeliveryState(null);
            removeSentInputs(item => item.id === rejectedId);
        }
        if ((event.kind === 'error' || event.kind === 'retracted') && currentSubmission && pendingDelivery.current) setDeliveryState('unconfirmed');
        setContextCompressing(event.kind === 'status' && event.status === 'context_compressing');
        if (hasSeqGap && event.kind !== 'retracted') {
            setPreview(null);
            if (event.kind === 'error' || event.kind === 'permission_required' || event.kind === 'answer') {
                setReasoningPartial('');
                refreshTimeline(false);
            } else {
                const minStepId = Math.max(maxSeenStepIdRef.current, currentDraftStepId(draftStateRef.current));
                setPartial('');
                setReasoningPartial('');
                setDraftPhase({ kind: 'resyncing', minStepId });
                refreshTimeline(false);
                const allowNewStepDelta = (event.kind === 'partial' || event.kind === 'reasoning_partial')
                    && eventStep !== null && eventStep > minStepId;
                if (!allowNewStepDelta && (event.kind === 'partial' || event.kind === 'reasoning_partial'
                    || event.kind === 'partial_committed' || event.kind === 'partial_discarded')) {
                    return;
                }
            }
        }
        switch (event.kind) {
            case 'status':
                setStatus(event.status ?? 'running');
                break;
            case 'partial': {
                if (event.display_delta && event.message_id && eventStep !== null) {
                    const current = draftStateRef.current;
                    if (withdrawn.current.has(event.message_id) || eventStep < maxSeenStepIdRef.current ||
                        (current.kind === 'resyncing' && eventStep <= current.minStepId) ||
                        historyWindow.current?.messages.some(m => m.id === event.message_id)) break;
                    const next = updatePreview(previewRef.current, event.message_id, eventStep, event.display_delta);
                    if (next !== previewRef.current) {
                        applyDraftDelta('text', '', eventStep);
                        setPreview(next);
                    }
                    break;
                }
                const delta = event.partial_summary ?? '';
                if (!delta) break;
                applyDraftDelta('text', delta, eventStep);
                break;
            }
            case 'reasoning_partial': {
                const delta = event.partial_summary ?? '';
                if (!delta) break;
                applyDraftDelta('reasoning', delta, eventStep);
                break;
            }
            case 'partial_discarded': {
                if (eventStep !== null && eventStep > maxSeenStepIdRef.current) {
                    maxSeenStepIdRef.current = eventStep;
                }
                const current = draftStateRef.current;
                if ((current.kind === 'streaming' || current.kind === 'awaiting_snapshot')
                    && eventStep !== null && eventStep < current.stepId) {
                    break;
                }
                setPartial('');
                setReasoningPartial('');
                setPreview(null);
                if (current.kind !== 'resyncing') {
                    setDraftPhase({ kind: 'idle' });
                }
                break;
            }
            case 'partial_committed':
                if (draftStateRef.current.kind === 'resyncing') break;
                if (eventStep !== null && eventStep > maxSeenStepIdRef.current) {
                    maxSeenStepIdRef.current = eventStep;
                }
                holdDraftForSnapshot();
                refreshTimeline(true);
                break;
            case 'turn_started':
                if (resumesQueuedStream) setStatus('modeling');
                break;
            case 'tool_started':
            case 'tool_finished': {
                holdDraftForSnapshot();
                const started = event.kind === 'tool_started';
                if (started) setStatus(event.awaiting_approval ? 'permission_required' : 'using_tool');
                const callId = event.tool_call_id;
                if (callId) setTools(current => {
                    const prior = current.find(tool => tool.callId === callId);
                    return upsertTool(current, {
                        callId,
                        name: prior?.name ?? event.tool_name ?? 'unknown',
                        argumentsJson: prior?.argumentsJson ?? event.tool_arguments_json ?? '{}',
                        output: event.tool_output ?? null,
                        modelOutput: started ? null : (event.tool_model_output ?? null),
                        modelOutputStage: started ? null : (event.tool_model_output_stage ?? null),
                        ...(event.message_id ? { resultMessageId: event.message_id } : {}),
                        toolStatus: event.tool_status ?? (event.awaiting_approval ? 'waiting' : null),
                        backgroundTaskId: event.background_task_id,
                        authorization: event.authorization,
                        status: started ? 'running' : resultStatus(event.tool_status, event.tool_ok),
                    });
                });
                refreshTimeline(true);
                break;
            }
            case 'tool_model_output_projected': {
                const callId = event.tool_call_id;
                const messageId = event.message_id;
                const stage = event.tool_model_output_stage ?? 'final';
                const modelOutput = event.tool_model_output ?? null;
                if (callId && messageId) {
                    setTools(current => current.map(tool => {
                        if (tool.callId !== callId || tool.resultMessageId !== messageId) return tool;
                        if (tool.modelOutputStage === 'final' && stage !== 'final') return tool;
                        return { ...tool, modelOutput, modelOutputStage: stage };
                    }));
                    setMessages(current => current.map(message => {
                        if (message.id !== messageId) return message;
                        if (message.modelOutputStage === 'final' && stage !== 'final') return message;
                        return { ...message, modelOutput, modelOutputStage: stage };
                    }));
                }
                break;
            }
            case 'visual_evidence':
                if (event.visual_evidence) {
                    setVisualEvidence((current) => upsertVisualEvidence(current, event.visual_evidence!));
                }
                break;
            case 'document_preview':
                if (event.document_preview) {
                    setDocumentPreviews(current => [
                        ...current.filter(preview => preview.descriptor.preview_id !== event.document_preview!.descriptor.preview_id
                            || preview.deviceRef !== (event.document_preview_target_ref ?? undefined)),
                        { ...event.document_preview!, deviceRef: event.document_preview_target_ref ?? undefined },
                    ]);
                }
                break;
            case 'answer':
            case 'permission_required':
                if (event.kind === 'answer') {
                    if (!event.message_id || !withdrawn.current.has(event.message_id)) desktopEvents?.current?.(event);
                    queueStreamIds.current.delete(event.request_id);
                    const answerTurnId = event.turn_id ?? stream.current?.turn ?? null;
                    const answerRequestId = event.request_id || null;
                    answeredTurnRef.current = (answerRequestId || answerTurnId)
                        ? { requestId: answerRequestId, turnId: answerTurnId }
                        : null;
                    // Only deduplicate partial preview against a committed answer
                    // when explicit turn correlation matches; never fall back to text matching.
                    const alreadyCommitted = Boolean(
                        answerTurnId && historyWindow.current?.messages.some(
                            message => message.role === 'assistant'
                                && message.finalAnswer === true
                                && message.turnId === answerTurnId,
                        ),
                    );
                    if (alreadyCommitted || (event.message_id && (withdrawn.current.has(event.message_id)
                        || historyWindow.current?.messages.some(m => m.id === event.message_id)))) clearDraft();
                    else holdDraftForSnapshot(previewRef.current ? null : event.answer);
                } else {
                    holdDraftForSnapshot(null);
                }
                snapshotAcceptanceFloor.current = snapshotRequestOrder.current + 1;
                snapshotActiveRequest.current = null;
                setStatus(event.kind === 'answer' ? 'done' : 'permission_required');
                activeRequest.current = null;
                activeRequestAck.current = null;
                clearStopping();
                setRemoteActive(false);
                refreshTimeline(true);
                break;
            case 'error':
            case 'retracted':
                desktopEvents?.current?.(event);
                queueStreamIds.current.delete(event.request_id);
                if (event.retraction_reason === 'superseded') {
                    snapshotWatermark.current?.settledRequestIds.add(event.request_id);
                    activeRequest.current = null;
                    activeRequestAck.current = null;
                    snapshotActiveRequest.current = null;
                    resetDraftStream();
                    refreshTimeline(true);
                    return;
                }
                setError(agentErrorMessage(translate.current, event.error?.error_code,
                    event.error?.message, 'The AI Agent turn could not complete.'));
                resetDraftStream();
                setStatus('error');
                activeRequest.current = null;
                clearStopping();
                setRemoteActive(false);
                if (conversationId.current) void loadSnapshot(conversationId.current);
                break;
        }
    }, [acknowledgeDelivery, applyDraftDelta, applySteer, clearDeliveryRetry, clearDraft, conversationStorageScope, deskId, holdDraftForSnapshot,
        loadRequestQueue, loadSnapshot, patchSentInput, refreshTimeline, rememberQueueStream, removeSentInputs, resetDraftStream, setDraftPhase, setPartial, setReasoningPartial]);
    useEffect(() => subscribe(handleFrame), [handleFrame, subscribe]);
    useEffect(() => {
        for (const [id, frames] of earlyProgress.current) {
            if (!appliedSteers.current.has(id) && id !== snapshotActiveRequest.current) continue;
            earlyProgress.current.delete(id);
            for (const frame of frames) handleFrame(frame);
        }
    }, [handleFrame, requestQueue, sentInputView, messages]);

    const ensureConversation = useCallback(() => {
        if (sessionModeRef.current === 'saved_session') return conversationId.current ?? '';
        if (!conversationId.current) {
            snapshotEpoch.current += 1;
            snapshotWatermark.current = null;
            safetyRetractionWatermarkRef.current += 1;
            observedPendingSafetyIdsRef.current.clear();
            setPendingSafetyReview(false);
            historyWindow.current = null;
            olderRequest.current = null;
            setContextCompressing(false);
            conversationId.current = v4();
            try {
                localStorage.setItem(
                    storageKey(conversationStorageScope),
                    conversationId.current,
                );
            } catch {
                // Conversation remains valid for this tab.
            }
        }
        return conversationId.current!;
    }, [conversationStorageScope]);

    const updateContext = useCallback((selectedCapabilityIds: string[], sourceConnection?: string) => {
        if (sessionModeRef.current === 'saved_session') return false;
        const connection = deskId || sourceConnection;
        if (!connection) return false;
        if (activeRequest.current || remoteActive || contextRequest.current) return false;
        const currentConversationId = ensureConversation();
        const clientRequestId = v4();
        setContextUpdating(true);
        setError(null);
        contextRequest.current = sendMessage(
            SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_CONTEXT,
            {
                conversation_id: currentConversationId,
                client_request_id: clientRequestId,
                selected_capability_ids: [...selectedCapabilityIds],
                conversation_target: deskId ? 'fixed_device' : 'selectable_devices',
            },
            connection,
        );
        contextTimer.current = window.setTimeout(() => {
            contextTimer.current = null;
            if (approvalContextRequest.current !== null && approvalContextRequest.current === contextRequest.current) {
                approvalContextRequest.current = null;
                setApprovalInitializationFailed(true);
            }
            contextRequest.current = null;
            setContextUpdating(false);
            setError('AI Agent context update timed out.');
            if (conversationId.current) void loadSnapshot(conversationId.current);
        }, 10_000);
        return true;
    }, [deskId, ensureConversation, loadSnapshot, remoteActive, sendMessage]);

    const initializeApprovalConversation = useCallback(async (retry = false) => {
        if (sessionModeRef.current === 'saved_session') return false;
        if (connected === false || hydrating || approvalInitializing
            || activeRequest.current || remoteActive || contextRequest.current) return false;
        const selected = ensureConversation();
        if (snapshotWatermark.current?.conversationId === selected && approvalModelReadiness) return true;
        if (!retry && approvalInitializationAttempt.current === selected) return false;
        approvalInitializationAttempt.current = selected;
        setApprovalInitializing(true);
        setApprovalInitializationFailed(false);
        setError(null);
        try {
            // A client UUID alone is not a persisted conversation. Confirm its
            // absence before sending an empty selection that could clear context.
            const outcome = await loadSnapshot(selected, false, false, true);
            if (conversationId.current !== selected || outcome === 'ignored') return false;
            if (outcome === 'ready') return true;
            if (outcome === 'missing' && updateContext([])) {
                approvalContextRequest.current = contextRequest.current;
                return true;
            }
            setApprovalInitializationFailed(true);
            return false;
        } catch {
            if (conversationId.current === selected) setApprovalInitializationFailed(true);
            return false;
        } finally {
            if (conversationId.current === selected) setApprovalInitializing(false);
        }
    }, [connected, hydrating, approvalInitializing, remoteActive,
        ensureConversation, approvalModelReadiness, loadSnapshot, updateContext]);

    const detachAttachment = useCallback((attachmentId: string) => {
        if (sessionModeRef.current === 'saved_session') return false;
        if (activeRequest.current || remoteActive || contextRequest.current) return false;
        const attachmentDevice = deskId || attachments.find(item => item.id === attachmentId)?.deviceRef;
        if (!attachmentDevice) return false;
        const currentConversationId = ensureConversation();
        const clientRequestId = v4();
        setContextUpdating(true);
        setError(null);
        contextRequest.current = sendMessage(
            SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
            {
                conversation_id: currentConversationId,
                client_request_id: clientRequestId,
                conversation_target: deskId ? 'fixed_device' : 'selectable_devices',
                operation: {
                    kind: 'detach',
                    attachment_id: attachmentId,
                },
            },
            attachmentDevice,
        );
        contextTimer.current = window.setTimeout(() => {
            contextTimer.current = null;
            contextRequest.current = null;
            setContextUpdating(false);
            setError('AI Agent attachment update timed out.');
            if (conversationId.current) void loadSnapshot(conversationId.current);
        }, 10_000);
        return true;
    }, [attachments, deskId, ensureConversation, loadSnapshot, remoteActive, sendMessage]);

    const updateDirectory = useCallback((operation: AgentDirectoryOperation, timeoutMessage: string, deviceRef?: string,
        connectionFor?: (deviceId: string) => string | undefined) => {
        if (sessionModeRef.current === 'saved_session') return false;
        if (contextRequest.current || !connected || hydrating) return false;
        const device = deskId || (operation.kind === 'select_directory' ? deviceRef
            : fileScope.directories.find(item => item.requestId === operation.directory_request_id)?.deviceRef);
        if (!device) return false;
        // A personal conversation names devices; signaling targets their live connection.
        const target = deskId || connectionFor?.(device);
        if (!target) return false;
        const currentConversationId = ensureConversation();
        const clientRequestId = v4();
        directorySelectors.current = { conversationId: currentConversationId, clientRequestId };
        setDirectoryError(null);
        setContextUpdating(true);
        setError(null);
        contextRequest.current = sendMessage(SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT, {
            conversation_id: currentConversationId, conversation_target: deskId ? 'fixed_device' : 'selectable_devices', client_request_id: clientRequestId, operation,
        }, target);
        contextTimer.current = window.setTimeout(() => {
            directorySelectors.current = null;
            contextTimer.current = null;
            contextRequest.current = null;
            setContextUpdating(false);
            setDirectoryError(timeoutMessage);
            if (conversationId.current) void loadSnapshot(conversationId.current);
        }, 35_000);
        return true;
    }, [connected, deskId, ensureConversation, fileScope.directories, hydrating, loadSnapshot, sendMessage]);

    const attachWindow = useCallback((objectRef: AiAgentWindowRef, displaySummary: string) => {
        if (sessionModeRef.current === 'saved_session') return false;
        if (activeRequest.current || remoteActive || contextRequest.current) return false;
        const currentConversationId = ensureConversation();
        setContextUpdating(true);
        setError(null);
        contextRequest.current = sendMessage(
            SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
            {
                conversation_id: currentConversationId,
                client_request_id: v4(),
                conversation_target: 'fixed_device',
                operation: {
                    kind: 'attach_window',
                    object_ref: objectRef,
                    display_summary: displaySummary,
                },
            },
            deskId,
        );
        contextTimer.current = window.setTimeout(() => {
            contextTimer.current = null;
            contextRequest.current = null;
            setContextUpdating(false);
            setError('AI Agent window attachment timed out.');
            if (conversationId.current) void loadSnapshot(conversationId.current);
        }, 10_000);
        return true;
    }, [deskId, ensureConversation, loadSnapshot, remoteActive, sendMessage]);

    const start = useCallback((
        question: string,
        locale?: string,
        selectedCapabilityIds: string[] = [],
        startGoal = false,
        previousCompletedGoalId: string | null = null,
        selectedIssues: IssueSelection[] = [],
        requestTargetRefs = targetRefs,
        secretInputs: readonly string[] = [],
        uploadIds: readonly string[] = [],
        uploadPreviews: readonly AgentUploadAttachmentPreview[] = [],
        explicitSkills: readonly ExplicitSkillInvocation[] = [],
        expected?: SteerTarget | null,
        draftGeneration?: object,
        deviceUploads: readonly AgentDeviceUploadInput[] = [],
        deviceUploadPreviews: readonly AgentDeviceUploadPreview[] = [],
        cardId?: string,
        remote?: DesktopSubmission,
    ) => {
        if (sessionModeRef.current === 'saved_session') return false;
        const source = currentDesktop.current;
        if (source !== undefined && (!source || !remote || startGoal
            || remote.conversation !== conversationId.current
            || remote.desktop.controller_connection_id !== source.controller_connection_id
            || remote.desktop.connection_epoch !== source.connection_epoch
            || (remote.desktop.frame_ref_id && (expected || selectedCapabilityIds.includes('desktop.capture.screen'))))) return false;
        const trimmed = question.trim();
        if (!trimmed || recoveringInput || hydrating || historyRestoreFailed || approvalInitializing || contextRequest.current
            || !sessionTargetReady || pendingDelivery.current || stopPending.current) return false;
        if (startGoal && !deskId && requestTargetRefs?.length !== 1) {
            setError('pages.aiAgent.goalSelectDevice');
            return false;
        }
        if (expected && (queueOnly || startGoal || !sameSteerTarget(expected, steerTarget))) return false;
        const nativeTurn = Boolean(startGoal);
        if (nativeTurn && (activeRequest.current || remoteActive)) return false;
        if (cardId && (appliedSnapshot.current?.interactiveMessageId !== cardId || withdrawn.current.has(cardId))) return false;
        const selectedObjects = cardId ? [] : attachments.filter(attachment =>
            attachment.state === 'active'
            && (deskId ? attachment.kind !== 'interactive_session'
                : attachment.deviceRef && requestTargetRefs?.includes(attachment.deviceRef))
        );
        if (selectedObjects.some(attachment => attachment.expiresAtUnixMs <= Date.now())) {
            deliveryFailure.current = 'selected_context_expired';
            setError(deliveryFailure.current);
            return false;
        }
        deliveryFailure.current = null;
        setStopConfirmation(null);
        snapshotEpoch.current += 1;
        clearStopping(true);
        const conversation = ensureConversation();
        const clientMessageId = remote?.message ?? agentMessageId();
        const requestId = v4();
        if (!queueOnly) {
            // Placement guess until the server reports whether the input waits.
            const view = visibleWork.current;
            const busy = !nativeTurn && !expected && (Boolean(activeRequest.current || snapshotActiveRequest.current)
                || view.remoteActive || view.mainStopped || Boolean(view.decisionPause)
                || view.permissionRequests.some(request => request.state === 'pending')
                || (view.requestQueue?.conversation === conversation
                    && view.requestQueue.items.some(item => isWaitingReceipt(item.state)))
                || sentInputs.current.some(item => item.conversation === conversation));
            if (cardId && busy) return false;
            updateSentInputs(items => [...items, {
                id: clientMessageId,
                question: trimmed,
                conversation,
                streamId: requestId,
                busy,
                ...(uploadPreviews.length ? { uploads: [...uploadPreviews] } : {}),
                ...(deviceUploadPreviews.length ? { deviceUploads: [...deviceUploadPreviews] } : {}),
            }]);
        }
        if (nativeTurn) {
            setDraft(null);
            resetDraftStream();
            answeredTurnRef.current = null;
            setRemoteActive(true);
            documentPreviewPageRequests.current.clear();
        }
        setError(null);
        if (nativeTurn || (!activeRequest.current && !snapshotActiveRequest.current)) setStatus('starting');
        if (nativeTurn) lastSeq.current = -1;
        const terminalRef = deskId && !cardId ? terminalOutput?.(sessionTarget?.target_id) : undefined;
        const payload = {
                question: trimmed,
                ...(remote ? { desktop: remote.desktop } : {}),
                ...(terminalRef ? { terminal_output_ref: terminalRef } : {}),
                temporary_conversation: temporaryConversationRef.current,
                client_message_id: clientMessageId,
                client_timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
                conversation_id: conversationId.current,
                locale,
                ...(!deskId && requestTargetRefs?.length ? { target_refs: [...requestTargetRefs] } : {}),
                selected_capability_ids: deskId ? [...selectedCapabilityIds] : [],
                intent: startGoal ? { kind: 'start_goal', previous_completed_goal_id: previousCompletedGoalId }
                    : expected ? { kind: 'steer', expected } : { kind: 'queue' },
                selected_attachment_ids: selectedObjects
                    .map((attachment) => attachment.id),
                ...(selectedIssues.length ? { selected_issues: selectedIssues.map(issue => ({ ...issue })) } : {}),
                // Values stay in memory only; the host replaces them with stored placeholders.
                ...(secretInputs.length ? { secret_inputs: [...secretInputs] } : {}),
                ...(uploadIds.length ? { upload_ids: [...uploadIds] } : {}),
                ...(deviceUploads.length ? { device_uploads: deviceUploads.map(item => ({ ...item })) } : {}),
                ...(explicitSkills.length ? { explicit_skills: explicitSkills.map(item => ({ ...item })) } : {}),
            } satisfies AiAgentAsk;
        pendingDelivery.current = { id: clientMessageId, question: trimmed,
            conversation, requestId, payload, sentAt: Date.now(), draftGeneration, cardId };
        const snap = appliedSnapshot.current;
        if (!nativeTurn && !startGoal && snap?.terminalError) {
            suppressedTerminalErrorRef.current = {
                conversationId: conversation,
                clientMessageId,
                streamId: requestId,
                baselineInputRevision: typeof snap.inputRevision === 'number' ? snap.inputRevision : 0,
                baselineHandledInputSeq: typeof snap.handledInputSeq === 'number' ? snap.handledInputSeq : 0,
                acknowledged: false,
                baselineSnapshotSeq: typeof snap.seq === 'number' ? snap.seq : 0,
                baselineRequestId: typeof snap.requestId === 'string' ? snap.requestId : null,
            };
        } else {
            suppressedTerminalErrorRef.current = null;
        }
        if (!nativeTurn && !temporaryConversationRef.current) {
            if (draftGeneration && !queueOnly) bindSubmittedDraft(conversationStorageScope, clientMessageId);
            storeInputIdentity(conversationStorageScope, conversation, clientMessageId,
                { clientMessageId, intent: payload.intent, session: snapshotWatermark.current?.sessionId });
        }
        setDeliveryState('sending');
        if (nativeTurn) activeRequest.current = requestId;
        console.info('[agent-input] dispatch', { messageId: clientMessageId, requestId });
        try {
            const sent = sendMessage(SIGNALING_TYPE_CODE_ASK_AI_AGENT, payload, deskId || undefined, requestId);
            if (nativeTurn) activeRequest.current = sent;
            if (pendingDelivery.current) pendingDelivery.current.requestId = sent;
            if (sent !== requestId) patchSentInput(item => item.id === clientMessageId, () => ({ streamId: sent }));
        } catch {
            setDeliveryState('unconfirmed');
        }
        return true;
    }, [attachments, deskId, targetRefs, terminalOutput, sessionTarget, ensureConversation, sendMessage, sessionTargetReady, hydrating, historyRestoreFailed,
        approvalInitializing, remoteActive, queueOnly, updateSentInputs, patchSentInput, conversationStorageScope, recoveringInput, steerTarget]);

    /** Only an explicit retryable host response may request a resend. */
    const resendPending = useCallback(async (pending: NonNullable<typeof pendingDelivery.current>) => {
        setDeliveryState('sending');
        pending.sentAt = Date.now();
        // Before its first snapshot a conversation can only show a queued receipt.
        const snapshot = queueOnly ? null : loadSnapshot(pending.conversation);
        if (pending.payload.intent.kind !== 'start_goal') {
            const receipt = await lookupInput({ clientMessageId: pending.id, intent: pending.payload.intent,
                session: snapshotWatermark.current?.sessionId }, pending.conversation, deskId);
            if (pendingDelivery.current !== pending || deliveryStateRef.current !== 'sending') return;
            if (receipt === undefined) {
                setDeliveryState('unconfirmed');
                return;
            }
            if (receipt) {
                if (pending.payload.intent.kind === 'steer' && !sameSteerTarget(receipt.steerTarget, pending.payload.intent.expected)) {
                    setDeliveryState('unconfirmed');
                    return;
                }
                if (receipt.steerTarget && receipt.inputRevision != null) {
                    applySteer(pending.conversation, receipt.requestId, pending.id, receipt.inputRevision, receipt.steeringHeadId);
                }
                acknowledgeDelivery();
                if (queueOnly) await loadRequestQueue(pending.conversation);
                else await loadSnapshot(pending.conversation);
                return;
            }
        }
        if (queueOnly || await snapshot === 'missing') await loadRequestQueue(pending.conversation);
        if (pendingDelivery.current !== pending || conversationId.current !== pending.conversation
            || deliveryStateRef.current !== 'sending') return;
        const origin = pending.payload.desktop;
        if (origin && (origin.controller_connection_id !== currentDesktop.current?.controller_connection_id
            || origin.connection_epoch !== currentDesktop.current.connection_epoch)) {
            storeInputIdentity(conversationStorageScope, pending.conversation, pending.id);
            pendingDelivery.current = null;
            setDeliveryState(null);
            removeSentInputs(item => item.id === pending.id);
            setError(translate.current('pages.aiAgent.deviceReconnectedInputKept'));
            return;
        }
        pending.requestId = v4();
        patchSentInput(item => item.id === pending.id, () => ({ streamId: pending.requestId }));
        if (pending.payload.intent.kind === 'start_goal') {
            activeRequest.current = pending.requestId;
            lastSeq.current = -1;
        }
        console.info('[agent-input] retry', { messageId: pending.id, requestId: pending.requestId });
        try {
            pending.requestId = sendMessage(SIGNALING_TYPE_CODE_ASK_AI_AGENT, pending.payload, deskId || undefined, pending.requestId);
        } catch { setDeliveryState('unconfirmed'); }
    }, [acknowledgeDelivery, applySteer, loadSnapshot, loadRequestQueue, patchSentInput, queueOnly, sendMessage, deskId, conversationStorageScope, removeSentInputs]);
    const resendDelivery = useRef(resendPending);
    resendDelivery.current = resendPending;

    const submitPermissionDecision = useCallback(async (
        request: PermissionRequestDto,
        items: PermissionDecisionBody['items'],
        carrierId?: string,
    ) => {
        if (sessionModeRef.current === 'saved_session') return false;
        const currentConversationId = conversationId.current;
        if (!currentConversationId || hydrating || permissionUpdating
            || permissionSubmission.current?.epoch === snapshotEpoch.current) {
            return false;
        }
        if (connected === false || remoteActive || activeRequest.current
            || request.state !== 'pending'
            || request.inputRevision !== snapshotWatermark.current?.inputRevision
            || !permissionRequests.some(current => current.requestId === request.requestId
                && current.inputRevision === request.inputRevision && current.state === 'pending')) {
            setError(translate.current('pages.aiAgent.permissionDecisionUnavailable'));
            return false;
        }
        const submission = { epoch: snapshotEpoch.current };
        permissionSubmission.current = submission;
        const isCurrent = () => permissionSubmission.current === submission
            && snapshotEpoch.current === submission.epoch && conversationId.current === currentConversationId;
        const body: PermissionDecisionBody = {
            connection: deskId || undefined,
            conversation: currentConversationId,
            requestId: request.requestId,
            items,
            ...(carrierId ? { carrierId } : {}),
        };
        setPermissionUpdating(true);
        setError(null);
        decisionFailure.current = null;
        try {
            const response = await fetch('/api/my/ai-agent-session/permission-decision', {
                method: 'POST',
                credentials: 'include',
                headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
                body: JSON.stringify(body),
            });
            const result = response.ok ? await response.json() : null;
            if (!isCurrent()) return false;
            if (!response.ok || !result?.success || !result?.data?.state) {
                throw new Error(agentErrorMessage(translate.current, result?.code, result?.message,
                    'Permission decision was rejected.'));
            }
            await loadSnapshot(currentConversationId);
            return isCurrent();
        } catch (reason) {
            if (!isCurrent()) return false;
            // An uncertain response is not a failed decision. Read durable state
            // once; never automatically repeat the approval mutation.
            const message = reason instanceof Error ? reason.message : 'Permission decision failed.';
            decisionFailure.current = { requestId: request.requestId, message };
            await loadSnapshot(currentConversationId);
            if (!isCurrent()) return false;
            setError(message);
            return false;
        } finally {
            if (isCurrent()) {
                permissionSubmission.current = null;
                setPermissionUpdating(false);
            }
        }
    }, [deskId, loadSnapshot, permissionUpdating, permissionRequests, connected, hydrating, remoteActive]);

    const decidePermission = useCallback((
        request: PermissionRequestDto,
        approve: boolean | readonly string[],
    ) => submitPermissionDecision(
        request,
        request.items.map((item) => (typeof approve === 'boolean'
            ? approve
            : approve.includes(item.itemId))
            ? {
                itemId: item.itemId,
                decision: 'approve',
                resourceScope: item.resourceScope,
                operationScope: item.operationScope,
                exportDestinations: item.exportDestinations,
                maxUses: item.suggestedMaxUses,
            }
            : { itemId: item.itemId, decision: 'deny' }),
    ), [submitPermissionDecision]);

    const decidePermissionItems = useCallback((
        request: PermissionRequestDto,
        items: PermissionDecisionBody['items'],
        carrierId?: string,
    ) => submitPermissionDecision(request, items, carrierId), [submitPermissionDecision]);

    const setAutomaticApproval = useCallback(async (enabled: boolean) => {
        if (sessionModeRef.current === 'saved_session') return false;
        const selected = conversationId.current;
        const watermark = snapshotWatermark.current;
        if (!selected || !watermark || watermark.conversationId !== selected
            || !Number.isSafeInteger(watermark.inputRevision)
            || approvalUpdating || (enabled && (!approvalModelReadiness?.available
                || remoteActive || activeRequest.current !== null))
            || (!enabled && !approvalDelegation)) return false;
        setApprovalUpdating(true);
        setError(null);
        const endpoint = enabled ? 'open' : 'close';
        const payload = enabled ? {
            connection: deskId,
            conversation: selected,
            session: watermark.sessionId,
            expectedInputRevision: watermark.inputRevision,
            ownerAuthorizationId: v4(),
        } : {
            connection: deskId,
            conversation: selected,
            session: watermark.sessionId,
            delegationId: approvalDelegation?.delegationId,
            ownerDecisionId: v4(),
        };
        try {
            const response = await fetch(`/api/my/ai-agent-session/approval-delegation/${endpoint}`, {
                method: 'POST', credentials: 'include',
                headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
                body: JSON.stringify(payload),
            });
            const result = response.ok ? await response.json() : null;
            if (!response.ok || !result?.success || !result?.data?.delegationId) {
                throw new Error(result?.message ?? 'Approval mode change was rejected.');
            }
            if (conversationId.current === selected) await loadSnapshot(selected);
            return true;
        } catch (reason) {
            // A lost response may still have committed the owner decision.
            if (conversationId.current === selected) {
                await loadSnapshot(selected);
                setError(reason instanceof Error ? reason.message : 'Approval mode change failed.');
            }
            return false;
        } finally {
            setApprovalUpdating(false);
        }
    }, [deskId, approvalUpdating, approvalModelReadiness, approvalDelegation,
        remoteActive, loadSnapshot]);

    const controlGoal = useCallback(async (action: AiAgentGoalOwnerAction) => {
        if (sessionModeRef.current === 'saved_session') return false;
        const selected = conversationId.current;
        const watermark = snapshotWatermark.current;
        if (!selected || !watermark || watermark.conversationId !== selected
            || !goal || !Number.isSafeInteger(goal.stateVersion) || goalUpdating) return false;
        setGoalUpdating(true);
        setError(null);
        try {
            const response = await fetch('/api/my/ai-agent-session/goal/control', {
                method: 'POST', credentials: 'include',
                headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
                body: JSON.stringify({
                    connection: deskId, conversation: selected, session: watermark.sessionId,
                    goalId: goal.goalId, expectedStateVersion: goal.stateVersion,
                    action,
                }),
            });
            const result = response.ok ? await response.json() : null;
            if (!response.ok || !result?.success || !result?.data?.goalId) {
                throw new Error(result?.message ?? 'Goal control was rejected.');
            }
            if (conversationId.current === selected) {
                snapshotAcceptanceFloor.current = ++snapshotRequestOrder.current;
                setGoal(result.data as AiAgentGoal);
                await loadSnapshot(selected);
            }
            return true;
        } catch (reason) {
            if (conversationId.current === selected) {
                await loadSnapshot(selected);
                setError(reason instanceof Error ? reason.message : 'Goal control failed.');
            }
            return false;
        } finally {
            setGoalUpdating(false);
        }
    }, [deskId, goal, goalUpdating, loadSnapshot]);

    const decideGoalOpen = useCallback(async (approve: boolean) => {
        if (sessionModeRef.current === 'saved_session') return false;
        const selected = conversationId.current;
        const watermark = snapshotWatermark.current;
        const request = pendingGoalOpenRequest;
        if (!selected || !watermark || watermark.conversationId !== selected
            || !request || goalOpenUpdating || request.expiresAtUnixMs <= Date.now()) return false;
        setGoalOpenUpdating(true);
        setError(null);
        try {
            const response = await fetch('/api/my/ai-agent-session/goal/open-decision', {
                method: 'POST', credentials: 'include',
                headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
                body: JSON.stringify({
                    connection: deskId, conversation: selected, session: watermark.sessionId,
                    requestId: request.requestId, approve,
                }),
            });
            const result = response.ok ? await response.json() : null;
            if (!response.ok || !result?.success || !result?.data?.requestId) {
                throw new Error(result?.message ?? 'Goal decision was rejected.');
            }
            if (conversationId.current === selected) {
                snapshotAcceptanceFloor.current = ++snapshotRequestOrder.current;
                setPendingGoalOpenRequest(null);
                if (result.data.goal) setGoal(result.data.goal as AiAgentGoal);
                await loadSnapshot(selected);
            }
            return true;
        } catch (reason) {
            if (conversationId.current === selected) {
                await loadSnapshot(selected);
                setError(reason instanceof Error ? reason.message : 'Goal decision failed.');
            }
            return false;
        } finally {
            setGoalOpenUpdating(false);
        }
    }, [deskId, pendingGoalOpenRequest, goalOpenUpdating, loadSnapshot]);

    const revokeCapabilityGrant = useCallback(async (grantId: string) => {
        if (sessionModeRef.current === 'saved_session') return false;
        const currentConversationId = conversationId.current;
        if (!currentConversationId || grantRevoking) return false;
        setGrantRevoking(grantId);
        setError(null);
        try {
            const response = await fetch('/api/my/ai-agent-session/capability-grant/revoke', {
                method: 'POST',
                credentials: 'include',
                headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
                body: JSON.stringify({
                    connection: deskId || undefined,
                    conversation: currentConversationId,
                    grantId,
                    reason: 'revoked_by_owner',
                }),
            });
            const result = response.ok ? await response.json() : null;
            if (!response.ok || !result?.success || !result?.data?.grantId) {
                throw new Error(result?.message ?? 'Capability grant revocation was rejected.');
            }
            await loadSnapshot(currentConversationId);
            return true;
        } catch (reason) {
            setError(reason instanceof Error ? reason.message : 'Capability grant revocation failed.');
            return false;
        } finally {
            setGrantRevoking(null);
        }
    }, [deskId, grantRevoking, loadSnapshot]);

    const cancelTask = useCallback(async (kind: 'command' | 'provider', taskId: string): Promise<void> => {
        if (sessionModeRef.current === 'saved_session') return;
        if (!conversationId.current || taskCancelling) throw new Error('Task cancellation is unavailable.');
        const currentConversationId = conversationId.current;
        setTaskCancelling(`${kind}:${taskId}`);
        try {
            if (kind === 'command') {
                const task = commandTasks.find(item => item.taskId === taskId);
                const session = snapshotWatermark.current?.conversationId === currentConversationId
                    ? snapshotWatermark.current.sessionId : null;
                if (!session || !task || !['running', 'outcome_unknown'].includes(task.state)) {
                    throw new Error('Task is no longer cancellable.');
                }
                const response = await fetch('/api/my/ai-agent-session/command/cancel', {
                    method: 'POST', credentials: 'include', headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ connection: deskId, session, exec_request_id: task.taskId,
                    execution_generation: task.executionGeneration,
                    }),
                });
                const body = await response.json();
                if (!response.ok || body.code !== deskErrorCodeEnum.SUCCESS || typeof body.data !== 'boolean')
                    throw new Error(body.message || 'Cancellation failed.');
            } else {
                const task = backgroundTasks.find(item => item.taskId === taskId);
                if (!task?.supportsCancel || !['running', 'outcome_unknown'].includes(task.state)) {
                    throw new Error('Task is no longer cancellable.');
                }
                const response = await fetch('/api/my/ai-agent-session/background-task/cancel', {
                    method: 'POST', credentials: 'include', headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ connection: deskId, conversation: currentConversationId,
                        taskId, requestId: v4(), reason: 'Cancelled by the conversation owner.' }),
                });
                const body = await response.json();
                if (!response.ok || body.code !== deskErrorCodeEnum.SUCCESS) throw new Error(body.message || 'Cancellation failed.');
            }
            if (conversationId.current === currentConversationId) await loadSnapshot(currentConversationId);
        } finally {
            setTaskCancelling((current) => current === taskId ? null : current);
        }
    }, [backgroundTasks, commandTasks, deskId, loadSnapshot, taskCancelling]);

    const submitStop = useCallback(async (selection: NonNullable<typeof stopConfirmation>,
        choice: AiAgentStopControl['subagent_choice']) => {
        if (sessionModeRef.current === 'saved_session') return false;
        if (stopPending.current || conversationId.current !== selection.conversation) return false;
        const epoch = snapshotEpoch.current;
        const operation = {};
        stopOperation.current = operation;
        const isCurrent = () => stopOperation.current === operation && snapshotEpoch.current === epoch
            && conversationId.current === selection.conversation;
        const control: AiAgentStopControl = {
            client_request_id: v4(), expected_input_revision: selection.inputRevision,
            expected_control_revision: selection.controlRevision, subagent_choice: choice,
        };
        stopPending.current = true;
        stoppingRequest.current = activeRequest.current ?? snapshotActiveRequest.current;
        setStopping(true);
        const controller = new AbortController();
        const timer = window.setTimeout(() => controller.abort(), 15_000);
        try {
            const response = await fetch('/api/my/ai-agent-session/stop', {
                method: 'POST', credentials: 'include', signal: controller.signal,
                headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
                body: JSON.stringify({ connection: deskId || undefined, conversation: selection.conversation,
                    session: selection.session, control }),
            });
            const result = await response.json();
            if (!isCurrent()) return false;
            if (!response.ok || result.code !== deskErrorCodeEnum.SUCCESS || !result.data) {
                throw new Error(result.message || translate.current('pages.aiAgent.stopFailed'));
            }
            activeRequest.current = null;
            snapshotActiveRequest.current = null;
            activeRequestAck.current = null;
            setRemoteActive(false);
            setMainStopped(true);
            resetDraftStream();
            setStatus('cancelled');
            setStopConfirmation(null);
            await loadSnapshot(selection.conversation);
            return true;
        } catch (reason) {
            if (!isCurrent()) return false;
            // A lost reply may follow a committed stop. Refresh facts once;
            // never automatically repeat an owner control mutation.
            await loadSnapshot(selection.conversation);
            if (isCurrent()) setError(reason instanceof Error ? reason.message
                : translate.current('pages.aiAgent.stopFailed'));
            return false;
        } finally {
            window.clearTimeout(timer);
            if (isCurrent()) clearStopping(true);
        }
    }, [deskId, loadSnapshot, clearStopping, resetDraftStream]);

    const stop = useCallback(() => {
        if (sessionModeRef.current === 'saved_session') return;
        const watermark = snapshotWatermark.current;
        const selected = conversationId.current;
        if (!selected || !watermark || watermark.conversationId !== selected || stopPending.current
            || !Number.isSafeInteger(watermark.inputRevision) || !Number.isSafeInteger(watermark.controlRevision)) return;
        const selection = { session: watermark.sessionId, conversation: selected,
            inputRevision: watermark.inputRevision!, controlRevision: watermark.controlRevision };
        // Stopping asks whether the subagents stop too.
        if (subagents.subagents.length > 0) {
            setStopConfirmation(selection);
        } else {
            void submitStop(selection, null);
        }
    }, [subagents, submitStop]);

    const confirmStop = useCallback((includeSubagents: boolean) => stopConfirmation
        ? submitStop(stopConfirmation, includeSubagents ? 'include_sub_agents' : 'main_only')
        : Promise.resolve(false), [stopConfirmation, submitStop]);

    const reset = useCallback((temporary = false, preserveStoredConversation = false) => {
        sessionModeRef.current = 'conversation';
        setReadOnlySessionId(null);
        temporaryConversationRef.current = temporary;
        setTemporaryConversation(temporary);
        clearDeliveryRetry();
        pendingDelivery.current = null;
        deliveryFailure.current = null;
        suppressedTerminalErrorRef.current = null;
        setDeliveryState(null);
        setAcceptedInput(null);
        removeSentInputs(() => true);
        activeRequest.current = null;
        snapshotActiveRequest.current = null;
        answeredTurnRef.current = null;
        clearStopping(true);
        contextRequest.current = null;
        if (contextTimer.current !== null) window.clearTimeout(contextTimer.current);
        contextTimer.current = null;
        snapshotEpoch.current += 1;
        snapshotWatermark.current = null;
        safetyRetractionWatermarkRef.current += 1;
        observedPendingSafetyIdsRef.current.clear();
        setPendingSafetyReview(false);
        queuedSession.current = null;
        queueStreamIds.current.clear();
        resetSteering();
        setRequestQueue(null);
        historyWindow.current = null;
        olderRequest.current = null;
        setContextCompressing(false);
        conversationId.current = null;
        conversationKey.current = `new:${++conversationKeySeq.current}`;
        lastSeq.current = -1;
        setMessages([]);
        setInteractiveId(null);
        withdrawn.current.clear();
        setTools([]);
        setDraft(null);
        resetDraftStream();
        setStatus('idle');
        setError(null);
        setHydrating(false);
        setHistoryRestoreFailed(false);
        setAttachments([]);
        setFileScope({ revision: 0, directories: [] });
        setDeviceAliases(EMPTY_DEVICE_ALIASES);
        setDirectoryError(null);
        directorySelectors.current = null;
        setVisualEvidence([]);
        setDocumentPreviews([]);
        setContextUsage(null);
        setContextNotices([]);
        setRemoteActive(false);
        setContextUpdating(false);
        setTaskStatusProjection(null);
        setGoal(null);
        setPendingGoalOpenRequest(null);
        setApprovalDelegation(null);
        setApprovalModelReadiness(null);
        setSkillProposals([]);
        setDecisionPause(null);
        setApprovalInitializing(false);
        setApprovalInitializationFailed(false);
        approvalInitializationAttempt.current = null;
        approvalContextRequest.current = null;
        setPermissionRequests([]);
        setBackgroundTasks([]);
        setCommandTasks([]);
        setSubagents({ subagents: [], parent_session_id: null, subagent_id: null });
        setMainStopped(false);
        setStopConfirmation(null);
        setCapabilityGrants([]);
        setOutcomeDisposing(false);
        setPermissionUpdating(false);
        setGrantRevoking(null);
        setPendingInputCount(0);
        setMessagePage({ hasMore: false, nextBeforeMessageId: null });
        setLoadingOlderMessages(false);
        if (!preserveStoredConversation) {
            try {
                localStorage.removeItem(storageKey(conversationStorageScope));
            } catch {
                // Nothing else to clear.
            }
        }
    }, [clearDeliveryRetry, conversationStorageScope, deskId, removeSentInputs, resetDraftStream, resetSteering, sendMessage]);

    const forgetConversation = useCallback((id: string | null, sessionId?: string | null) => {
        if (id) forgetInputIdentities(conversationStorageScope, id);
        const matchesSaved = sessionModeRef.current === 'saved_session'
            && Boolean(sessionId)
            && (conversationId.current === sessionId || snapshotWatermark.current?.sessionId === sessionId);
        if ((!id || conversationId.current !== id) && !matchesSaved) return false;
        reset();
        return true;
    }, [conversationStorageScope, reset]);

    const selectSavedSession = useCallback((sessionId: string) => {
        if (!sessionId || contextUpdating || permissionUpdating
            || grantRevoking || hydrating) return false;
        reset(false, true);
        sessionModeRef.current = 'saved_session';
        setReadOnlySessionId(sessionId);
        conversationId.current = sessionId;
        conversationKey.current = `saved:${sessionId}`;
        void loadSnapshot(sessionId, true, true);
        return true;
    }, [contextUpdating, permissionUpdating, grantRevoking, hydrating, reset, loadSnapshot]);

    useEffect(() => {
        if (!readOnlySessionId || !remoteActive) return;
        const timer = window.setInterval(() => {
            if (sessionModeRef.current === 'saved_session' && conversationId.current === readOnlySessionId) {
                void loadSnapshot(readOnlySessionId);
            }
        }, 2500);
        return () => window.clearInterval(timer);
    }, [readOnlySessionId, remoteActive, loadSnapshot]);

    const selectConversation = useCallback((id: string) => {
        // Navigation must never cancel a turn or race an in-flight decision.
        if (!id || contextUpdating || permissionUpdating
            || grantRevoking || hydrating) return false;
        reset();
        conversationId.current = id;
        conversationKey.current = id;
        try {
            localStorage.setItem(storageKey(conversationStorageScope), id);
        } catch { /* Continuation still works without local storage. */ }
        restoreInputs();
        void loadSnapshot(id, true, true);
        void loadRequestQueue(id);
        return true;
    }, [remoteActive, contextUpdating, permissionUpdating, grantRevoking,
        hydrating, reset, conversationStorageScope, loadRequestQueue, loadSnapshot, restoreInputs]);

    const refreshSnapshot = useCallback(() => {
        const id = conversationId.current;
        if (!id) return;
        if (sessionModeRef.current !== 'saved_session' && historyRestoreFailed && deskId && !initialConversationId && !queueOnly && !snapshotWatermark.current) {
            void restoreCachedDevice(id);
        } else void loadSnapshot(id);
    }, [deskId, historyRestoreFailed, initialConversationId, loadSnapshot, queueOnly, restoreCachedDevice]);

    const resumeQueue = useCallback(async () => {
        if (sessionModeRef.current === 'saved_session') return;
        const view = snapshotWatermark.current;
        if (!view || conversationId.current !== view.conversationId || resumingQueue || stopPending.current) return;
        const epoch = snapshotEpoch.current;
        setResumingQueue(true);
        try {
            const response = await fetch(`${REQUEST_QUEUE_PATH}/resume`, {
                method: 'POST', credentials: 'include',
                headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
                body: JSON.stringify({ session: view.sessionId, expectedControlRevision: view.controlRevision }),
                signal: AbortSignal.timeout(SNAPSHOT_TIMEOUT_MS),
            });
            const body = response.ok ? await response.json() : null;
            if (conversationId.current !== view.conversationId || epoch !== snapshotEpoch.current) return;
            await loadSnapshot(view.conversationId);
            if (body?.success !== true && conversationId.current === view.conversationId && epoch === snapshotEpoch.current) {
                setError(agentErrorMessage(translate.current, body?.code, body?.message,
                    translate.current('pages.aiAgent.resumeQueueFailed')));
            }
        } catch {
            if (conversationId.current === view.conversationId && epoch === snapshotEpoch.current) {
                setError(translate.current('pages.aiAgent.resumeQueueFailed'));
            }
        } finally {
            setResumingQueue(false);
        }
    }, [loadSnapshot, resumingQueue]);

    // Each input shows once: saved messages first, then this page's sends,
    // then receipts that carry the text of inputs sent elsewhere.
    const currentConversation = conversationId.current;
    const { conversationMessages, queuedMessages } = useMemo(() => {
        // A workbench root has no conversation of its own to place inputs in.
        if (queueOnly) return { conversationMessages: messages, queuedMessages: [] };
        const visibleQueue = requestQueue?.conversation === currentConversation ? requestQueue.items : [];
        const unsavedInputs = sentInputView.filter(item => item.conversation === currentConversation
            && !messages.some(message => message.id === item.id));
        const idle = unsavedInputs.filter(item => !item.busy).sort((a, b) =>
            (a.inputRevision ?? Number.MAX_SAFE_INTEGER) - (b.inputRevision ?? Number.MAX_SAFE_INTEGER));
        const queued = [
            ...unsavedInputs.filter(item => item.busy).flatMap(item => {
                const receipt = visibleQueue.find(receipt => receipt.clientMessageId === item.id);
                if (receipt && !isWaitingReceipt(receipt.state)) return [];
                const message: AiAgentQueuedMessage = { id: item.id, text: item.question,
                    requestId: receipt?.requestId ?? item.requestId ?? null,
                    state: receipt ? receipt.state as 'queued' | 'activated' : item.requestId ? 'queued' : null };
                // An input without a receipt yet was accepted after every shown one.
                return [{ message, order: receipt?.acceptedAtMs ?? Number.MAX_SAFE_INTEGER }];
            }),
            ...visibleQueue.filter(receipt => receipt.question != null && isWaitingReceipt(receipt.state)
                && !sentInputView.some(item => item.id === receipt.clientMessageId)
                && !messages.some(message => message.id === receipt.clientMessageId))
                .map(receipt => ({ order: receipt.acceptedAtMs, message: { id: receipt.clientMessageId, text: receipt.question!,
                    requestId: receipt.requestId, state: receipt.state as 'queued' | 'activated' } satisfies AiAgentQueuedMessage })),
        ].sort((left, right) => left.order - right.order).map(entry => entry.message);
        return {
            conversationMessages: idle.length ? [...messages, ...idle.map((item): AiAgentMessage => ({
                id: item.id,
                role: 'user',
                text: item.question,
                ...(item.uploads?.length ? { uploads: item.uploads } : {}),
                ...(item.deviceUploads?.length ? { deviceUploads: item.deviceUploads } : {}),
            }))] : messages,
            queuedMessages: queued,
        };
    }, [currentConversation, messages, queueOnly, requestQueue, sentInputView]);

    return {
        temporaryConversation,
        readOnlySession: Boolean(readOnlySessionId),
        conversationId: conversationId.current,
        conversationKey: conversationKey.current,
        ensureConversation,
        sessionId: snapshotWatermark.current?.conversationId === conversationId.current ? snapshotWatermark.current.sessionId : undefined,
        inputRevision: snapshotWatermark.current?.conversationId === conversationId.current ? snapshotWatermark.current.inputRevision : undefined,
        controlRevision: snapshotWatermark.current?.conversationId === conversationId.current ? snapshotWatermark.current.controlRevision : undefined,
        selectConversation,
        selectSavedSession,
        forgetConversation,
        contextUsage,
        contextNotices,
        messages: conversationMessages,
        queuedMessages,
        steerTarget,
        steerWaiting,
        promotions,
        steerQueuedRequest,
        recoveringInput,
        checkingInputs,
        retryingLookup: checkingInputs && retryingLookup,
        stopCheckingInputs,
        steerableRequests: new Set(requestQueue?.items.filter(item => item.canSteer && item.state === 'queued')
            .map(item => item.requestId)),
        tools,
        draft,
        preview,
        interactiveId: deliveryState || sentInputView.some(input => input.conversation === currentConversation)
            || (requestQueue?.conversation === currentConversation && requestQueue.items.some(item => isWaitingReceipt(item.state)))
            ? null : interactiveId,
        partial,
        reasoningPartial,
        isReasoningStreaming: draftState.kind === 'streaming' && !!reasoningPartial && !partial && !preview?.parts.length,
        draftState,
        status,
        error: historyRestoreFailed ? 'history_restore_failed' : error ?? directoryError,
        historyRestoreFailed,
        pendingSafetyReview,
        attachments,
        fileScope,
        deviceAliases,
        updateDirectory,
        visualEvidence,
        documentPreviews,
        requestDocumentPreviewPage,
        hydrating,
        contextUpdating,
        approvalInitializing,
        approvalInitializationFailed,
        initializeApprovalConversation,
        taskStatusProjection,
        goal,
        goalUpdating,
        controlGoal,
        pendingGoalOpenRequest,
        goalOpenUpdating,
        decideGoalOpen,
        approvalDelegation,
        approvalModelReadiness,
        skillProposals,
        decisionPause,
        approvalUpdating,
        setAutomaticApproval,
        permissionRequests,
        backgroundTasks,
        commandTasks,
        subagents,
        mainStopped,
        refreshSnapshot,
        taskCancelling,
        cancelTask,
        capabilityGrants,
        permissionUpdating,
        grantRevoking,
        pendingInputCount: pendingInputCount
            + (requestQueue?.conversation === conversationId.current ? requestQueue.items.filter(item => item.state === 'queued').length : 0),
        failedRequests: requestQueue?.conversation === conversationId.current
            ? requestQueue.items.filter(item => item.state === 'failed') : [],
        // A send shows as queued from its queued event, before any receipt read
        // returns; a throttled background tab may first read it as failed.
        waitingRequestIds: [...new Set([
            ...queuedMessages.flatMap(item => item.requestId ? [item.requestId] : []),
            ...(requestQueue?.conversation === conversationId.current
                ? requestQueue.items.filter(item => isWaitingReceipt(item.state)).map(item => item.requestId) : []),
        ])],
        cancelQueuedRequest,
        resumeQueue,
        resumingQueue,
        hasMoreMessages: messagePage.hasMore,
        loadingOlderMessages,
        sessionTarget,
        sessionTargets,
        sessionTargetReady,
        sessionTargetResolving,
        stop,
        stopping,
        stopConfirmation,
        dismissStopConfirmation: () => { if (!stopPending.current) setStopConfirmation(null); },
        confirmStop,
        canStop: !hydrating && !!snapshotWatermark.current && (!!decisionPause?.ownerQuestion || remoteActive || !!(activeRequest.current ?? snapshotActiveRequest.current)
            || subagents.subagents.some(subagent => subagent.unfinished_tasks > 0)
            // A running background service is stopped on its own; the main stop leaves it running.
            || commandTasks.some(task => task.state === 'running' && !task.runInBackground)
            || backgroundTasks.some(task => task.state === 'running')
            || (!mainStopped && !!goal && ['queued', 'running', 'waiting_approval', 'waiting_work', 'waiting_device', 'waiting_model'].includes(goal.state))),
        turnRunning: activeRequest.current !== null || remoteActive,
        contextCompressing: contextCompressing && (activeRequest.current !== null || remoteActive),
        revealMessage,
        running: activeRequest.current !== null || remoteActive || deliveryState === 'sending'
            || contextUpdating || approvalInitializing || permissionUpdating || outcomeDisposing,
        start,
        deliveryState,
        acceptedInput,
        updateContext,
        attachWindow,
        detachAttachment,
        decidePermission,
        decidePermissionItems,
        browserConnectionId,
        runId: snapshotWatermark.current?.sessionId ?? null,
        revokeCapabilityGrant,
        loadOlderMessages,
        selectSessionTarget,
        reset,
    };
}
