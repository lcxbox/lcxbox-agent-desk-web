import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import {
    AlertTriangle,
    Crop,
    Eye,
    ListTree,
    Loader2,
    Maximize2,
    Mic,
    MicOff,
    Minimize2,
    Pause,
    Play,
    Square,
    Volume2,
    VolumeX,
    X,
} from 'lucide-react';
import { agentErrorMessage } from '@/lib/agent-error-i18n';
import { MarkdownContent } from '@/components/markdown-content';
import { Button } from '@/components/ui/button';
import { SelectItem } from '@/components/ui/select';
import { SelectField } from '@/components/ui/select-field';
import { Switch } from '@/components/ui/switch';
import { Textarea } from '@/components/ui/textarea';
import {
    cancelObservationTts,
    fetchCapabilities,
    fetchCollaborationSessionSnapshot,
    initCollaborationSession,
    issueTtsTicket,
    renewObservation,
    startObservation,
    stopObservation,
    stripCollaborationMeta,
    submitObservationFrame,
    transcribeUtterance,
    updateCollaborationScope,
    type CollaborationAiAgentAsk,
    type CollaborationApprovalMode,
    type CollaborationAskContext,
    type CollaborationExecutionScope,
    type CollaborationInputKind,
    type CollaborationSnapshotMessage,
    type DesktopAssistanceCapabilities,
    type DesktopAssistanceMode,
    type DesktopAssistanceSessionView,
    type DesktopAssistanceTrigger,
} from './api';
import type { AiAgentEvent } from '../ai-agent-event';
import {
    isValidFocusRegion,
    type CaptureGeneration,
    type DesktopAssistanceAnnotation,
    type DesktopAssistanceFocusRegion,
} from './annotation-state';
import { RemoteFrameMonitor } from './frame-capture';
import { ResumablePauseController } from './resumable-pause';
import { DesktopDictationController, DesktopTtsPlayer } from './voice';

const DOUBLE_ESC_WINDOW_MS = 600;

function makeId(prefix: string): string {
    const suffix = typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
        ? crypto.randomUUID()
        : `${Date.now()}-${Math.random().toString(16).slice(2)}`;
    return `${prefix}-${suffix}`;
}

type PanelProps = {
    active: boolean;
    deviceId: string;
    controllerConnectionId: string | null;
    connectionEpoch: string | null;
    captureTargetKey?: string | null;
    videoRef: React.RefObject<HTMLVideoElement | null>;
    remoteStream: MediaStream | null;
    isConnected: boolean;
    isRtcConnected: boolean;
    remoteMicActive: boolean;
    orgId?: number;
    focusRegion?: DesktopAssistanceFocusRegion | null;
    circleToAskActive?: boolean;
    activeAnnotationOrder?: number | null;
    paused?: boolean;
    onPausedChange?: (paused: boolean) => void;
    onStatusSnapshot?: (snapshot: { active: boolean; remainingSecs: number }) => void;
    minimized?: boolean;
    onMinimizedChange?: (minimized: boolean) => void;
    onCircleToAskToggle?: (active: boolean) => void;
    onClearFocusRegion?: () => void;
    onActiveAnnotationOrderChange?: (order: number | null) => void;
    onAnnotationsChange?: (annotations: DesktopAssistanceAnnotation[]) => void;
    onStopFailed?: (message: string) => void;
    onInspectSession?: (sessionId: string) => void;
    sendCollaborationAsk?: (ask: CollaborationAiAgentAsk, requestId?: string) => string;
    subscribeAiAgentEvent?: (
        handler: (event: AiAgentEvent, conversationId?: string | null) => void,
    ) => () => void;
};

type ToolChip = {
    callId: string;
    name: string;
    status: keyof typeof toolStatusKeys;
    inferred?: boolean;
};

const toolStatusKeys = {
    running: 'pages.desktopAssist.toolRunning',
    succeeded: 'pages.desktopAssist.toolSucceeded',
    failed: 'pages.desktopAssist.toolFailed',
    unverified: 'pages.aiAgent.toolStatus.unverified',
    partial: 'pages.aiAgent.toolStatus.partial',
    unknown: 'pages.aiAgent.toolStatus.unknown',
    created_without_access: 'pages.aiAgent.toolStatus.created_without_access',
} as const;

function toolChipStatus(status?: string | null, ok?: boolean | null): ToolChip['status'] {
    if (status === 'unverified' || status === 'partial' || status === 'unknown' || status === 'created_without_access') return status;
    if (status === 'running' || status === 'waiting') return 'running';
    return status === 'completed' || (status == null && ok === true) ? 'succeeded' : 'failed';
}

// Approval can move execution to a new stream. Restore missing calls in snapshot
// order, retaining live events that have not reached the snapshot yet.
function reconcileToolChips(chips: ToolChip[], messages: CollaborationSnapshotMessage[]): ToolChip[] {
    const names = new Map<string, string>();
    const outcomes = new Map<string, Pick<ToolChip, 'status' | 'inferred'>>();
    for (const message of messages) {
        if (message.role === 'assistant') {
            for (const call of message.toolCalls ?? []) names.set(call.id, call.name);
        }
        const { toolCallId, toolStatus, toolOk } = message;
        if (!toolCallId || toolStatus === 'running' || toolStatus === 'waiting') continue;
        if (toolStatus == null && toolOk == null) continue;
        outcomes.set(toolCallId, { status: toolChipStatus(toolStatus, toolOk), inferred: toolStatus == null });
    }
    const live = new Map(chips.map(chip => [chip.callId, chip]));
    for (const chip of chips) {
        if (!names.has(chip.callId)) names.set(chip.callId, chip.name);
    }
    const merged: ToolChip[] = [];
    for (const [callId, name] of names) {
        const chip = live.get(callId);
        const outcome = outcomes.get(callId);
        if (outcome && (!chip || chip.status === 'running' || (chip.inferred && !outcome.inferred))) {
            merged.push({ callId, name, ...outcome });
        } else if (chip) {
            merged.push(chip.name === name ? chip : { ...chip, name });
        }
    }
    return merged.length === chips.length && merged.every((chip, i) => chip === chips[i]) ? chips : merged;
}

type AnswerEntry = {
    id: string;
    requestId: string;
    signalingRequestId?: string;
    inputKind: CollaborationInputKind;
    prompt: string;
    answer: string;
    status: 'running' | 'completed' | 'failed' | 'cancelled';
    question?: 'pending' | 'resuming';
    toolCalls: ToolChip[];
    annotations: DesktopAssistanceAnnotation[];
    frameSeq: number;
    createdAtMs: number;
    pendingReview?: boolean;
};

type ActiveTurn = {
    entryId: string;
    requestId: string;
    signalingRequestId?: string;
    mainRequestId?: string;
    linkedRequestIds: Set<string>;
    observationId: string;
    playGeneration: number;
    ttsTicket?: string;
    ttsStarted: boolean;
    sentenceBuffer: string;
    sentenceSeq: number;
    turnId?: string;
    completed: boolean;
};

const SENTENCE_END_RE = /[。！？.!?\n]+/;

function extractCompletedSentences(buffer: string): { sentences: string[]; rest: string } {
    const sentences: string[] = [];
    let remaining = buffer;
    while (remaining.length > 0) {
        const match = SENTENCE_END_RE.exec(remaining);
        if (!match) break;
        const cut = match.index + match[0].length;
        const sentence = remaining.slice(0, cut).trim();
        if (sentence) sentences.push(sentence);
        remaining = remaining.slice(cut);
    }
    return { sentences, rest: remaining };
}

