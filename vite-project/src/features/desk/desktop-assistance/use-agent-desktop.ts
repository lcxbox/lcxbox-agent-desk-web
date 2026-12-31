import { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from 'react';
import { useTranslation } from 'react-i18next';
import { agentMessageId } from '../agent-native-ids';
import type { AiAgentEvent } from '../ai-agent-event';
import type { useAiAgentChat } from '../use-ai-agent-chat';
import { SIGNALING_TYPE_CODE_DESKTOP_OBSERVATION_STATE_CHANGED } from '../constants';
import type { ControlAction, DesktopSubmission, ExecutionScope } from './api';
import { useDesktopControl, type AgentDesktop } from './use-desktop-control';
import { useDesktopFrame } from './use-desktop-frame';
import { useDesktopSpeech } from './use-desktop-speech';

type Chat = Pick<ReturnType<typeof useAiAgentChat>, 'conversationKey' | 'ensureConversation' | 'readOnlySession'
    | 'controlRevision' | 'acceptedInput' | 'stopping' | 'turnRunning' | 'deliveryState' | 'messages'>;

export function useAgentDesktop(desktop: AgentDesktop | undefined, deviceId: string,
    chat: Chat, events: RefObject<((event: AiAgentEvent) => void) | undefined>,
    question: string, setQuestion: (text: string) => void) {
    const { t } = useTranslation();
    const [notice, setNotice] = useState('');
    const [uploading, setUploading] = useState(false);
    const operation = useRef<AbortController | null>(null);
    const acceptedFrame = useRef<{ message: string; previewId: string } | null>(null);
    const { target, control, caps, change, pending, unconfirmed, error } = useDesktopControl(
        desktop, deviceId, chat.conversationKey, chat.ensureConversation, chat.readOnlySession, chat.controlRevision,
    );
    const frame = useDesktopFrame(desktop, target, setNotice);
    const speech = useDesktopSpeech(desktop?.open ? target : undefined, !!desktop?.remoteMicActive,
        question, setQuestion, setNotice);
    const active = !chat.readOnlySession && !!target && !!control && !pending && !unconfirmed && !control.paused;
    const locked = !active || speech.recording || speech.transcribing || frame.expired || frame.capturing || frame.preview?.selecting || uploading;
    const cancelUpload = useCallback(() => {
        operation.current?.abort();
        operation.current = null;
        setUploading(false);
    }, []);
    const stopMedia = useCallback(() => {
        cancelUpload();
        frame.expire();
        speech.stop();
    }, [cancelUpload, frame.expire, speech.stop]);

    useLayoutEffect(() => {
        if (!desktop) return;
        if (!desktop.open || !target || control?.paused || unconfirmed || chat.stopping || chat.readOnlySession) stopMedia();
    }, [desktop?.open, target, control?.paused, unconfirmed, chat.stopping, chat.readOnlySession, stopMedia]);

    const previousControl = useRef(control);
    useLayoutEffect(() => {
        const last = previousControl.current;
        previousControl.current = control;
        if (last && (!control || control.mode_revision !== last.mode_revision
            || control.control_revision !== last.control_revision)) stopMedia();
    }, [control, stopMedia]);

    useLayoutEffect(() => {
        frame.invalidate();
    }, [chat.conversationKey, frame.invalidate]);

    useLayoutEffect(() => cancelUpload, [target, frame.preview, control, cancelUpload]);
    useEffect(() => {
        setNotice('');
        acceptedFrame.current = null;
    }, [target]);

    const command = useCallback((action: ControlAction, scope?: ExecutionScope) => {
        if (action !== 'status') stopMedia();
        void change(action, scope);
    }, [change, stopMedia]);

    const subscribe = desktop?.signaling.subscribe;
    useEffect(() => {
        if (!subscribe) return;
        let lastEscape: number | undefined;
        const keydown = (event: KeyboardEvent) => {
            if (event.key !== 'Escape' || event.repeat) return;
            const now = performance.now();
            if (lastEscape !== undefined && now - lastEscape <= 500) {
                lastEscape = undefined;
                command('emergency_stop');
            } else lastEscape = now;
        };
        const hide = () => {
            if (document.hidden) stopMedia();
        };
        window.addEventListener('keydown', keydown, true);
        document.addEventListener('visibilitychange', hide);
        const off = subscribe(message => {
            if (message.signaling_type !== SIGNALING_TYPE_CODE_DESKTOP_OBSERVATION_STATE_CHANGED) return;
            const revoke = message.signaling_data;
            if (revoke?.controller_connection_id && revoke.controller_connection_id !== target?.controller_connection_id) return;
            if (revoke?.connection_epoch && revoke.connection_epoch !== target?.connection_epoch) return;
            stopMedia();
        });
        return () => {
            off();
            window.removeEventListener('keydown', keydown, true);
            document.removeEventListener('visibilitychange', hide);
        };
    }, [subscribe, command, target, stopMedia]);

    const [autoAnswer, setAutoAnswer] = useState<{ id?: string | null; turn?: string | null }>();
    useLayoutEffect(() => {
        if (!desktop) return;
        events.current = event => {
            if (event.kind === 'answer' && desktop.open && active && !document.hidden) {
                frame.answer(event);
                if (speech.reading && (event.message_id || event.turn_id)) {
                    setAutoAnswer({ id: event.message_id, turn: event.turn_id });
                }
            } else if (event.kind === 'message_retracted' || event.kind === 'retracted' || event.kind === 'error') {
                frame.clearAnnotations();
                setAutoAnswer(undefined);
                speech.stopPlayback();
            }
        };
        return () => { events.current = undefined; };
    });
    useEffect(() => {
        if (!autoAnswer) return;
        if (!active || !speech.reading || !desktop?.open) {
            setAutoAnswer(undefined);
            return;
        }
        const answer = chat.messages.find(item => item.role === 'assistant' && item.finalAnswer
            && (autoAnswer.id ? autoAnswer.id === item.id : autoAnswer.turn === item.turnId));
        if (answer) {
            setAutoAnswer(undefined);
            void speech.play(answer);
        }
    }, [autoAnswer, active, desktop?.open, speech.reading, speech.play, chat.messages]);

    useEffect(() => {
        const sent = acceptedFrame.current;
        if (!sent || chat.acceptedInput?.id !== sent.message) return;
        acceptedFrame.current = null;
        if (frame.preview?.id === sent.previewId || frame.expired) frame.remove();
    }, [chat.acceptedInput, frame.preview, frame.expired, frame.remove]);

    const prepare = (message = agentMessageId()): DesktopSubmission | undefined => {
        if (!target || !control || locked) return;
        return {
            conversation: target.conversation_id, message,
            desktop: {
                controller_connection_id: target.controller_connection_id, connection_epoch: target.connection_epoch,
                execution_scope: control.execution_scope, mode_revision: control.mode_revision, control_revision: control.control_revision,
            },
        };
    };

    const send = async (isCurrent: () => boolean, dispatch: (submission: DesktopSubmission) => boolean) => {
        if (operation.current) return;
        const prepared = prepare();
        if (!prepared) return;
        const abort = new AbortController();
        operation.current = abort;
        setNotice('');
        try {
            if (frame.preview) {
                setUploading(true);
                prepared.desktop.frame_ref_id = await frame.upload(prepared.message, !!caps?.annotations_supported, abort.signal);
                if (abort.signal.aborted) return;
                if (!isCurrent()) {
                    frame.expire();
                    setNotice(t('pages.desktopAssist.draftChanged'));
                    return;
                }
                acceptedFrame.current = { message: prepared.message, previewId: frame.preview.id };
            } else frame.clearAnnotations();
            if (!dispatch(prepared)) {
                if (frame.preview) frame.expire();
                setNotice(t('pages.desktopAssist.draftChanged'));
            }
        } catch (e) {
            if (abort.signal.aborted) return;
            if (frame.preview) frame.expire();
            setNotice(e instanceof Error ? e.message : t('pages.desktopAssist.frameExpired'));
        } finally {
            if (operation.current === abort) {
                operation.current = null;
                setUploading(false);
            }
        }
    };

    return { target, control, caps, command, pending, unconfirmed, active, locked, error, notice, setNotice,
        frame, speech, uploading, send, prepare, running: chat.turnRunning };
}

export type AgentDesktopState = ReturnType<typeof useAgentDesktop>;
