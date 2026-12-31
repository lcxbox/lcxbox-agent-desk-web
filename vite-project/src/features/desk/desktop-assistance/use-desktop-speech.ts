import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { issueTtsTicket, transcribeUtterance, type DesktopTarget } from './api';
import { DesktopDictationController, DesktopTtsPlayer } from './voice';
import { stripSecretPlaceholders } from './annotation-state';
import type { AiAgentMessage } from '../use-ai-agent-chat';

export function useDesktopSpeech(target: DesktopTarget | undefined, remoteMicActive: boolean,
    question: string, setQuestion: (text: string) => void, report: (message: string) => void) {
    const { t } = useTranslation();
    const dictation = useRef<DesktopDictationController | null>(null);
    const transcription = useRef<AbortController | null>(null);
    const ticket = useRef<AbortController | null>(null);
    const player = useRef<DesktopTtsPlayer | null>(null);
    const playGeneration = useRef(0);
    const [playing, setPlaying] = useState<string>();
    const [reading, setReading] = useState(false);
    const [recording, setRecording] = useState(false);
    const [transcribing, setTranscribing] = useState(false);
    const latest = useRef(question);
    latest.current = question;

    const stopRecording = useCallback(() => {
        dictation.current?.stop();
        dictation.current = null;
        transcription.current?.abort();
        transcription.current = null;
        setRecording(false);
        setTranscribing(false);
    }, []);
    const stopPlayback = useCallback(() => {
        ticket.current?.abort();
        ticket.current = null;
        player.current?.stop(true);
        player.current = null;
        setPlaying(undefined);
    }, []);
    const stop = useCallback(() => {
        stopRecording();
        stopPlayback();
    }, [stopRecording, stopPlayback]);

    useLayoutEffect(() => {
        setReading(false);
        return stop;
    }, [target, stop]);
    useEffect(() => {
        if (remoteMicActive) stopRecording();
    }, [remoteMicActive, stopRecording]);

    const toggleMic = async () => {
        if (recording || transcribing) return stopRecording();
        if (!target || remoteMicActive) return;
        report('');
        stopPlayback();
        const controller = new DesktopDictationController();
        dictation.current = controller;
        setRecording(true);
        const fail = () => {
            if (dictation.current !== controller) return;
            stopRecording();
            report(t('pages.desktopAssist.speechFailed'));
        };
        try {
            await controller.start({
                onSpeechRealStart: stopPlayback,
                onError: fail,
                onUtteranceTimeout: fail,
                onUtterance: wav => {
                    if (dictation.current !== controller) return;
                    stopRecording();
                    const abort = new AbortController();
                    transcription.current = abort;
                    setTranscribing(true);
                    void transcribeUtterance({ wav_base64: wav }, abort.signal).then(result => {
                        if (abort.signal.aborted || !result.text || result.empty) return;
                        if (latest.current !== question) {
                            report(t('pages.desktopAssist.draftChanged'));
                            return;
                        }
                        const safeText = stripSecretPlaceholders(result.text);
                        if (!safeText) return;
                        const text = question ? question + ' ' + safeText : safeText;
                        setQuestion(text);
                        if (result.suspected_echo || !result.allow_auto_submit) report(t('pages.desktopAssist.echoDraftNotice'));
                    }).catch(() => {
                        if (!abort.signal.aborted) report(t('pages.desktopAssist.speechFailed'));
                    }).finally(() => {
                        if (transcription.current === abort) {
                            transcription.current = null;
                            setTranscribing(false);
                        }
                    });
                },
            });
        } catch { fail(); }
    };

    const play = useCallback(async (message: Pick<AiAgentMessage, 'id' | 'turnId'>) => {
        if (!target || dictation.current || transcription.current) return;
        stopPlayback();
        if (playing === message.id) return;
        const abort = new AbortController();
        ticket.current = abort;
        setPlaying(message.id);
        const fail = () => {
            if (ticket.current !== abort) return;
            stopPlayback();
            report(t('pages.desktopAssist.speechFailed'));
        };
        try {
            const value = await issueTtsTicket({
                observation_id: target.device_id, root_conversation_id: target.conversation_id,
                controller_connection_id: target.controller_connection_id, connection_epoch: target.connection_epoch,
                turn_id: message.turnId ?? '', message_id: message.id, play_generation: ++playGeneration.current,
            }, abort.signal);
            if (abort.signal.aborted) return;
            const next = new DesktopTtsPlayer(active => {
                if (ticket.current === abort && !active) setPlaying(undefined);
            }, fail);
            player.current = next;
            next.play(value.observation_id, message.id, value.play_generation, {
                ticket: value.ticket, turnId: message.turnId ?? undefined, messageId: message.id,
            });
        } catch { fail(); }
    }, [target, playing, stopPlayback, report, t]);

    return { stop, play, stopPlayback, playing, toggleMic, recording, transcribing, reading, setReading };
}