export function DesktopAssistancePanel({
    active,
    deviceId,
    controllerConnectionId,
    connectionEpoch,
    captureTargetKey = null,
    videoRef,
    remoteStream,
    isConnected,
    isRtcConnected,
    remoteMicActive,
    orgId,
    focusRegion = null,
    circleToAskActive = false,
    activeAnnotationOrder = null,
    paused: controlledPaused,
    onPausedChange,
    onStatusSnapshot,
    minimized = false,
    onMinimizedChange,
    onCircleToAskToggle,
    onClearFocusRegion,
    onActiveAnnotationOrderChange,
    onAnnotationsChange,
    onStopFailed,
    onInspectSession,
    sendCollaborationAsk,
    subscribeAiAgentEvent,
}: PanelProps) {
    const { t } = useTranslation();
    const [caps, setCaps] = useState<DesktopAssistanceCapabilities | null>(null);
    const [prompt, setPrompt] = useState('');
    const [continuousObserve, setContinuousObserve] = useState(false);
    const [session, setSession] = useState<DesktopAssistanceSessionView | null>(null);
    const [rootConversationId, setRootConversationId] = useState<string | null>(null);
    const [modeRevision, setModeRevision] = useState<number>(1);
    const [approvalMode, setApprovalMode] = useState<CollaborationApprovalMode>('no_review');
    const [executionScope, setExecutionScope] = useState<CollaborationExecutionScope>('executable');
    const [confirmed, setConfirmed] = useState(false);
    const [noReviewConfirmId, setNoReviewConfirmId] = useState<string | null>(null);
    const [internalPaused, setInternalPaused] = useState(false);
    const paused = controlledPaused ?? internalPaused;
    const setPaused = useCallback((next: boolean) => {
        setInternalPaused(next);
        onPausedChange?.(next);
    }, [onPausedChange]);
    const [renewFailed, setRenewFailed] = useState(false);
    const [answers, setAnswers] = useState<AnswerEntry[]>([]);
    const hasPendingReview = answers.some(item => item.pendingReview);
    const [annotationsOn, setAnnotationsOn] = useState(true);
    const [hasAnnotations, setHasAnnotations] = useState(false);
    const [dictationOn, setDictationOn] = useState(false);
    const [ttsOn, setTtsOn] = useState(false);
    const [turnTaking, setTurnTaking] = useState(false);
    const [resumablePause, setResumablePause] = useState(false);
    const [autoFollowUpAck, setAutoFollowUpAck] = useState(false);
    const [isPlaying, setIsPlaying] = useState(false);
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const [notice, setNotice] = useState<string | null>(null);
    const [remainingSecs, setRemainingSecs] = useState<number>(0);

    const monitorRef = useRef<RemoteFrameMonitor | null>(null);
    const dictationRef = useRef<DesktopDictationController | null>(null);
    const playerRef = useRef<DesktopTtsPlayer | null>(null);
    const sessionRef = useRef<DesktopAssistanceSessionView | null>(null);
    const rootConvIdRef = useRef<string | null>(null);
    const modeRevRef = useRef<number>(1);
    const approvalModeRef = useRef<CollaborationApprovalMode>('no_review');
    const executionScopeRef = useRef<CollaborationExecutionScope>('executable');
    const noReviewConfirmIdRef = useRef<string | null>(null);
    const pausedResumeScopeRef = useRef<CollaborationExecutionScope | null>(null);
    const scopeQueueRef = useRef<Promise<void>>(Promise.resolve());
    const pausedRef = useRef(false);
    const lastEscAtRef = useRef(0);
    const renewTimerRef = useRef<number | null>(null);
    const countdownTimerRef = useRef<number | null>(null);
    const changeFlushTimerRef = useRef<number | null>(null);
    const startSeqRef = useRef(0);
    const obsRunIdRef = useRef(0);
    const frameAbortRef = useRef<AbortController | null>(null);
    const captureTargetKeyRef = useRef(captureTargetKey ?? deviceId);
    const frameSeqRef = useRef(0);
    const inputVersionRef = useRef(1);
    const inFlightRef = useRef(false);
    const lastSentAtRef = useRef(0);
    const pendingChangeRef = useRef(false);
    const pendingFollowUpRef = useRef<{ utteranceId?: string; promptOverride?: string } | null>(null);
    const ttsOnRef = useRef(false);
    const dictationOnRef = useRef(false);
    const turnTakingRef = useRef(false);
    const resumablePauseRef = useRef(false);
    const resumablePauseCtrlRef = useRef(new ResumablePauseController());
    const pauseSeqRef = useRef(0);
    const autoFollowUpAckRef = useRef(false);
    const annotationsOnRef = useRef(true);
    const contentDriftSeqRef = useRef(0);
    const activeGenRef = useRef<CaptureGeneration | null>(null);
    const focusRegionRef = useRef<DesktopAssistanceFocusRegion | null>(focusRegion);
    const onAnnotationsChangeRef = useRef(onAnnotationsChange);
    const onStopFailedRef = useRef(onStopFailed);
    const sendCollaborationAskRef = useRef(sendCollaborationAsk);
    const continuousObserveRef = useRef(false);
    const startingRef = useRef(false);
    const confirmedRef = useRef(false);
    const canRunRef = useRef(false);
    const activeTurnsRef = useRef(new Map<string, ActiveTurn>());
    const activeRequestIdRef = useRef<string | null>(null);
    const answersRef = useRef<AnswerEntry[]>([]);
    const lastWsEventAtRef = useRef(0);
    const turnActiveRef = useRef(false);
    const turnSafetyTimerRef = useRef<number | null>(null);
    const capsRef = useRef(caps);

    capsRef.current = caps;
    answersRef.current = answers;
    sessionRef.current = session;
    rootConvIdRef.current = rootConversationId;
    modeRevRef.current = modeRevision;
    approvalModeRef.current = approvalMode;
    executionScopeRef.current = executionScope;
    noReviewConfirmIdRef.current = noReviewConfirmId;
    pausedRef.current = paused;
    ttsOnRef.current = ttsOn;
    dictationOnRef.current = dictationOn;
    continuousObserveRef.current = continuousObserve;
    confirmedRef.current = confirmed;
    turnTakingRef.current = turnTaking;
    resumablePauseRef.current = resumablePause;
    autoFollowUpAckRef.current = autoFollowUpAck;
    annotationsOnRef.current = annotationsOn;
    captureTargetKeyRef.current = captureTargetKey ?? deviceId;
    focusRegionRef.current = focusRegion;
    onAnnotationsChangeRef.current = onAnnotationsChange;
    onStopFailedRef.current = onStopFailed;
    sendCollaborationAskRef.current = sendCollaborationAsk;

    const clearPendingReviewState = useCallback(() => {
        setAnswers(prev => prev.map(item => (item.pendingReview ? { ...item, pendingReview: false } : item)));
    }, []);

    const clearEntryPendingReview = useCallback((entryId: string) => {
        setAnswers(prev => {
            let changed = false;
            const next = prev.map(item => {
                if (item.id !== entryId || !item.pendingReview) return item;
                changed = true;
                return { ...item, pendingReview: false };
            });
            return changed ? next : prev;
        });
    }, []);

    const clearTurnSafetyTimer = useCallback(() => {
        if (turnSafetyTimerRef.current !== null) {
            window.clearTimeout(turnSafetyTimerRef.current);
            turnSafetyTimerRef.current = null;
        }
    }, []);

    const markActiveCollaborationTurnCancelled = useCallback(() => {
        const reqId = activeRequestIdRef.current;
        activeRequestIdRef.current = null;
        turnActiveRef.current = false;
        clearTurnSafetyTimer();
        if (!reqId) return;
        const turn = activeTurnsRef.current.get(reqId);
        if (turn && !turn.completed) {
            turn.completed = true;
            setAnswers(prev => prev.map(item => (
                item.requestId === reqId && item.status === 'running'
                    ? { ...item, status: 'cancelled' as const, pendingReview: false }
                    : item
            )));
        }
    }, [clearTurnSafetyTimer]);

    const pushCollaborationScope = useCallback((
        nextScope: CollaborationExecutionScope,
        opts?: {
            approvalMode?: CollaborationApprovalMode;
            confirmedNoReviewId?: string | null;
            after?: () => void;
        },
    ) => {
        if (!rootConvIdRef.current) {
            opts?.after?.();
            return Promise.resolve();
        }
        const myStartSeq = startSeqRef.current;
        const explicitMode = opts?.approvalMode;
        const confirmId = explicitMode === 'no_review'
            ? (opts?.confirmedNoReviewId ?? noReviewConfirmIdRef.current ?? undefined)
            : (explicitMode ? null : undefined);
        const task = scopeQueueRef.current.then(async () => {
            if (startSeqRef.current !== myStartSeq && nextScope !== 'explain_only') return;
            const currentRootId = rootConvIdRef.current;
            if (!currentRootId) return;
            try {
                const payload: Parameters<typeof updateCollaborationScope>[0] = {
                    root_conversation_id: currentRootId,
                    device_id: deviceId,
                    expected_mode_revision: modeRevRef.current,
                    execution_scope: nextScope,
                };
                if (explicitMode !== undefined) {
                    payload.approval_mode = explicitMode;
                    payload.confirmed_no_review_id = confirmId ?? null;
                }
                const updated = await updateCollaborationScope(payload);
                if (startSeqRef.current !== myStartSeq) return;
                setExecutionScope(updated.execution_scope);
                executionScopeRef.current = updated.execution_scope;
                setModeRevision(updated.mode_revision);
                modeRevRef.current = updated.mode_revision;
                opts?.after?.();
            } catch (err) {
                if (startSeqRef.current !== myStartSeq) return;
                setError(err instanceof Error ? err.message : String(err));
            }
        });
        scopeQueueRef.current = task;
        return task;
    }, [deviceId]);

    const clearAnnotations = useCallback(() => {
        activeGenRef.current = null;
        setHasAnnotations(false);
        onActiveAnnotationOrderChange?.(null);
        onAnnotationsChangeRef.current?.([]);
    }, [onActiveAnnotationOrderChange]);

    const clearChangeFlushTimer = useCallback(() => {
        if (changeFlushTimerRef.current !== null) {
            window.clearTimeout(changeFlushTimerRef.current);
            changeFlushTimerRef.current = null;
        }
    }, []);

    const teardown = useCallback((
        reason?: string,
        opts?: { keepPlayback?: boolean; preservePaused?: boolean },
    ) => {
        startSeqRef.current += 1;
        obsRunIdRef.current += 1;
        frameAbortRef.current?.abort();
        frameAbortRef.current = null;
        if (renewTimerRef.current !== null) {
            window.clearInterval(renewTimerRef.current);
            renewTimerRef.current = null;
        }
        if (countdownTimerRef.current !== null) {
            window.clearInterval(countdownTimerRef.current);
            countdownTimerRef.current = null;
        }
        clearChangeFlushTimer();
        clearTurnSafetyTimer();
        turnActiveRef.current = false;
        monitorRef.current?.detach();
        clearAnnotations();
        clearPendingReviewState();
        const activeTurn = activeRequestIdRef.current
            ? activeTurnsRef.current.get(activeRequestIdRef.current)
            : undefined;
        if (reason === 'user_stopped' || reason === 'double_esc_estop') {
            markActiveCollaborationTurnCancelled();
        }
        dictationRef.current?.stop();
        dictationRef.current = null;
        if (!opts?.keepPlayback || resumablePauseCtrlRef.current.isPaused) {
            pauseSeqRef.current += 1;
            resumablePauseCtrlRef.current.resetAll();
            playerRef.current?.stop(true);
            setIsPlaying(false);
        } else {
            resumablePauseCtrlRef.current.clear();
        }
        setDictationOn(false);
        setAutoFollowUpAck(false);
        autoFollowUpAckRef.current = false;
        inFlightRef.current = false;
        setBusy(false);
        pendingChangeRef.current = false;
        pendingFollowUpRef.current = null;
        if (!opts?.preservePaused) {
            pausedResumeScopeRef.current = null;
            setPaused(false);
            pausedRef.current = false;
        }
        const current = sessionRef.current;
        sessionRef.current = null;
        setSession(null);
        setRemainingSecs(0);
        if (current?.status === 'active') {
            if (reason !== 'completed' && !opts?.keepPlayback && activeTurn && activeTurn.playGeneration > 0) {
                void cancelObservationTts(
                    current.observation_id,
                    activeTurn.playGeneration,
                    activeTurn.entryId,
                ).catch(() => {});
            }
            void stopObservation(current.observation_id, reason).catch(() => {
                const msg = t('pages.desktopAssist.handoffStopFailed');
                setError(msg);
                onStopFailedRef.current?.(msg);
            });
        }
    }, [clearAnnotations, clearChangeFlushTimer, clearPendingReviewState, markActiveCollaborationTurnCancelled, setPaused, t]);

    const prevPausedRef = useRef(paused);
    const handleEmergencyStop = useCallback(() => {
        prevPausedRef.current = true;
        setPaused(true);
        pausedRef.current = true;
        teardown('double_esc_estop', { preservePaused: true });
        onCircleToAskToggle?.(false);
        setNotice(t('pages.desktopAssist.eStopTriggered'));
    }, [onCircleToAskToggle, setPaused, t, teardown]);

    // Global double-Esc emergency stop while panel is active.
    useEffect(() => {
        if (!active) return;
        const onKeyDown = (event: KeyboardEvent) => {
            if (event.key !== 'Escape') return;
            const now = Date.now();
            if (now - lastEscAtRef.current <= DOUBLE_ESC_WINDOW_MS) {
                lastEscAtRef.current = 0;
                handleEmergencyStop();
            } else {
                lastEscAtRef.current = now;
            }
        };
        window.addEventListener('keydown', onKeyDown);
        return () => window.removeEventListener('keydown', onKeyDown);
    }, [active, handleEmergencyStop]);

    // Load capabilities when the tab becomes active.
    useEffect(() => {
        if (!active || orgId != null) return;
        const ctrl = new AbortController();
        void fetchCapabilities(ctrl.signal)
            .then(setCaps)
            .catch(err => {
                if (!ctrl.signal.aborted) setError(err instanceof Error ? err.message : String(err));
            });
        return () => ctrl.abort();
    }, [active, orgId]);

    // Immediate teardown when connection drops, epoch changes, or component becomes inactive.
    // Note: minimizing to the floating capsule keeps `active === true` so observation stays alive.
    useEffect(() => {
        if (!active || !isConnected || !isRtcConnected || !connectionEpoch || !controllerConnectionId || orgId != null) {
            teardown('context_inactive');
            return;
        }
        const onVisibility = () => {
            if (document.visibilityState !== 'visible') {
                teardown('page_hidden');
            }
        };
        document.addEventListener('visibilitychange', onVisibility);
        return () => {
            document.removeEventListener('visibilitychange', onVisibility);
        };
    }, [active, isConnected, isRtcConnected, connectionEpoch, controllerConnectionId, orgId, teardown]);

    useEffect(() => {
        if (activeGenRef.current && activeGenRef.current.captureTargetKey !== (captureTargetKey ?? deviceId)) {
            monitorRef.current?.markSourceChanged();
            clearAnnotations();
        }
    }, [captureTargetKey, deviceId, clearAnnotations]);

    useEffect(() => {
        if (!annotationsOn) clearAnnotations();
    }, [annotationsOn, clearAnnotations]);

    useEffect(() => {
        onStatusSnapshot?.({
            active: session?.status === 'active',
            remainingSecs,
        });
    }, [onStatusSnapshot, remainingSecs, session?.status]);

    useEffect(() => () => teardown('unmount'), [teardown]);

    const handlePrematureDisconnect = useCallback(() => {
        clearPendingReviewState();
        setNotice(t('pages.desktopAssist.pendingReviewCleared'));
    }, [clearPendingReviewState, t]);

    const ensurePlayer = useCallback(() => {
        if (!playerRef.current) {
            playerRef.current = new DesktopTtsPlayer(
                playing => {
                    setIsPlaying(playing);
                    if (!playing && turnTakingRef.current && dictationOnRef.current && sessionRef.current?.status === 'active') {
                        void startDictation(true);
                    }
                },
                handlePrematureDisconnect,
            );
        }
        return playerRef.current;
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [handlePrematureDisconnect]);

    const sendFrame = useCallback(async (
        current: DesktopAssistanceSessionView,
        trigger: DesktopAssistanceTrigger,
        opts?: { promptOverride?: string; utteranceId?: string; inputKind?: CollaborationInputKind },
    ) => {
        if (!controllerConnectionId || !connectionEpoch || pausedRef.current) return;
        const inputKind: CollaborationInputKind = opts?.inputKind
            ?? (trigger === 'initial'
                ? 'owner_new_request'
                : trigger === 'follow_up'
                    ? 'owner_follow_up'
                    : 'auto_observation_update');
        if (
            inFlightRef.current
            || (trigger === 'change' && (resumablePauseCtrlRef.current.isPaused || turnActiveRef.current))
        ) {
            if (trigger === 'change') {
                pendingChangeRef.current = true;
            } else if (trigger === 'follow_up') {
                pendingFollowUpRef.current = {
                    utteranceId: opts?.utteranceId,
                    promptOverride: opts?.promptOverride,
                };
            }
            return;
        }
        const minGapMs = (caps?.min_image_interval_secs ?? 5) * 1000;
        const elapsedMs = Date.now() - lastSentAtRef.current;
        if (trigger === 'change' && elapsedMs < minGapMs) {
            pendingChangeRef.current = true;
            if (changeFlushTimerRef.current === null) {
                changeFlushTimerRef.current = window.setTimeout(() => {
                    changeFlushTimerRef.current = null;
                    const cur = sessionRef.current;
                    if (
                        cur &&
                        cur.status === 'active' &&
                        cur.mode === 'continuous_observe' &&
                        !pausedRef.current &&
                        pendingChangeRef.current &&
                        !inFlightRef.current &&
                        !turnActiveRef.current
                    ) {
                        void sendFrame(cur, 'change');
                    }
                }, Math.max(50, minGapMs - elapsedMs));
            }
            return;
        }
        const captured = await monitorRef.current?.captureJpegBlob();
        if (!captured) {
            if (trigger === 'follow_up' || trigger === 'initial') {
                const draft = opts?.promptOverride ?? current.prompt;
                if (draft) {
                    setPrompt(prev => (prev.trim() ? prev : draft));
                }
            }
            setError(t('pages.desktopAssist.noVideoFrame'));
            return;
        }
        clearAnnotations();
        const myRunId = obsRunIdRef.current;
        const abortCtrl = new AbortController();
        frameAbortRef.current?.abort();
        frameAbortRef.current = abortCtrl;
        const requestAnnotations = annotationsOnRef.current && Boolean(caps?.annotations_supported);
        const activeFocus = isValidFocusRegion(focusRegionRef.current) ? focusRegionRef.current : null;
        const requestId = makeId('req');

        inFlightRef.current = true;
        if (trigger === 'change') {
            pendingChangeRef.current = false;
            clearChangeFlushTimer();
        }
        setBusy(true);
        setError(null);
        frameSeqRef.current += 1;
        lastSentAtRef.current = Date.now();
        let completedSession = false;
        const promptText = opts?.promptOverride ?? current.prompt;
        try {
            const resp = await submitObservationFrame(
                {
                    observation_id: current.observation_id,
                    request_id: requestId,
                    input_kind: inputKind,
                    controller_connection_id: controllerConnectionId,
                    connection_epoch: connectionEpoch,
                    frame_seq: frameSeqRef.current,
                    input_version: inputVersionRef.current,
                    trigger,
                    prompt_override: opts?.promptOverride,
                    utterance_id: opts?.utteranceId,
                    width: captured.width,
                    height: captured.height,
                    include_annotations: requestAnnotations,
                    user_focus_region: activeFocus,
                },
                captured.blob,
                abortCtrl.signal,
            );
            if (obsRunIdRef.current !== myRunId || sessionRef.current?.observation_id !== current.observation_id) return;

            if (resp.root_conversation_id) {
                setRootConversationId(resp.root_conversation_id);
                rootConvIdRef.current = resp.root_conversation_id;
            }
            const nextScope = resp.execution_scope ?? executionScope;
            if (resp.execution_scope) {
                setExecutionScope(resp.execution_scope);
                executionScopeRef.current = resp.execution_scope;
            }
            const nextModeRevision = typeof resp.mode_revision === 'number'
                ? resp.mode_revision
                : modeRevRef.current;
            if (typeof resp.mode_revision === 'number') {
                setModeRevision(resp.mode_revision);
                modeRevRef.current = resp.mode_revision;
            }

            const entryId = resp.frame_ref.frame_ref_id || resp.request_id;
            const wantsReview = approvalMode !== 'no_review' && nextScope === 'executable';
            const collaboration: CollaborationAskContext = {
                observation_id: current.observation_id,
                request_id: resp.request_id,
                input_kind: resp.input_kind,
                mode_revision: nextModeRevision,
                frame_ref_id: resp.frame_ref.frame_ref_id,
                ...(activeFocus ? { user_focus_region: activeFocus } : {}),
            };
            const askPayload: CollaborationAiAgentAsk = {
                conversation_id: rootConvIdRef.current ?? undefined,
                question: promptText,
                client_message_id: resp.request_id,
                client_timezone: Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC',
                selected_capability_ids: [],
                selected_attachment_ids: [],
                intent: { kind: 'queue' },
                collaboration,
            };

            const turnState: ActiveTurn = {
                entryId,
                requestId: resp.request_id,
                linkedRequestIds: new Set([resp.request_id]),
                observationId: current.observation_id,
                playGeneration: resp.play_generation,
                ttsStarted: false,
                sentenceBuffer: '',
                sentenceSeq: 0,
                completed: false,
            };
            activeTurnsRef.current.set(resp.request_id, turnState);
            activeRequestIdRef.current = resp.request_id;

            setAnswers(prev => [
                ...prev.slice(-19),
                {
                    id: entryId,
                    requestId: resp.request_id,
                    inputKind: resp.input_kind,
                    prompt: promptText,
                    answer: '',
                    status: 'running',
                    toolCalls: [],
                    annotations: [],
                    frameSeq: resp.frame_ref.frame_seq,
                    createdAtMs: Date.now(),
                    pendingReview: wantsReview,
                },
            ]);
            if (activeFocus && trigger !== 'change') {
                onClearFocusRegion?.();
            }

            if (sendCollaborationAskRef.current) {
                turnActiveRef.current = true;
                clearTurnSafetyTimer();
                turnSafetyTimerRef.current = window.setTimeout(() => {
                    turnSafetyTimerRef.current = null;
                    turnActiveRef.current = false;
                }, 90_000);
                const sentReqId = sendCollaborationAskRef.current(askPayload, resp.request_id);
                turnState.signalingRequestId = sentReqId;
                turnState.linkedRequestIds.add(sentReqId);
                setAnswers(prev => prev.map(item => (
                    item.id === entryId ? { ...item, signalingRequestId: sentReqId } : item
                )));
            }

            const updated: DesktopAssistanceSessionView = {
                ...current,
                remaining_images: resp.remaining_images,
                ...(typeof resp.expires_at_unix_ms === 'number'
                    ? { expires_at_unix_ms: resp.expires_at_unix_ms }
                    : {}),
                status: resp.completed ? 'completed' : 'active',
            };
            sessionRef.current = updated;
            setSession(updated);
            if (typeof resp.expires_at_unix_ms === 'number') {
                setRemainingSecs(Math.max(0, Math.ceil((resp.expires_at_unix_ms - Date.now()) / 1000)));
            }

            if (ttsOnRef.current && resp.tts_available && rootConvIdRef.current) {
                if (turnTakingRef.current && dictationOnRef.current) {
                    dictationRef.current?.stop();
                }
                const ticketResp = await issueTtsTicket(
                    {
                        observation_id: current.observation_id,
                        root_conversation_id: rootConvIdRef.current,
                        turn_id: resp.request_id,
                        message_id: entryId,
                        play_generation: resp.play_generation,
                    },
                    abortCtrl.signal,
                ).catch(() => null);
                if (obsRunIdRef.current !== myRunId) return;
                if (ticketResp) {
                    turnState.ttsTicket = ticketResp.ticket;
                }
            }
            if (resp.completed) {
                completedSession = true;
                teardown('completed', { keepPlayback: ttsOnRef.current && resp.tts_available });
            }
        } catch (err) {
            if (abortCtrl.signal.aborted || obsRunIdRef.current !== myRunId) {
                return;
            }
            // Retain owner draft on failure.
            if (trigger === 'follow_up' || trigger === 'initial') {
                setPrompt(prev => (prev.trim() ? prev : promptText));
            }
            clearPendingReviewState();
            setError(err instanceof Error ? err.message : String(err));
        } finally {
            if (frameAbortRef.current === abortCtrl) {
                frameAbortRef.current = null;
            }
            if (obsRunIdRef.current !== myRunId) {
                return;
            }
            inFlightRef.current = false;
            setBusy(false);
            if (!completedSession && !pausedRef.current && sessionRef.current?.status === 'active') {
                const nextFollowUp = pendingFollowUpRef.current;
                pendingFollowUpRef.current = null;
                if (nextFollowUp) {
                    inputVersionRef.current += 1;
                    void sendFrame(sessionRef.current, 'follow_up', {
                        ...nextFollowUp,
                        inputKind: 'owner_follow_up',
                    });
                } else if (
                    pendingChangeRef.current
                    && sessionRef.current.mode === 'continuous_observe'
                    && !turnActiveRef.current
                ) {
                    const remainingGap = Math.max(0, minGapMs - (Date.now() - lastSentAtRef.current));
                    if (remainingGap === 0) {
                        void sendFrame(sessionRef.current, 'change');
                    } else if (changeFlushTimerRef.current === null) {
                        changeFlushTimerRef.current = window.setTimeout(() => {
                            changeFlushTimerRef.current = null;
                            const cur = sessionRef.current;
                            if (
                                cur &&
                                cur.status === 'active' &&
                                cur.mode === 'continuous_observe' &&
                                !pausedRef.current &&
                                pendingChangeRef.current &&
                                !inFlightRef.current &&
                                !turnActiveRef.current
                            ) {
                                void sendFrame(cur, 'change');
                            }
                        }, remainingGap);
                    }
                }
            }
        }
    }, [
        approvalMode,
        caps?.annotations_supported,
        caps?.min_image_interval_secs,
        clearAnnotations,
        clearChangeFlushTimer,
        clearPendingReviewState,
        connectionEpoch,
        controllerConnectionId,
        ensurePlayer,
        executionScope,
        onClearFocusRegion,
        t,
        teardown,
    ]);

    const sendFrameRef = useRef(sendFrame);
    sendFrameRef.current = sendFrame;

    useEffect(() => {
        if (prevPausedRef.current === paused) return;
        prevPausedRef.current = paused;
        pausedRef.current = paused;
        if (paused) {
            if (pausedResumeScopeRef.current === null) {
                pausedResumeScopeRef.current = executionScopeRef.current;
            }
            const activeTurn = activeRequestIdRef.current
                ? activeTurnsRef.current.get(activeRequestIdRef.current)
                : undefined;
            playerRef.current?.stop(true);
            if (sessionRef.current?.status === 'active' && activeTurn && activeTurn.playGeneration > 0) {
                void cancelObservationTts(
                    sessionRef.current.observation_id,
                    activeTurn.playGeneration,
                    activeTurn.entryId,
                ).catch(() => {});
            }
            markActiveCollaborationTurnCancelled();
            void pushCollaborationScope('explain_only');
            setNotice(t('pages.desktopAssist.pausedNotice'));
        } else {
            const restoreScope = pausedResumeScopeRef.current ?? executionScopeRef.current;
            pausedResumeScopeRef.current = null;
            setNotice(null);
            void pushCollaborationScope(restoreScope, {
                after: () => {
                    const cur = sessionRef.current;
                    if (
                        !pausedRef.current
                        && cur
                        && cur.status === 'active'
                        && cur.mode === 'continuous_observe'
                        && pendingChangeRef.current
                        && !inFlightRef.current
                        && !turnActiveRef.current
                    ) {
                        void sendFrame(cur, 'change', { inputKind: 'auto_observation_update' });
                    }
                },
            });
        }
    }, [markActiveCollaborationTurnCancelled, paused, pushCollaborationScope, sendFrame, t]);

    const enqueueTtsText = useCallback((turn: ActiveTurn, text: string) => {
        if (!ttsOnRef.current || !turn.ttsTicket || !text.trim()) return;
        const player = ensurePlayer();
        const turnId = turn.turnId ?? turn.requestId;
        if (!turn.ttsStarted) {
            turn.ttsStarted = true;
            turn.sentenceSeq = 1;
            player.play(turn.observationId, turn.entryId, turn.playGeneration, {
                ticket: turn.ttsTicket,
                turnId,
                messageId: turn.entryId,
                sentenceSeq: 0,
            });
        } else {
            turn.sentenceSeq += 1;
            player.enqueueSentence(turn.entryId, {
                turnId,
                messageId: turn.entryId,
            });
        }
    }, [ensurePlayer]);

    const finishTurn = useCallback((turn: ActiveTurn) => {
        turn.completed = true;
        if (activeRequestIdRef.current === turn.requestId) {
            activeRequestIdRef.current = null;
            turnActiveRef.current = false;
            clearTurnSafetyTimer();
            const cur = sessionRef.current;
            if (
                !pausedRef.current
                && cur
                && cur.status === 'active'
                && cur.mode === 'continuous_observe'
                && pendingChangeRef.current
                && !inFlightRef.current
                && !resumablePauseCtrlRef.current.isPaused
            ) {
                const minGapMs = (capsRef.current?.min_image_interval_secs ?? 5) * 1000;
                const remainingGap = Math.max(0, minGapMs - (Date.now() - lastSentAtRef.current));
                if (remainingGap === 0) {
                    void sendFrameRef.current(cur, 'change');
                } else if (changeFlushTimerRef.current === null) {
                    changeFlushTimerRef.current = window.setTimeout(() => {
                        changeFlushTimerRef.current = null;
                        const latest = sessionRef.current;
                        if (
                            latest
                            && latest.status === 'active'
                            && latest.mode === 'continuous_observe'
                            && !pausedRef.current
                            && pendingChangeRef.current
                            && !inFlightRef.current
                            && !turnActiveRef.current
                            && !resumablePauseCtrlRef.current.isPaused
                        ) {
                            void sendFrameRef.current(latest, 'change');
                        }
                    }, remainingGap);
                }
            }
        }
    }, [clearTurnSafetyTimer]);

    useEffect(() => {
        if (!subscribeAiAgentEvent) return;
        return subscribeAiAgentEvent((event, conversationId) => {
            const allTurns = Array.from(activeTurnsRef.current.values());
            const matchesByMessage = event.client_message_id
                ? activeTurnsRef.current.get(event.client_message_id)
                : undefined;
            const matchesByRequest = activeTurnsRef.current.get(event.request_id)
                ?? allTurns.find(
                    turn => turn.signalingRequestId === event.request_id
                        || turn.linkedRequestIds.has(event.request_id),
                );
            const mainReqId = event.main_request_id;
            const matchesByMainRequest = mainReqId
                ? (activeTurnsRef.current.get(mainReqId)
                    ?? allTurns.find(
                        turn => turn.mainRequestId === mainReqId
                            || turn.signalingRequestId === mainReqId
                            || turn.linkedRequestIds.has(mainReqId),
                    ))
                : undefined;
            const hasExplicitCorrelation = Boolean(event.client_message_id || mainReqId);
            const matchesByConversation = Boolean(
                !hasExplicitCorrelation
                && rootConvIdRef.current
                && (conversationId === rootConvIdRef.current
                    || event.main_request_session_id === rootConvIdRef.current),
            );
            const fallbackByConversation = matchesByConversation
                ? (activeRequestIdRef.current
                    ? activeTurnsRef.current.get(activeRequestIdRef.current)
                    : [...allTurns].reverse().find(turn => !turn.completed))
                : undefined;
            const turn = matchesByMessage
                ?? matchesByRequest
                ?? matchesByMainRequest
                ?? fallbackByConversation;
            if (!turn || turn.completed) return;

            lastWsEventAtRef.current = Date.now();
            turn.linkedRequestIds.add(event.request_id);
            if (mainReqId && !turn.mainRequestId) {
                turn.mainRequestId = mainReqId;
            }
            if (event.turn_id && !turn.turnId) {
                turn.turnId = event.turn_id;
            }

            if (event.kind === 'error') {
                finishTurn(turn);
                clearEntryPendingReview(turn.entryId);
                playerRef.current?.stop(true);
                const message = event.error?.message || t('pages.desktopAssist.failed');
                setError(message);
                setAnswers(prev => prev.map(item => (
                    item.id === turn.entryId
                        ? { ...item, status: 'failed', pendingReview: false }
                        : item
                )));
                return;
            }

            if (event.kind === 'retracted' || event.kind === 'message_retracted') {
                turn.sentenceBuffer = '';
                finishTurn(turn);
                clearEntryPendingReview(turn.entryId);
                playerRef.current?.stop(true);
                setNotice(event.retraction_reason || t('pages.desktopAssist.pendingReviewCleared'));
                setAnswers(prev => prev.map(item => (
                    item.id === turn.entryId
                        ? { ...item, answer: '', status: 'failed', pendingReview: false }
                        : item
                )));
                return;
            }

            if (event.kind === 'permission_required') {
                setAnswers(prev => prev.map(item => (
                    item.id === turn.entryId ? { ...item, pendingReview: true } : item
                )));
                return;
            }

            if (event.kind === 'tool_started') {
                const callId = event.tool_call_id || `${turn.requestId}:${event.tool_name || 'tool'}:${event.seq}`;
                const name = event.tool_name || 'tool';
                setAnswers(prev => prev.map(item => {
                    if (item.id !== turn.entryId) return item;
                    const exists = item.toolCalls.some(tc => tc.callId === callId);
                    const toolCalls: ToolChip[] = exists
                        ? item.toolCalls.map(tc => (tc.callId === callId ? { ...tc, name, status: 'running' } : tc))
                        : [...item.toolCalls, { callId, name, status: 'running' }];
                    return { ...item, status: 'running', toolCalls };
                }));
                return;
            }

            if (event.kind === 'tool_finished') {
                const callId = event.tool_call_id || '';
                const name = event.tool_name || 'tool';
                const outcome = { status: toolChipStatus(event.tool_status, event.tool_ok), inferred: event.tool_status == null };
                setAnswers(prev => prev.map(item => {
                    if (item.id !== turn.entryId) return item;
                    const matchIdx = callId
                        ? item.toolCalls.findIndex(tc => tc.callId === callId)
                        : item.toolCalls.findIndex(tc => tc.name === name && tc.status === 'running');
                    const toolCalls: ToolChip[] = matchIdx >= 0
                        ? item.toolCalls.map((tc, idx) => (idx === matchIdx ? { ...tc, name: tc.name || name, ...outcome } : tc))
                        : [...item.toolCalls, { callId: callId || `${name}-${event.seq}`, name, ...outcome }];
                    return { ...item, toolCalls };
                }));
                return;
            }

            if (event.kind === 'partial' && typeof event.partial_summary === 'string' && event.partial_summary.length > 0) {
                const delta = event.partial_summary;
                setAnswers(prev => prev.map(item => (
                    item.id === turn.entryId
                        ? { ...item, status: 'running', answer: item.answer + delta }
                        : item
                )));
                const { sentences, rest } = extractCompletedSentences(turn.sentenceBuffer + delta);
                turn.sentenceBuffer = rest;
                for (const sentence of sentences) {
                    enqueueTtsText(turn, sentence);
                }
                return;
            }

            if (event.kind === 'partial_discarded') {
                turn.sentenceBuffer = '';
                setAnswers(prev => prev.map(item => (
                    item.id === turn.entryId && item.status === 'running'
                        ? { ...item, answer: '' }
                        : item
                )));
                return;
            }

            if (event.kind === 'answer') {
                finishTurn(turn);
                clearEntryPendingReview(turn.entryId);
                const finalText = typeof event.answer === 'string' ? event.answer : undefined;
                setAnswers(prev => prev.map(item => (
                    item.id === turn.entryId
                        ? {
                            ...item,
                            status: 'completed',
                            pendingReview: false,
                            answer: finalText !== undefined ? finalText : item.answer,
                        }
                        : item
                )));
                const tail = (turn.sentenceBuffer || (finalText && !turn.ttsStarted ? finalText : '')).trim();
                turn.sentenceBuffer = '';
                if (tail) enqueueTtsText(turn, tail);
                return;
            }

            if (event.kind === 'turn_started') {
                setAnswers(prev => prev.map(item => (
                    item.id === turn.entryId ? { ...item, status: 'running' } : item
                )));
                return;
            }

            if (event.kind === 'status') {
                if (event.status === 'completed' || event.status === 'done') {
                    finishTurn(turn);
                    clearEntryPendingReview(turn.entryId);
                    setAnswers(prev => prev.map(item => (
                        item.id === turn.entryId ? { ...item, status: 'completed', pendingReview: false } : item
                    )));
                    const tail = turn.sentenceBuffer.trim();
                    turn.sentenceBuffer = '';
                    if (tail) enqueueTtsText(turn, tail);
                } else if (event.status === 'cancelled' || event.status === 'failed') {
                    finishTurn(turn);
                    clearEntryPendingReview(turn.entryId);
                    playerRef.current?.stop(true);
                    setAnswers(prev => prev.map(item => (
                        item.id === turn.entryId
                            ? { ...item, status: event.status === 'cancelled' ? 'cancelled' : 'failed', pendingReview: false }
                            : item
                    )));
                }
            }
        });
    }, [clearEntryPendingReview, enqueueTtsText, finishTurn, subscribeAiAgentEvent, t]);

    // Fallback reconciliation against the authoritative persisted session snapshot
    // when a turn remains `running` without recent WebSocket activity (for example
    // after visibility change or a missed WebSocket resume frame).
    const hasRunningAnswer = answers.some(item => item.status === 'running');
    useEffect(() => {
        if (!rootConversationId) return;
        let disposed = false;
        let inFlight = false;
        const ctrl = new AbortController();

        const poll = async (refresh = false) => {
            if (disposed || inFlight) return;
            if (!refresh && Date.now() - lastWsEventAtRef.current < 2500) return;
            inFlight = true;
            try {
                const snapshot = await fetchCollaborationSessionSnapshot(rootConversationId, ctrl.signal);
                if (disposed || !snapshot || snapshot.sessionId !== rootConversationId || !Array.isArray(snapshot.messages)) return;
                const messages = snapshot.messages;
                const resolvedUpdates: Array<{
                    entryId: string;
                    requestId: string;
                    status: 'completed' | 'failed' | 'cancelled';
                    answer?: string;
                    errorMessage?: string;
                }> = [];
                for (const item of answersRef.current) {
                    if (item.status === 'cancelled' || item.status === 'failed') continue;
                    const userIdx = messages.findIndex(m => m.id === item.requestId);
                    if (userIdx === -1) continue;
                    let nextUserIdx = messages.length;
                    for (let i = userIdx + 1; i < messages.length; i += 1) {
                        if (messages[i]?.role === 'user') {
                            nextUserIdx = i;
                            break;
                        }
                    }
                    const hasNextUser = nextUserIdx < messages.length;
                    const slice = messages.slice(userIdx + 1, nextUserIdx);
                    const chips = reconcileToolChips(item.toolCalls, slice);
                    if (chips !== item.toolCalls) {
                        setAnswers(prev => prev.map(entry => entry.id === item.id ? {
                            ...entry,
                            toolCalls: entry.toolCalls === item.toolCalls ? chips : reconcileToolChips(entry.toolCalls, slice),
                        } : entry));
                    }
                    const pause = !hasNextUser && !snapshot.mainStopped && snapshot.decisionPause?.kind === 'owner_question'
                        ? snapshot.decisionPause : null;
                    const question = pause ? (pause.awaitingOwner ? 'pending' : 'resuming') : undefined;
                    if (hasNextUser && item.question) {
                        resolvedUpdates.push({ entryId: item.id, requestId: item.requestId, status: 'cancelled' });
                        continue;
                    }
                    if (item.question !== question) {
                        setAnswers(prev => prev.map(entry => entry.id === item.id && entry.status === item.status
                            ? { ...entry, question, status: 'running' }
                            : entry));
                    }
                    if (pause || (item.status !== 'running' && !snapshot.terminalError)) continue;
                    const assistants = slice.filter(m => m.role === 'assistant');
                    const finalAssistant = [...assistants].reverse().find(
                        m => m.finalAnswer === true && typeof m.text === 'string' && m.text.trim().length > 0,
                    );
                    const terminalErrMsg = (!snapshot.active && !hasNextUser && snapshot.terminalError)
                        ? agentErrorMessage(t, snapshot.terminalError.error_code, snapshot.terminalError.message, t('pages.desktopAssist.failed'))
                        : undefined;
                    if (finalAssistant?.text) {
                        const cleaned = stripCollaborationMeta(finalAssistant.text);
                        resolvedUpdates.push({
                            entryId: item.id,
                            requestId: item.requestId,
                            status: 'completed',
                            answer: cleaned || finalAssistant.text,
                        });
                    } else if (terminalErrMsg) {
                        resolvedUpdates.push({
                            entryId: item.id,
                            requestId: item.requestId,
                            status: 'failed',
                            errorMessage: terminalErrMsg,
                        });
                    } else if (!snapshot.active && !hasNextUser && snapshot.mainStopped) {
                        resolvedUpdates.push({
                            entryId: item.id,
                            requestId: item.requestId,
                            status: 'cancelled',
                        });
                    } else if (!snapshot.active || hasNextUser) {
                        const plainAssistant = [...assistants].reverse().find(
                            m => (!m.toolCalls || m.toolCalls.length === 0)
                                && typeof m.text === 'string'
                                && m.text.trim().length > 0,
                        );
                        if (plainAssistant?.text) {
                            const cleaned = stripCollaborationMeta(plainAssistant.text);
                            resolvedUpdates.push({
                                entryId: item.id,
                                requestId: item.requestId,
                                status: 'completed',
                                answer: cleaned || plainAssistant.text,
                            });
                        }
                    }
                }
                if (resolvedUpdates.length === 0) return;
                let anyFailedOrCancelled = false;
                let firstError: string | undefined;
                for (const upd of resolvedUpdates) {
                    const turn = activeTurnsRef.current.get(upd.requestId);
                    if (turn) {
                        finishTurn(turn);
                    }
                    if (upd.status === 'failed' || upd.status === 'cancelled') {
                        anyFailedOrCancelled = true;
                        if (upd.errorMessage && !firstError) {
                            firstError = upd.errorMessage;
                        }
                    }
                }
                if (anyFailedOrCancelled) {
                    playerRef.current?.stop(true);
                    if (firstError) setError(firstError);
                }
                const updateMap = new Map(resolvedUpdates.map(u => [u.entryId, u]));
                setAnswers(prev => prev.map(item => {
                    const upd = updateMap.get(item.id);
                    if (!upd || item.status === 'cancelled' || item.status === 'failed') return item;
                    return {
                        ...item,
                        status: upd.status,
                        question: undefined,
                        pendingReview: false,
                        ...(upd.answer !== undefined ? { answer: upd.answer } : {}),
                    };
                }));
            } finally {
                inFlight = false;
            }
        };

        const refresh = () => { if (!document.hidden) void poll(true); };
        const timer = hasRunningAnswer ? window.setInterval(() => { void poll(); }, 2500) : undefined;
        if (!hasRunningAnswer && answersRef.current.at(-1)?.status === 'completed') refresh();
        window.addEventListener('focus', refresh);
        document.addEventListener('visibilitychange', refresh);
        return () => {
            disposed = true;
            ctrl.abort();
            window.removeEventListener('focus', refresh);
            document.removeEventListener('visibilitychange', refresh);
            window.clearInterval(timer);
        };
    }, [finishTurn, hasRunningAnswer, rootConversationId, t]);

    const flushPendingChange = useCallback(() => {
        const cur = sessionRef.current;
        if (
            !cur
            || pausedRef.current
            || cur.status !== 'active'
            || cur.mode !== 'continuous_observe'
            || !pendingChangeRef.current
            || inFlightRef.current
            || turnActiveRef.current
            || resumablePauseCtrlRef.current.isPaused
        ) {
            return;
        }
        const minGapMs = (capsRef.current?.min_image_interval_secs ?? 5) * 1000;
        const remainingGap = Math.max(0, minGapMs - (Date.now() - lastSentAtRef.current));
        if (remainingGap === 0) {
            void sendFrameRef.current(cur, 'change');
        } else if (changeFlushTimerRef.current === null) {
            changeFlushTimerRef.current = window.setTimeout(() => {
                changeFlushTimerRef.current = null;
                flushPendingChange();
            }, remainingGap);
        }
    }, []);

    const abortResumablePause = useCallback((resetBudgets = false) => {
        pauseSeqRef.current += 1;
        if (resetBudgets) {
            resumablePauseCtrlRef.current.resetAll();
        } else {
            resumablePauseCtrlRef.current.clear();
        }
        if (playerRef.current?.isPlaying) {
            playerRef.current.stop(true);
        }
        flushPendingChange();
    }, [flushPendingChange]);

    const startDictation = useCallback(async (skipConfirm = false) => {
        if (remoteMicActive) {
            setError(t('pages.desktopAssist.remoteMicConflict'));
            return;
        }
        if (!skipConfirm && (sessionRef.current?.mode === 'continuous_observe' || continuousObserveRef.current) && !autoFollowUpAckRef.current) {
            setNotice(t('pages.desktopAssist.autoFollowUpWarning'));
            setAutoFollowUpAck(true);
            autoFollowUpAckRef.current = true;
            return;
        }
        const ctrl = new DesktopDictationController();
        dictationRef.current = ctrl;
        try {
            await ctrl.start({
                onSpeechRealStart: () => {
                    const player = playerRef.current;
                    if (
                        resumablePauseRef.current
                        && !turnTakingRef.current
                        && player?.isPlaying
                        && player.currentPlayback
                    ) {
                        const playback = player.currentPlayback;
                        const pauseCtrl = resumablePauseCtrlRef.current;
                        const allowed = pauseCtrl.beginPause({
                            observationId: playback.observationId,
                            answerId: playback.answerId,
                            playGeneration: playback.playGeneration,
                            inputVersion: inputVersionRef.current,
                            pausedAtMs: Date.now(),
                            bufferedBytes: 0,
                        });
                        if (!allowed) {
                            pauseSeqRef.current += 1;
                            player.stop(true);
                            setNotice(t('pages.desktopAssist.resumablePauseDegraded'));
                            flushPendingChange();
                            return;
                        }
                        const myPauseSeq = pauseSeqRef.current + 1;
                        pauseSeqRef.current = myPauseSeq;
                        const retained = player.pauseForBargeIn(() => {
                            if (pauseSeqRef.current !== myPauseSeq) return;
                            pauseSeqRef.current += 1;
                            pauseCtrl.clear();
                            setNotice(t('pages.desktopAssist.resumablePauseDegraded'));
                            flushPendingChange();
                        });
                        if (retained === null) {
                            pauseCtrl.clear();
                            return;
                        }
                        if (!pauseCtrl.addBufferedBytes(retained).ok) {
                            pauseSeqRef.current += 1;
                            pauseCtrl.clear();
                            player.stop(true);
                            setNotice(t('pages.desktopAssist.resumablePauseDegraded'));
                            flushPendingChange();
                        }
                        return;
                    }
                    pauseSeqRef.current += 1;
                    resumablePauseCtrlRef.current.clear();
                    player?.stop(true);
                    flushPendingChange();
                },
                onSpeechCancelled: () => {
                    if (resumablePauseCtrlRef.current.isPaused) {
                        abortResumablePause();
                    }
                },
                onUtterance: (wavBase64) => {
                    const capturedPauseSeq = resumablePauseCtrlRef.current.isPaused ? pauseSeqRef.current : null;
                    void transcribeUtterance({
                        observation_id: sessionRef.current?.observation_id ?? null,
                        wav_base64: wavBase64,
                    })
                        .then(u => {
                            const pauseCtrl = resumablePauseCtrlRef.current;
                            if (capturedPauseSeq !== null && pauseSeqRef.current === capturedPauseSeq && pauseCtrl.isPaused) {
                                const player = playerRef.current;
                                const playback = player?.currentPlayback ?? null;
                                const outcome = pauseCtrl.evaluateOutcome({
                                    nowMs: Date.now(),
                                    empty: u.empty,
                                    suspectedEcho: u.suspected_echo,
                                    failed: false,
                                    currentObservationId: playback?.observationId ?? null,
                                    currentInputVersion: inputVersionRef.current,
                                    currentPlayGeneration: playback?.playGeneration ?? 0,
                                    sessionValid: Boolean(
                                        player?.isPlaying
                                        && (sessionRef.current === null || sessionRef.current.status === 'active'),
                                    ),
                                });
                                pauseSeqRef.current += 1;
                                if (outcome === 'resume') {
                                    player?.resumeFromPause();
                                    flushPendingChange();
                                    return;
                                }
                                player?.stop(true);
                                if (outcome === 'cancel_degrade') {
                                    setNotice(t('pages.desktopAssist.resumablePauseDegraded'));
                                }
                                flushPendingChange();
                            }
                            if (u.empty) return;
                            // H7 short-voice echo guard: never auto-submit when allow_auto_submit is false.
                            if (u.suspected_echo || !u.allow_auto_submit) {
                                setPrompt(u.text);
                                setNotice(t('pages.desktopAssist.echoDraftNotice'));
                                return;
                            }
                            const current = sessionRef.current;
                            if (current && current.status === 'active' && current.mode === 'continuous_observe' && !pausedRef.current) {
                                inputVersionRef.current += 1;
                                void sendFrameRef.current(current, 'follow_up', {
                                    utteranceId: u.utterance_id,
                                    promptOverride: u.text,
                                    inputKind: 'owner_follow_up',
                                });
                            } else if (
                                !current
                                && continuousObserveRef.current
                                && !pausedRef.current
                                && !startingRef.current
                                && canRunRef.current
                                && confirmedRef.current
                            ) {
                                void handleStartRef.current('continuous_observe', {
                                    promptOverride: u.text,
                                    utteranceId: u.utterance_id,
                                });
                            } else {
                                setPrompt(u.text);
                            }
                        })
                        .catch(err => {
                            if (capturedPauseSeq !== null && pauseSeqRef.current === capturedPauseSeq && resumablePauseCtrlRef.current.isPaused) {
                                pauseSeqRef.current += 1;
                                resumablePauseCtrlRef.current.clear();
                                playerRef.current?.stop(true);
                                flushPendingChange();
                            }
                            setError(err instanceof Error ? err.message : String(err));
                        });
                },
                onError: (err) => {
                    if (resumablePauseCtrlRef.current.isPaused) {
                        abortResumablePause();
                    }
                    setDictationOn(false);
                    setError(err instanceof Error ? err.message : String(err));
                },
            });
            setDictationOn(true);
            setNotice(null);
        } catch (err) {
            setDictationOn(false);
            setError(err instanceof Error ? err.message : String(err));
        }
    }, [abortResumablePause, flushPendingChange, remoteMicActive, sendFrame, t]);

    const handleScopeChange = async (nextScope: CollaborationExecutionScope) => {
        setExecutionScope(nextScope);
        executionScopeRef.current = nextScope;
        if (pausedRef.current) {
            pausedResumeScopeRef.current = nextScope;
        }
        if (!rootConvIdRef.current) return;
        await pushCollaborationScope(nextScope);
    };

    const handleStart = async (
        mode: DesktopAssistanceMode,
        opts?: { promptOverride?: string; utteranceId?: string },
    ) => {
        if (startingRef.current) return;
        if (!controllerConnectionId || !connectionEpoch || !videoRef.current || !remoteStream) {
            setError(t('pages.desktopAssist.noVideoFrame'));
            return;
        }
        const trimmedPrompt = (opts?.promptOverride ?? prompt).trim();
        if (!trimmedPrompt) {
            return;
        }
        const myStartSeq = startSeqRef.current + 1;
        startSeqRef.current = myStartSeq;
        startingRef.current = true;
        if (opts?.promptOverride === undefined) {
            setPrompt('');
        }
        setError(null);
        setNotice(null);
        setRenewFailed(false);
        setPaused(false);
        pausedRef.current = false;
        setBusy(true);
        try {
            const confirmId = executionScope === 'executable' && approvalMode === 'no_review'
                ? (noReviewConfirmId ?? makeId('nr'))
                : null;
            if (confirmId && !noReviewConfirmId) {
                setNoReviewConfirmId(confirmId);
                noReviewConfirmIdRef.current = confirmId;
            }
            const initResp = await initCollaborationSession(
                {
                    device_id: deviceId,
                    controller_connection_id: controllerConnectionId,
                    connection_epoch: connectionEpoch,
                    execution_scope: executionScope,
                    approval_mode: approvalMode,
                    client_conversation_id: rootConvIdRef.current?.trim() || undefined,
                    confirmed_no_review_id: confirmId,
                },
                orgId,
            );
            if (startSeqRef.current !== myStartSeq) return;
            setRootConversationId(initResp.root_conversation_id);
            rootConvIdRef.current = initResp.root_conversation_id;
            setExecutionScope(initResp.execution_scope);
            executionScopeRef.current = initResp.execution_scope;
            setModeRevision(initResp.mode_revision);
            modeRevRef.current = initResp.mode_revision;

            const view = await startObservation(
                {
                    device_id: deviceId,
                    controller_connection_id: controllerConnectionId,
                    connection_epoch: connectionEpoch,
                    mode,
                    prompt: trimmedPrompt,
                    utterance_id: opts?.utteranceId,
                    input_version: 1,
                },
                orgId,
            );
            if (startSeqRef.current !== myStartSeq) {
                void stopObservation(view.observation_id, 'cancelled_during_start').catch(() => {});
                return;
            }
            frameSeqRef.current = 0;
            inputVersionRef.current = view.input_version;
            const myRunId = obsRunIdRef.current + 1;
            obsRunIdRef.current = myRunId;
            sessionRef.current = view;
            setSession(view);
            setRemainingSecs(Math.max(0, Math.ceil((view.expires_at_unix_ms - Date.now()) / 1000)));

            const monitor = monitorRef.current ?? new RemoteFrameMonitor();
            monitorRef.current = monitor;
            const attached = monitor.attach(videoRef.current, remoteStream, {
                onChange: () => {
                    if (obsRunIdRef.current !== myRunId || pausedRef.current) return;
                    contentDriftSeqRef.current += 1;
                    clearAnnotations();
                    const cur = sessionRef.current;
                    if (!cur || cur.status !== 'active' || cur.mode !== 'continuous_observe') return;
                    void sendFrameRef.current(cur, 'change', { inputKind: 'auto_observation_update' });
                },
                onTrackLost: () => {
                    if (obsRunIdRef.current !== myRunId) return;
                    teardown('video_track_lost');
                },
            });
            if (!attached) {
                teardown('no_video_track');
                if (opts?.promptOverride === undefined) {
                    setPrompt(prev => (prev.trim() ? prev : trimmedPrompt));
                }
                setError(t('pages.desktopAssist.noVideoFrame'));
                return;
            }

            renewTimerRef.current = window.setInterval(() => {
                const cur = sessionRef.current;
                if (obsRunIdRef.current !== myRunId || !cur || cur.status !== 'active' || pausedRef.current) return;
                void renewObservation({
                    observation_id: cur.observation_id,
                    controller_connection_id: controllerConnectionId,
                    connection_epoch: connectionEpoch,
                })
                    .then((view) => {
                        if (obsRunIdRef.current !== myRunId) return;
                        setRenewFailed(false);
                        if (view && typeof view.expires_at_unix_ms === 'number') {
                            sessionRef.current = view;
                            setSession(view);
                            setRemainingSecs(Math.max(0, Math.ceil((view.expires_at_unix_ms - Date.now()) / 1000)));
                        }
                    })
                    .catch(err => {
                        if (obsRunIdRef.current !== myRunId) return;
                        setRenewFailed(true);
                        setError(err instanceof Error ? err.message : String(err));
                    });
            }, (caps?.lease_renew_secs ?? 12) * 1000);

            countdownTimerRef.current = window.setInterval(() => {
                const cur = sessionRef.current;
                if (!cur) return;
                const left = Math.max(0, Math.ceil((cur.expires_at_unix_ms - Date.now()) / 1000));
                setRemainingSecs(left);
                if (left === 0) teardown('expired');
            }, 1000);

            setBusy(false);
            await sendFrame(view, 'initial', {
                promptOverride: trimmedPrompt,
                inputKind: 'owner_new_request',
            });
        } catch (err) {
            setBusy(false);
            if (startSeqRef.current === myStartSeq && opts?.promptOverride === undefined) {
                setPrompt(prev => (prev.trim() ? prev : trimmedPrompt));
            }
            setError(err instanceof Error ? err.message : String(err));
        } finally {
            startingRef.current = false;
        }
    };

    const handleStartRef = useRef(handleStart);
    handleStartRef.current = handleStart;

    if (orgId != null) {
        return (
            <div className="text-sm text-muted-foreground">
                {t('pages.desktopAssist.personalOnly')}
            </div>
        );
    }

    const effectiveDowngradeReason =
        caps?.unattended_downgrade_reason
        ?? (caps && executionScope === 'executable' && approvalMode === 'no_review' && caps.unattended_desktop_actions === false
            ? t('pages.desktopAssist.downgradeUnattendedDenied')
            : caps && executionScope === 'executable' && approvalMode === 'no_review' && caps.unattended_output_input === false
                ? t('pages.desktopAssist.downgradeOutputInputDenied')
                : null);

    const activeModeLabel = t(
        approvalMode === 'no_review'
            ? 'pages.desktopAssist.modeNoReview'
            : 'pages.desktopAssist.modeAiReview',
    );
    const activeScopeLabel = t(
        executionScope === 'explain_only'
            ? 'pages.desktopAssist.scopeExplainOnly'
            : 'pages.desktopAssist.scopeExecutable',
    );

    const capsuleStatus = paused
        ? t('pages.desktopAssist.capsulePaused')
        : session?.status === 'active'
            ? t('pages.desktopAssist.capsuleRunning')
            : t('pages.desktopAssist.capsuleIdle');

    const canRun = Boolean(
        caps?.available && isConnected && isRtcConnected && connectionEpoch && controllerConnectionId && remoteStream,
    );
    canRunRef.current = canRun;

    if (minimized) {
        return (
            <div
                data-testid="desktop-assist-capsule"
                className="flex items-center gap-2 rounded-full border bg-background/95 px-3 py-1.5 text-xs shadow-lg backdrop-blur"
            >
                <Eye className={`h-3.5 w-3.5 ${session?.status === 'active' && !paused ? 'text-emerald-500' : 'text-muted-foreground'}`} />
                <span className="font-medium">{capsuleStatus}</span>
                {session && <span className="text-muted-foreground">{remainingSecs}s</span>}
                <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    className="h-6 px-2 text-xs"
                    aria-label={paused ? t('pages.desktopAssist.resumeAi') : t('pages.desktopAssist.pauseAi')}
                    onClick={() => {
                        setPaused(!paused);
                    }}
                >
                    {paused ? <Play className="h-3.5 w-3.5" /> : <Pause className="h-3.5 w-3.5" />}
                </Button>
                <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    className="h-6 px-2 text-xs"
                    aria-label={t('pages.desktopAssist.expand')}
                    onClick={() => onMinimizedChange?.(false)}
                >
                    <Maximize2 className="h-3.5 w-3.5" />
                </Button>
            </div>
        );
    }

    return (
        <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto text-sm">
            <div className="flex flex-wrap items-center gap-2">
                <span
                    data-testid="desktop-assist-mode-badge"
                    className="rounded-full border bg-muted/60 px-2 py-0.5 text-[11px] font-medium"
                >
                    {t('pages.desktopAssist.modeBadge', {
                        mode: activeModeLabel,
                        scope: activeScopeLabel,
                    })}
                </span>
                {hasPendingReview && (
                    <span
                        data-testid="desktop-assist-pending-review"
                        className="rounded-full border border-amber-500/40 bg-amber-500/10 px-2 py-0.5 text-[11px] text-amber-700 dark:text-amber-300"
                    >
                        Pending review
                    </span>
                )}
                <span className="ml-auto text-[11px] text-muted-foreground">
                    {t('pages.desktopAssist.eStopHint')}
                </span>
                {onInspectSession && rootConversationId && (
                    <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        className="h-6 px-2 text-xs"
                        data-testid="desktop-assist-view-details"
                        onClick={() => onInspectSession(rootConversationId)}
                    >
                        <ListTree className="mr-1 h-3.5 w-3.5" />
                        {t('pages.desktopAssist.viewDetails')}
                    </Button>
                )}
                {onMinimizedChange && (
                    <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        className="h-6 px-1.5"
                        aria-label={t('pages.desktopAssist.minimize')}
                        onClick={() => onMinimizedChange(true)}
                    >
                        <Minimize2 className="h-3.5 w-3.5" />
                    </Button>
                )}
            </div>

            <div className="flex flex-wrap items-center gap-2">
                <Button
                    type="button"
                    size="sm"
                    variant={executionScope === 'executable' ? 'secondary' : 'outline'}
                    className="h-7 text-xs"
                    onClick={() => void handleScopeChange('executable')}
                >
                    {t('pages.desktopAssist.scopeExecutable')}
                </Button>
                <Button
                    type="button"
                    size="sm"
                    variant={executionScope === 'explain_only' ? 'secondary' : 'outline'}
                    className="h-7 text-xs"
                    onClick={() => void handleScopeChange('explain_only')}
                >
                    {t('pages.desktopAssist.scopeExplainOnly')}
                </Button>
                <div className="ml-auto w-32">
                    <SelectField
                        value={approvalMode}
                        disabled={busy || executionScope === 'explain_only'}
                        onValueChange={(next) => {
                            const nextMode = next as CollaborationApprovalMode;
                            setApprovalMode(nextMode);
                            approvalModeRef.current = nextMode;
                            if (nextMode === 'no_review') {
                                setConfirmed(false);
                                setNoReviewConfirmId(null);
                                noReviewConfirmIdRef.current = null;
                            } else if (rootConvIdRef.current) {
                                void pushCollaborationScope(executionScopeRef.current, {
                                    approvalMode: nextMode,
                                    confirmedNoReviewId: null,
                                });
                            }
                        }}
                    >
                        <SelectItem value="no_review">{t('pages.desktopAssist.modeNoReview')}</SelectItem>
                        <SelectItem value="ai_review">{t('pages.desktopAssist.modeAiReview')}</SelectItem>
                    </SelectField>
                </div>
            </div>

            {!confirmed && (
                <div
                    data-testid="desktop-assist-risk-card"
                    className="rounded-md border border-amber-500/40 bg-amber-500/10 p-2.5 text-xs leading-relaxed"
                >
                    <div className="flex items-start gap-2">
                        <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
                        <p>{t('pages.desktopAssist.scopeNotice')}</p>
                    </div>
                    <div className="mt-2 flex flex-wrap gap-2">
                        <Button
                            type="button"
                            size="sm"
                            onClick={() => {
                                if (approvalMode === 'no_review' && executionScope === 'executable') {
                                    const id = makeId('nr');
                                    setNoReviewConfirmId(id);
                                    noReviewConfirmIdRef.current = id;
                                }
                                setConfirmed(true);
                            }}
                        >
                            {t('pages.desktopAssist.confirmScope')}
                        </Button>
                        <Button
                            type="button"
                            size="sm"
                            variant="outline"
                            onClick={() => {
                                setExecutionScope('explain_only');
                                executionScopeRef.current = 'explain_only';
                                setConfirmed(true);
                            }}
                        >
                            {t('pages.desktopAssist.scopeExplainOnly')}
                        </Button>
                    </div>
                </div>
            )}

            {effectiveDowngradeReason && (
                <div
                    data-testid="desktop-assist-downgrade-banner"
                    className="rounded-md border border-amber-500/40 bg-amber-500/10 p-2 text-xs text-amber-800 dark:text-amber-300"
                >
                    {t('pages.desktopAssist.downgradeReason', { reason: effectiveDowngradeReason })}
                </div>
            )}

            {renewFailed && (
                <div
                    data-testid="desktop-assist-renew-banner"
                    role="alert"
                    className="rounded-md border border-destructive/40 bg-destructive/10 p-2 text-xs text-destructive"
                >
                    {t('pages.desktopAssist.renewFailedBanner')}
                </div>
            )}

            {caps && !caps.available && (
                <div className="rounded-md border border-destructive/40 bg-destructive/10 p-2 text-xs text-destructive">
                    {caps.unavailable_reason ?? t('pages.desktopAssist.unavailable')}
                </div>
            )}

            {error && (
                <div role="alert" className="rounded-md border border-destructive/40 bg-destructive/10 p-2 text-xs text-destructive">
                    {error}
                </div>
            )}

            {notice && (
                <div className="rounded-md border bg-muted p-2 text-xs text-muted-foreground">
                    {notice}
                </div>
            )}

            <div className="flex items-center gap-2">
                <Button
                    type="button"
                    size="sm"
                    variant={paused ? 'secondary' : 'outline'}
                    className="h-7 text-xs"
                    onClick={() => {
                        setPaused(!paused);
                    }}
                >
                    {paused ? <Play className="mr-1 h-3.5 w-3.5" /> : <Pause className="mr-1 h-3.5 w-3.5" />}
                    {paused ? t('pages.desktopAssist.resumeAi') : t('pages.desktopAssist.pauseAi')}
                </Button>
                {onCircleToAskToggle && (
                    <Button
                        type="button"
                        size="sm"
                        variant={circleToAskActive ? 'secondary' : 'outline'}
                        className="h-7 text-xs"
                        onClick={() => onCircleToAskToggle(!circleToAskActive)}
                    >
                        <Crop className="mr-1 h-3.5 w-3.5" />
                        {circleToAskActive
                            ? t('pages.desktopAssist.circleToAskActive')
                            : t('pages.desktopAssist.circleToAsk')}
                    </Button>
                )}
            </div>

            {focusRegion && (
                <div className="flex items-center gap-2 rounded-md border border-sky-500/40 bg-sky-500/10 px-2 py-1 text-xs">
                    <span>
                        {t('pages.desktopAssist.focusRegionLabel', {
                            x: focusRegion.x,
                            y: focusRegion.y,
                            w: focusRegion.width,
                            h: focusRegion.height,
                        })}
                    </span>
                    {onClearFocusRegion && (
                        <Button
                            type="button"
                            size="sm"
                            variant="ghost"
                            className="ml-auto h-5 px-1.5 text-xs"
                            onClick={onClearFocusRegion}
                        >
                            <X className="mr-0.5 h-3 w-3" />
                            {t('pages.desktopAssist.clearFocusRegion')}
                        </Button>
                    )}
                </div>
            )}

            <Textarea
                value={prompt}
                onChange={e => setPrompt(e.target.value)}
                onKeyDown={e => {
                    if (e.key !== 'Enter' || e.shiftKey || e.repeat || e.nativeEvent.isComposing) return;
                    if (e.keyCode === 229) return;
                    e.preventDefault();
                    const trimmed = prompt.trim();
                    if (!trimmed) return;
                    if (!session) {
                        if (!canRun || !confirmed || busy) return;
                        void handleStart(continuousObserve ? 'continuous_observe' : 'ask_once');
                    } else {
                        if (busy || paused) return;
                        setPrompt('');
                        inputVersionRef.current += 1;
                        void sendFrame(session, 'follow_up', {
                            promptOverride: trimmed,
                            inputKind: 'owner_follow_up',
                        });
                    }
                }}
                placeholder={t('pages.desktopAssist.promptPlaceholder')}
                rows={2}
                disabled={busy}
            />

            <div className="flex flex-wrap items-center gap-2">
                {!session ? (
                    <>
                        <Button
                            type="button"
                            size="sm"
                            disabled={!canRun || !confirmed || busy || !prompt.trim()}
                            onClick={() => void handleStart(continuousObserve ? 'continuous_observe' : 'ask_once')}
                        >
                            {t('pages.desktopAssist.send')}
                        </Button>
                        <label className="ml-auto flex items-center gap-1.5 text-xs">
                            <Eye className={`h-3.5 w-3.5 ${continuousObserve ? 'text-foreground' : 'text-muted-foreground'}`} />
                            <span>{t('pages.desktopAssist.continuousObserve')}</span>
                            <Switch
                                aria-label={t('pages.desktopAssist.continuousObserve')}
                                checked={continuousObserve}
                                disabled={!confirmed || busy}
                                onCheckedChange={(checked) => {
                                    if (checked && dictationOnRef.current && !autoFollowUpAckRef.current) {
                                        setNotice(t('pages.desktopAssist.autoFollowUpWarning'));
                                        setAutoFollowUpAck(true);
                                        autoFollowUpAckRef.current = true;
                                        return;
                                    }
                                    setContinuousObserve(checked);
                                    continuousObserveRef.current = checked;
                                    if (checked) {
                                        setNotice(null);
                                    } else {
                                        setAutoFollowUpAck(false);
                                        autoFollowUpAckRef.current = false;
                                    }
                                }}
                            />
                        </label>
                    </>
                ) : (
                    <>
                        <Button
                            type="button"
                            size="sm"
                            disabled={busy || paused || !prompt.trim()}
                            onClick={() => {
                                const trimmed = prompt.trim();
                                if (!trimmed) return;
                                setPrompt('');
                                inputVersionRef.current += 1;
                                void sendFrame(session, 'follow_up', {
                                    promptOverride: trimmed,
                                    inputKind: 'owner_follow_up',
                                });
                            }}
                        >
                            {t('pages.desktopAssist.followUp')}
                        </Button>
                        <Button
                            type="button"
                            size="sm"
                            variant="destructive"
                            onClick={() => teardown('user_stopped')}
                        >
                            <Square className="mr-1 h-3.5 w-3.5" />
                            {t('pages.desktopAssist.stop')}
                        </Button>
                        <span className="ml-auto text-xs text-muted-foreground">
                            {remainingSecs}s · {session.remaining_images}
                        </span>
                    </>
                )}
            </div>

            <div className="flex flex-wrap items-center gap-4 border-t pt-2 text-xs">
                <label className="flex items-center gap-1.5">
                    {dictationOn ? <Mic className="h-3.5 w-3.5" /> : <MicOff className="h-3.5 w-3.5 text-muted-foreground" />}
                    <span>{t('pages.desktopAssist.dictation')}</span>
                    <Switch
                        aria-label={t('pages.desktopAssist.dictation')}
                        checked={dictationOn}
                        disabled={!caps?.asr_available || !confirmed}
                        onCheckedChange={(checked) => {
                            if (checked) {
                                void startDictation();
                            } else {
                                if (resumablePauseCtrlRef.current.isPaused) {
                                    abortResumablePause();
                                }
                                dictationRef.current?.stop();
                                dictationRef.current = null;
                                setDictationOn(false);
                                setAutoFollowUpAck(false);
                                autoFollowUpAckRef.current = false;
                            }
                        }}
                    />
                </label>
                <label className="flex items-center gap-1.5">
                    {ttsOn ? <Volume2 className="h-3.5 w-3.5" /> : <VolumeX className="h-3.5 w-3.5 text-muted-foreground" />}
                    <span>{t('pages.desktopAssist.readAloud')}</span>
                    <Switch
                        aria-label={t('pages.desktopAssist.readAloud')}
                        checked={ttsOn}
                        disabled={!caps?.tts_available || !confirmed}
                        onCheckedChange={(checked) => {
                            setTtsOn(checked);
                            if (!checked) abortResumablePause(true);
                        }}
                    />
                </label>
                {dictationOn && ttsOn && (
                    <>
                        <label className="flex items-center gap-1.5">
                            <span>{t('pages.desktopAssist.turnTaking')}</span>
                            <Switch
                                aria-label={t('pages.desktopAssist.turnTaking')}
                                checked={turnTaking}
                                onCheckedChange={(checked) => {
                                    setTurnTaking(checked);
                                    if (checked) {
                                        setResumablePause(false);
                                        if (resumablePauseCtrlRef.current.isPaused) {
                                            abortResumablePause();
                                        }
                                    }
                                }}
                            />
                        </label>
                        {!turnTaking && (
                            <label className="flex items-center gap-1.5">
                                <span>{t('pages.desktopAssist.resumablePause')}</span>
                                <Switch
                                    aria-label={t('pages.desktopAssist.resumablePause')}
                                    checked={resumablePause}
                                    onCheckedChange={(checked) => {
                                        setResumablePause(checked);
                                        if (!checked && resumablePauseCtrlRef.current.isPaused) {
                                            abortResumablePause();
                                        }
                                    }}
                                />
                            </label>
                        )}
                    </>
                )}
                <label className="flex items-center gap-1.5">
                    <span>{t('pages.desktopAssist.annotations')}</span>
                    <Switch
                        aria-label={t('pages.desktopAssist.annotations')}
                        checked={annotationsOn}
                        disabled={!caps?.annotations_supported}
                        onCheckedChange={(checked) => setAnnotationsOn(checked)}
                    />
                </label>
                {hasAnnotations && (
                    <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="h-6 px-2 text-xs"
                        onClick={clearAnnotations}
                    >
                        <X className="mr-1 h-3 w-3" />
                        {t('pages.desktopAssist.clearAnnotations')}
                    </Button>
                )}
                {isPlaying && (
                    <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="ml-auto h-6 px-2 text-xs"
                        onClick={() => abortResumablePause()}
                    >
                        {t('pages.desktopAssist.interrupt')}
                    </Button>
                )}
            </div>

            <div className="flex flex-1 flex-col gap-2 overflow-y-auto border-t pt-2">
                {answers.map(item => (
                    <div key={item.id} className="space-y-1.5 rounded-md border bg-card p-2 text-xs">
                        <div className="flex items-center justify-between gap-2 text-muted-foreground">
                            <span className="truncate">{item.prompt}</span>
                            <span className="shrink-0 text-[10px] uppercase">{item.inputKind}</span>
                        </div>
                        {item.toolCalls.length > 0 && (
                            <div className="flex flex-wrap gap-1">
                                {item.toolCalls.map(tc => (
                                    <span
                                        key={tc.callId}
                                        data-testid="desktop-assist-tool-chip"
                                        className={`inline-flex items-center gap-1 rounded-full border px-1.5 py-0.5 text-[10px] ${
                                            tc.status === 'failed'
                                                ? 'border-destructive/40 bg-destructive/10 text-destructive'
                                                : tc.status === 'succeeded'
                                                    ? 'border-emerald-500/40 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300'
                                                    : 'border-sky-500/40 bg-sky-500/10 text-sky-700 dark:text-sky-300'
                                        }`}
                                    >
                                        {tc.status === 'running' && <Loader2 className="h-2.5 w-2.5 animate-spin" />}
                                        <span>{tc.name}</span>
                                        <span className="opacity-75">
                                            {t(toolStatusKeys[tc.status])}
                                        </span>
                                    </span>
                                ))}
                            </div>
                        )}
                        {item.status === 'running' && item.question ? (
                            <div role="status" className="text-xs text-muted-foreground">
                                {t(item.question === 'pending' ? 'pages.desktopAssist.questionPending' : 'pages.desktopAssist.questionResuming')}
                            </div>
                        ) : item.answer ? (
                            <MarkdownContent className="text-xs leading-relaxed">
                                {item.answer}
                            </MarkdownContent>
                        ) : item.status === 'running' ? (
                            <div
                                data-testid="desktop-assist-running"
                                className="flex items-center gap-1.5 text-xs text-muted-foreground"
                            >
                                <Loader2 className="h-3 w-3 animate-spin" />
                                <span>{t('pages.desktopAssist.running')}</span>
                            </div>
                        ) : item.status === 'cancelled' ? (
                            <div className="text-xs text-muted-foreground">
                                {t('pages.desktopAssist.cancelled')}
                            </div>
                        ) : item.status === 'failed' ? (
                            <div className="text-xs text-destructive">
                                {t('pages.desktopAssist.failed')}
                            </div>
                        ) : null}
                        {item.annotations.length > 0 && (
                            <div className="flex flex-wrap gap-1 pt-1">
                                {item.annotations.map(ann => (
                                    <Button
                                        key={ann.id}
                                        type="button"
                                        size="sm"
                                        variant={activeAnnotationOrder === ann.order ? 'secondary' : 'outline'}
                                        className="h-5 px-1.5 text-[11px]"
                                        onClick={() => onActiveAnnotationOrderChange?.(ann.order)}
                                    >
                                        {ann.order}. {ann.label}
                                    </Button>
                                ))}
                            </div>
                        )}
                    </div>
                ))}
            </div>
        </div>
    );
}
