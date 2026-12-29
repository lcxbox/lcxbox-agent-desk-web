import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Eye, Mic, MicOff, Send, Square, Volume2, VolumeX, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Textarea } from '@/components/ui/textarea';
import { Switch } from '@/components/ui/switch';
import {
    fetchCapabilities,
    renewObservation,
    startObservation,
    stopObservation,
    submitObservationFrame,
    transcribeUtterance,
    type DesktopAssistanceCapabilities,
    type DesktopAssistanceMode,
    type DesktopAssistanceSessionView,
    type DesktopAssistanceTrigger,
} from './api';
import {
    computeAskOnceLocalTtlMs,
    generationMatches,
    stripSecretPlaceholders,
    type CaptureGeneration,
    type DesktopAssistanceAnnotation,
    type DesktopAssistanceHandoffProposal,
    type IncomingAgentHandoff,
} from './annotation-state';
import { RemoteFrameMonitor } from './frame-capture';
import { ResumablePauseController } from './resumable-pause';
import { DesktopDictationController, DesktopTtsPlayer } from './voice';

type PanelProps = {
    active: boolean;
    deviceId: string;
    accountKey?: string;
    controllerConnectionId: string | null;
    connectionEpoch: string | null;
    captureTargetKey?: string | null;
    videoRef: React.RefObject<HTMLVideoElement | null>;
    remoteStream: MediaStream | null;
    isConnected: boolean;
    isRtcConnected: boolean;
    remoteMicActive: boolean;
    orgId?: number;
    onAnnotationsChange?: (annotations: DesktopAssistanceAnnotation[]) => void;
    onHandOffToAgent?: (handoff: IncomingAgentHandoff) => void;
    onStopFailed?: (message: string) => void;
};

type AnswerEntry = {
    id: string;
    prompt: string;
    answer: string;
    annotations: DesktopAssistanceAnnotation[];
    handoffProposal: DesktopAssistanceHandoffProposal | null;
};

type HandoffPreviewState = {
    answerId: string;
    originalQuestion: string;
    draftText: string;
    isAiProposal: boolean;
    targetHint: string | null;
};

export function DesktopAssistancePanel({
    active,
    deviceId,
    accountKey = '',
    controllerConnectionId,
    connectionEpoch,
    captureTargetKey = null,
    videoRef,
    remoteStream,
    isConnected,
    isRtcConnected,
    remoteMicActive,
    orgId,
    onAnnotationsChange,
    onHandOffToAgent,
    onStopFailed,
}: PanelProps) {
    const { t } = useTranslation();
    const [caps, setCaps] = useState<DesktopAssistanceCapabilities | null>(null);
    const [prompt, setPrompt] = useState('');
    const [session, setSession] = useState<DesktopAssistanceSessionView | null>(null);
    const [answers, setAnswers] = useState<AnswerEntry[]>([]);
    const [annotationsOn, setAnnotationsOn] = useState(true);
    const [hasAnnotations, setHasAnnotations] = useState(false);
    const [handoffPreview, setHandoffPreview] = useState<HandoffPreviewState | null>(null);
    const [dictationOn, setDictationOn] = useState(false);
    const [ttsOn, setTtsOn] = useState(false);
    const [turnTaking, setTurnTaking] = useState(false);
    const [resumablePause, setResumablePause] = useState(false);
    const [confirmed, setConfirmed] = useState(false);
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
    const renewTimerRef = useRef<number | null>(null);
    const countdownTimerRef = useRef<number | null>(null);
    const changeFlushTimerRef = useRef<number | null>(null);
    const startSeqRef = useRef(0);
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
    const watcherMonitorRef = useRef<RemoteFrameMonitor | null>(null);
    const askOnceWatcherTimerRef = useRef<number | null>(null);
    const onAnnotationsChangeRef = useRef(onAnnotationsChange);
    const onStopFailedRef = useRef(onStopFailed);

    sessionRef.current = session;
    ttsOnRef.current = ttsOn;
    dictationOnRef.current = dictationOn;
    turnTakingRef.current = turnTaking;
    resumablePauseRef.current = resumablePause;
    autoFollowUpAckRef.current = autoFollowUpAck;
    annotationsOnRef.current = annotationsOn;
    onAnnotationsChangeRef.current = onAnnotationsChange;
    onStopFailedRef.current = onStopFailed;

    const clearAnnotations = useCallback(() => {
        activeGenRef.current = null;
        if (askOnceWatcherTimerRef.current !== null) {
            window.clearTimeout(askOnceWatcherTimerRef.current);
            askOnceWatcherTimerRef.current = null;
        }
        watcherMonitorRef.current?.detach();
        watcherMonitorRef.current = null;
        setHasAnnotations(false);
        onAnnotationsChangeRef.current?.([]);
    }, []);

    const clearChangeFlushTimer = useCallback(() => {
        if (changeFlushTimerRef.current !== null) {
            window.clearTimeout(changeFlushTimerRef.current);
            changeFlushTimerRef.current = null;
        }
    }, []);

    const teardown = useCallback((
        reason?: string,
        opts?: { keepPlayback?: boolean; keepAnnotationsForWatcher?: boolean },
    ) => {
        startSeqRef.current += 1;
        if (renewTimerRef.current !== null) {
            window.clearInterval(renewTimerRef.current);
            renewTimerRef.current = null;
        }
        if (countdownTimerRef.current !== null) {
            window.clearInterval(countdownTimerRef.current);
            countdownTimerRef.current = null;
        }
        clearChangeFlushTimer();
        monitorRef.current?.detach();
        if (!opts?.keepAnnotationsForWatcher) {
            clearAnnotations();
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
        pendingChangeRef.current = false;
        pendingFollowUpRef.current = null;
        const current = sessionRef.current;
        sessionRef.current = null;
        setSession(null);
        setRemainingSecs(0);
        if (current?.status === 'active') {
            void stopObservation(current.observation_id, reason).catch(() => {
                const msg = t('pages.desktopAssist.handoffStopFailed');
                setError(msg);
                onStopFailedRef.current?.(msg);
            });
        }
    }, [clearAnnotations, clearChangeFlushTimer, t]);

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

    // Immediate teardown when panel hides, switches tab, document hides, disconnects, or epoch changes.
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

    // Clear annotations immediately on capture target / toggle changes.
    useEffect(() => {
        if (activeGenRef.current && activeGenRef.current.captureTargetKey !== (captureTargetKey ?? deviceId)) {
            clearAnnotations();
        }
    }, [captureTargetKey, deviceId, clearAnnotations]);

    useEffect(() => {
        if (!annotationsOn) clearAnnotations();
    }, [annotationsOn, clearAnnotations]);

    useEffect(() => () => teardown('unmount'), [teardown]);

    const sendFrame = useCallback(async (
        current: DesktopAssistanceSessionView,
        trigger: DesktopAssistanceTrigger,
        opts?: { promptOverride?: string; utteranceId?: string },
    ) => {
        if (!controllerConnectionId || !connectionEpoch) return;
        if (inFlightRef.current || (trigger === 'change' && resumablePauseCtrlRef.current.isPaused)) {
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
                        pendingChangeRef.current &&
                        !inFlightRef.current
                    ) {
                        void sendFrame(cur, 'change');
                    }
                }, Math.max(50, minGapMs - elapsedMs));
            }
            return;
        }
        const captured = monitorRef.current?.captureJpeg();
        if (!captured) {
            setError(t('pages.desktopAssist.noVideoFrame'));
            return;
        }
        // Clear previous annotations before issuing a new round.
        clearAnnotations();
        const requestAnnotations = annotationsOnRef.current && Boolean(caps?.annotations_supported);
        const capturedGen: CaptureGeneration = {
            observationId: current.observation_id,
            inputVersion: inputVersionRef.current,
            frameSeq: frameSeqRef.current + 1,
            videoTrackId: captured.videoTrackId,
            connectionEpoch,
            captureTargetKey: captureTargetKey ?? deviceId,
            rawVideoWidth: captured.rawVideoWidth,
            rawVideoHeight: captured.rawVideoHeight,
            orientation: 0,
        };
        const capturedDriftSeq = contentDriftSeqRef.current;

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
        try {
            const resp = await submitObservationFrame({
                observation_id: current.observation_id,
                controller_connection_id: controllerConnectionId,
                connection_epoch: connectionEpoch,
                frame_seq: frameSeqRef.current,
                input_version: inputVersionRef.current,
                trigger,
                prompt_override: opts?.promptOverride,
                utterance_id: opts?.utteranceId,
                image_base64_jpeg: captured.base64,
                width: captured.width,
                height: captured.height,
                include_annotations: requestAnnotations,
            });
            if (sessionRef.current?.observation_id !== current.observation_id) return;
            const safeAnnotations = resp.annotations ?? [];
            const safeProposal = resp.handoff_proposal
                ? {
                    ...resp.handoff_proposal,
                    summary: stripSecretPlaceholders(resp.handoff_proposal.summary),
                    instruction: stripSecretPlaceholders(resp.handoff_proposal.instruction),
                    target_hint: resp.handoff_proposal.target_hint
                        ? stripSecretPlaceholders(resp.handoff_proposal.target_hint)
                        : null,
                }
                : null;
            setAnswers(prev => [
                {
                    id: resp.answer_id,
                    prompt: opts?.promptOverride ?? current.prompt,
                    answer: resp.answer_text,
                    annotations: safeAnnotations,
                    handoffProposal: safeProposal,
                },
                ...prev.slice(0, 19),
            ]);

            // Apply annotations ONLY if captureGeneration and local luma state have not drifted during inference.
            const liveDims = monitorRef.current?.getRawDimensions();
            const liveTrackId = monitorRef.current?.getVideoTrackId();
            const genStillValid = Boolean(
                annotationsOnRef.current
                && safeAnnotations.length > 0
                && contentDriftSeqRef.current === capturedDriftSeq
                && liveDims
                && liveTrackId
                && generationMatches(capturedGen, {
                    observationId: sessionRef.current.observation_id,
                    inputVersion: inputVersionRef.current,
                    videoTrackId: liveTrackId,
                    connectionEpoch,
                    captureTargetKey: captureTargetKey ?? deviceId,
                    rawVideoWidth: liveDims.width,
                    rawVideoHeight: liveDims.height,
                    orientation: 0,
                }),
            );
            if (genStillValid) {
                activeGenRef.current = capturedGen;
                setHasAnnotations(true);
                onAnnotationsChangeRef.current?.(safeAnnotations);
            } else {
                clearAnnotations();
            }

            const updated: DesktopAssistanceSessionView = {
                ...current,
                remaining_images: resp.remaining_images,
                status: resp.completed ? 'completed' : 'active',
                last_answer_id: resp.answer_id,
                last_answer_text: resp.answer_text,
            };
            sessionRef.current = updated;
            setSession(updated);

            if (ttsOnRef.current && resp.tts_available) {
                if (turnTakingRef.current && dictationOnRef.current) {
                    dictationRef.current?.stop();
                }
                if (!playerRef.current) {
                    playerRef.current = new DesktopTtsPlayer(playing => {
                        setIsPlaying(playing);
                        if (!playing && turnTakingRef.current && dictationOnRef.current && sessionRef.current?.status === 'active') {
                            void startDictation(true);
                        }
                    });
                }
                playerRef.current.play(current.observation_id, resp.answer_id, resp.play_generation);
            }
            if (resp.completed) {
                completedSession = true;
                const localTtlMs = computeAskOnceLocalTtlMs(current.expires_at_unix_ms, Date.now());
                const keepWatcher = genStillValid && localTtlMs > 0 && Boolean(videoRef.current && remoteStream);
                teardown('completed', {
                    keepPlayback: ttsOnRef.current && resp.tts_available,
                    keepAnnotationsForWatcher: keepWatcher,
                });
                if (keepWatcher && videoRef.current && remoteStream) {
                    const watcher = new RemoteFrameMonitor();
                    const attached = watcher.attach(videoRef.current, remoteStream, {
                        onChange: () => clearAnnotations(),
                        onTrackLost: () => clearAnnotations(),
                    });
                    if (attached) {
                        watcherMonitorRef.current = watcher;
                        askOnceWatcherTimerRef.current = window.setTimeout(clearAnnotations, localTtlMs);
                    } else {
                        clearAnnotations();
                    }
                }
            }
        } catch (err) {
            setError(err instanceof Error ? err.message : String(err));
        } finally {
            inFlightRef.current = false;
            setBusy(false);
            if (!completedSession && sessionRef.current?.status === 'active') {
                const nextFollowUp = pendingFollowUpRef.current;
                pendingFollowUpRef.current = null;
                if (nextFollowUp) {
                    inputVersionRef.current += 1;
                    void sendFrame(sessionRef.current, 'follow_up', nextFollowUp);
                } else if (pendingChangeRef.current && sessionRef.current.mode === 'continuous_observe') {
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
                                pendingChangeRef.current &&
                                !inFlightRef.current
                            ) {
                                void sendFrame(cur, 'change');
                            }
                        }, remainingGap);
                    }
                }
            }
        }
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [caps?.annotations_supported, caps?.min_image_interval_secs, captureTargetKey, clearAnnotations, clearChangeFlushTimer, connectionEpoch, controllerConnectionId, deviceId, remoteStream, t, teardown, videoRef]);

    const flushPendingChange = useCallback(() => {
        const cur = sessionRef.current;
        if (
            !cur
            || cur.status !== 'active'
            || cur.mode !== 'continuous_observe'
            || !pendingChangeRef.current
            || inFlightRef.current
            || resumablePauseCtrlRef.current.isPaused
        ) {
            return;
        }
        const minGapMs = (caps?.min_image_interval_secs ?? 5) * 1000;
        const remainingGap = Math.max(0, minGapMs - (Date.now() - lastSentAtRef.current));
        if (remainingGap === 0) {
            void sendFrame(cur, 'change');
        } else if (changeFlushTimerRef.current === null) {
            changeFlushTimerRef.current = window.setTimeout(() => {
                changeFlushTimerRef.current = null;
                flushPendingChange();
            }, remainingGap);
        }
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [caps?.min_image_interval_secs]);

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
        if (!skipConfirm && sessionRef.current?.mode === 'continuous_observe' && !autoFollowUpAckRef.current) {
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
                            // `pauseForBargeIn` already stopped playback and invoked `onAbort`.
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
                    // Default path: immediately stop local playback and cancel unfinished host TTS while preserving text.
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
                            if (u.suspected_echo || !u.allow_auto_submit) {
                                setPrompt(u.text);
                                setNotice(t('pages.desktopAssist.echoDraftNotice'));
                                return;
                            }
                            const current = sessionRef.current;
                            if (current && current.status === 'active' && current.mode === 'continuous_observe') {
                                inputVersionRef.current += 1;
                                void sendFrame(current, 'follow_up', { utteranceId: u.utterance_id });
                            } else {
                                setPrompt(u.text);
                            }
                        })
                        .catch(err => {
                            const pauseCtrl = resumablePauseCtrlRef.current;
                            if (capturedPauseSeq !== null && pauseSeqRef.current === capturedPauseSeq && pauseCtrl.isPaused) {
                                pauseCtrl.evaluateOutcome({
                                    nowMs: Date.now(),
                                    empty: false,
                                    suspectedEcho: false,
                                    failed: true,
                                    currentObservationId: null,
                                    currentInputVersion: inputVersionRef.current,
                                    currentPlayGeneration: 0,
                                    sessionValid: false,
                                });
                                pauseSeqRef.current += 1;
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

    const handleStart = async (mode: DesktopAssistanceMode) => {
        if (!controllerConnectionId || !connectionEpoch || !videoRef.current || !remoteStream) {
            setError(t('pages.desktopAssist.noVideoFrame'));
            return;
        }
        if (mode === 'continuous_observe' && dictationOnRef.current && !autoFollowUpAckRef.current) {
            setNotice(t('pages.desktopAssist.autoFollowUpWarning'));
            setAutoFollowUpAck(true);
            autoFollowUpAckRef.current = true;
            return;
        }
        const effectivePrompt = prompt.trim() || t('pages.desktopAssist.defaultObservePrompt');
        if (!prompt.trim() && mode === 'continuous_observe') {
            setPrompt(effectivePrompt);
        }
        const myStartSeq = startSeqRef.current + 1;
        startSeqRef.current = myStartSeq;
        setError(null);
        setNotice(null);
        setBusy(true);
        try {
            const view = await startObservation(
                {
                    device_id: deviceId,
                    controller_connection_id: controllerConnectionId,
                    connection_epoch: connectionEpoch,
                    mode,
                    prompt: effectivePrompt,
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
            sessionRef.current = view;
            setSession(view);
            setRemainingSecs(Math.max(0, Math.ceil((view.expires_at_unix_ms - Date.now()) / 1000)));

            const monitor = monitorRef.current ?? new RemoteFrameMonitor();
            monitorRef.current = monitor;
            const attached = monitor.attach(videoRef.current, remoteStream, {
                onChange: () => {
                    // Decouple drift invalidation from `inFlight` and the 5s upload throttle.
                    contentDriftSeqRef.current += 1;
                    clearAnnotations();
                    const cur = sessionRef.current;
                    if (!cur || cur.status !== 'active' || cur.mode !== 'continuous_observe') return;
                    void sendFrame(cur, 'change');
                },
                onTrackLost: () => teardown('video_track_lost'),
            });
            if (!attached) {
                teardown('no_video_track');
                setError(t('pages.desktopAssist.noVideoFrame'));
                return;
            }

            renewTimerRef.current = window.setInterval(() => {
                const cur = sessionRef.current;
                if (!cur || cur.status !== 'active') return;
                void renewObservation({
                    observation_id: cur.observation_id,
                    controller_connection_id: controllerConnectionId,
                    connection_epoch: connectionEpoch,
                }).catch(() => teardown('lease_expired'));
            }, (caps?.lease_renew_secs ?? 12) * 1000);

            countdownTimerRef.current = window.setInterval(() => {
                const cur = sessionRef.current;
                if (!cur) return;
                const left = Math.max(0, Math.ceil((cur.expires_at_unix_ms - Date.now()) / 1000));
                setRemainingSecs(left);
                if (left === 0) teardown('expired');
            }, 1000);

            setBusy(false);
            await sendFrame(view, 'initial');
        } catch (err) {
            setBusy(false);
            setError(err instanceof Error ? err.message : String(err));
        }
    };

    if (orgId != null) {
        return (
            <div className="text-sm text-muted-foreground">
                {t('pages.desktopAssist.personalOnly')}
            </div>
        );
    }

    const canRun = Boolean(caps?.available && isConnected && isRtcConnected && connectionEpoch && controllerConnectionId && remoteStream);

    return (
        <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto text-sm">
            {!confirmed && (
                <div className="rounded-md border bg-muted/40 p-2.5 text-xs leading-relaxed">
                    <p>{t('pages.desktopAssist.scopeNotice')}</p>
                    <Button
                        type="button"
                        size="sm"
                        className="mt-2"
                        onClick={() => setConfirmed(true)}
                    >
                        {t('pages.desktopAssist.confirmScope')}
                    </Button>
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

            <Textarea
                value={prompt}
                onChange={e => setPrompt(e.target.value)}
                placeholder={t('pages.desktopAssist.defaultObservePrompt')}
                rows={2}
                disabled={busy}
            />

            <div className="flex flex-wrap items-center gap-2">
                {!session ? (
                    <>
                        <Button
                            type="button"
                            size="sm"
                            disabled={!canRun || !confirmed || busy}
                            onClick={() => void handleStart('ask_once')}
                        >
                            {t('pages.desktopAssist.askOnce')}
                        </Button>
                        <Button
                            type="button"
                            size="sm"
                            variant="outline"
                            disabled={!canRun || !confirmed || busy}
                            onClick={() => void handleStart('continuous_observe')}
                        >
                            <Eye className="mr-1 h-3.5 w-3.5" />
                            {t('pages.desktopAssist.continuousObserve')}
                        </Button>
                    </>
                ) : (
                    <>
                        <Button
                            type="button"
                            size="sm"
                            disabled={busy}
                            onClick={() => {
                                inputVersionRef.current += 1;
                                void sendFrame(session, 'follow_up', { promptOverride: prompt.trim() || undefined });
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

            {handoffPreview && (
                <div className="space-y-2 rounded-md border border-primary/40 bg-muted/40 p-2.5 text-xs">
                    <div className="flex items-center justify-between font-medium">
                        <span>{t('pages.desktopAssist.handoffTitle')}</span>
                        <Button
                            type="button"
                            size="sm"
                            variant="ghost"
                            className="h-6 px-1.5"
                            onClick={() => setHandoffPreview(null)}
                        >
                            <X className="h-3.5 w-3.5" />
                        </Button>
                    </div>
                    <div className="rounded border bg-background/60 p-1.5">
                        <div className="text-[11px] text-muted-foreground">
                            {t('pages.desktopAssist.handoffOriginalQuestion')}
                        </div>
                        <div className="whitespace-pre-wrap">{handoffPreview.originalQuestion}</div>
                    </div>
                    <div className="space-y-1">
                        <label className="block text-[11px] font-medium">
                            {handoffPreview.isAiProposal
                                ? t('pages.desktopAssist.handoffAiDraftLabel')
                                : t('pages.desktopAssist.handoffUserDraftLabel')}
                        </label>
                        <Textarea
                            value={handoffPreview.draftText}
                            onChange={e => setHandoffPreview(prev => (prev ? { ...prev, draftText: e.target.value } : null))}
                            rows={3}
                            className="text-xs"
                        />
                    </div>
                    {handoffPreview.targetHint && (
                        <div className="rounded border bg-background/60 p-1.5">
                            <div className="text-[11px] text-muted-foreground">
                                {t('pages.desktopAssist.handoffTargetHintLabel')}
                            </div>
                            <div>{handoffPreview.targetHint}</div>
                        </div>
                    )}
                    <p className="text-[11px] text-muted-foreground">
                        {t('pages.desktopAssist.handoffPolicyNotice')}
                    </p>
                    <div className="flex items-center justify-end gap-2">
                        <Button
                            type="button"
                            size="sm"
                            variant="outline"
                            onClick={() => setHandoffPreview(null)}
                        >
                            {t('pages.desktopAssist.handoffCancel')}
                        </Button>
                        <Button
                            type="button"
                            size="sm"
                            disabled={!handoffPreview.draftText.trim() || !onHandOffToAgent}
                            onClick={() => {
                                const cleaned = handoffPreview.isAiProposal
                                    ? stripSecretPlaceholders(handoffPreview.draftText)
                                    : handoffPreview.draftText.trim();
                                if (!cleaned) return;
                                const handoffId = `da-handoff-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
                                setHandoffPreview(null);
                                // Synchronously stop local capture, dictation, TTS, timers, and clear annotations before handing off.
                                teardown('handoff');
                                onHandOffToAgent?.({
                                    handoffId,
                                    accountKey,
                                    orgId: null,
                                    stableDeviceId: deviceId,
                                    draftText: cleaned,
                                });
                            }}
                        >
                            <Send className="mr-1 h-3 w-3" />
                            {t('pages.desktopAssist.handoffConfirm')}
                        </Button>
                    </div>
                </div>
            )}

            <div className="flex flex-1 flex-col gap-2 overflow-y-auto border-t pt-2">
                {answers.map(item => (
                    <div key={item.id} className="space-y-1.5 rounded-md border bg-card p-2 text-xs">
                        <div className="text-muted-foreground">{item.prompt}</div>
                        <div className="whitespace-pre-wrap">{item.answer}</div>
                        {onHandOffToAgent && (
                            <div className="flex flex-wrap gap-1.5 pt-1">
                                {item.handoffProposal && (
                                    <Button
                                        type="button"
                                        size="sm"
                                        variant="secondary"
                                        className="h-6 px-2 text-xs"
                                        onClick={() => setHandoffPreview({
                                            answerId: item.id,
                                            originalQuestion: item.prompt,
                                            draftText: stripSecretPlaceholders(item.handoffProposal!.instruction),
                                            isAiProposal: true,
                                            targetHint: item.handoffProposal!.target_hint ?? null,
                                        })}
                                    >
                                        {t('pages.desktopAssist.previewHandoff')}
                                    </Button>
                                )}
                                <Button
                                    type="button"
                                    size="sm"
                                    variant="outline"
                                    className="h-6 px-2 text-xs"
                                    onClick={() => setHandoffPreview({
                                        answerId: item.id,
                                        originalQuestion: item.prompt,
                                        draftText: item.prompt,
                                        isAiProposal: false,
                                        targetHint: null,
                                    })}
                                >
                                    {t('pages.desktopAssist.handOffToAgent')}
                                </Button>
                            </div>
                        )}
                    </div>
                ))}
            </div>
        </div>
    );
}
