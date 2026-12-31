import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { AiAgentEvent } from '../ai-agent-event';
import type { AgentDesktop } from './use-desktop-control';
import { RemoteFrameMonitor, type CapturedJpeg } from './frame-capture';
import type { DesktopAssistanceFocusRegion } from './annotation-state';
import { previewFrame, submitObservationFrame, type DesktopTarget } from './api';

export type FramePreview = {
    id: string;
    image: CapturedJpeg;
    expires: number;
    selecting: boolean;
    drift: number;
    focus?: DesktopAssistanceFocusRegion;
};

export function useDesktopFrame(desktop: AgentDesktop | undefined, target: DesktopTarget | undefined,
    report: (message: string) => void) {
    const { t } = useTranslation();
    const [preview, setPreview] = useState<FramePreview>();
    const [expired, setExpired] = useState(false);
    const attached = useRef(false);
    const annotationTimer = useRef<number | null>(null);
    const [capturing, setCapturing] = useState(false);
    const [annotationsOn, setAnnotationsOn] = useState(true);
    const capture = useRef<AbortController | null>(null);
    const monitor = useRef<RemoteFrameMonitor | null>(null);
    const sentFrame = useRef<string | null>(null);
    const drift = useRef(0);
    const onAnnotations = desktop?.onAnnotations;
    const clearAnnotations = useCallback(() => {
        drift.current += 1;
        sentFrame.current = null;
        if (annotationTimer.current !== null) window.clearTimeout(annotationTimer.current);
        annotationTimer.current = null;
        if (!attached.current) {
            monitor.current?.detach();
            monitor.current = null;
        }
        onAnnotations?.([]);
    }, [onAnnotations]);

    const remove = useCallback(() => {
        attached.current = false;
        setExpired(false);
        capture.current?.abort();
        capture.current = null;
        setCapturing(false);
        setPreview(undefined);
        if (!sentFrame.current) {
            monitor.current?.detach();
            monitor.current = null;
        }
    }, []);

    const invalidate = useCallback(() => {
        remove();
        clearAnnotations();
    }, [remove, clearAnnotations]);

    const expire = useCallback(() => {
        if (!attached.current && !capture.current) return clearAnnotations();
        invalidate();
        setExpired(true);
    }, [invalidate, clearAnnotations]);

    useLayoutEffect(() => expire, [target, desktop?.videoSource, desktop?.remoteStream, desktop?.videoReady, expire]);

    useEffect(() => {
        if (!annotationsOn) clearAnnotations();
    }, [annotationsOn, clearAnnotations]);

    useEffect(() => {
        if (!preview) return;
        const timer = window.setTimeout(() => {
            expire();
        }, Math.max(0, preview.expires - Date.now()));
        return () => window.clearTimeout(timer);
    }, [preview, expire]);

    useEffect(() => {
        const video = desktop?.videoRef.current;
        if (!video) return;
        video.addEventListener('resize', expire);
        window.addEventListener('orientationchange', expire);
        return () => {
            video.removeEventListener('resize', expire);
            window.removeEventListener('orientationchange', expire);
        };
    }, [desktop?.videoRef, desktop?.remoteStream, expire]);

    const take = async (selecting: boolean) => {
        if (!target || !desktop?.videoReady || !desktop.remoteStream || !desktop.videoRef.current) return;
        invalidate();
        const operation = new AbortController();
        capture.current = operation;
        setCapturing(true);
        report('');
        try {
            const permit = await previewFrame(target, operation.signal);
            if (operation.signal.aborted) return;
            attached.current = true;
            const changes = drift.current;
            const watcher = new RemoteFrameMonitor();
            monitor.current = watcher;
            const video = desktop.videoRef.current;
            if (!video || !watcher.attach(video, desktop.remoteStream, {
                onChange: clearAnnotations,
                onTrackLost: expire,
            })) throw new Error(t('pages.desktopAssist.noVideoFrame'));
            const image = await watcher.captureJpegBlob();
            if (operation.signal.aborted) return;
            if (!image || image.videoTrackId !== watcher.getVideoTrackId() || permit.expires_at_unix_ms <= Date.now()) {
                throw new Error(t('pages.desktopAssist.noVideoFrame'));
            }
            setPreview({ id: permit.observation_id, image, expires: permit.expires_at_unix_ms, selecting, drift: changes });
        } catch (error) {
            if (!operation.signal.aborted) {
                expire();
                report(error instanceof Error ? error.message : t('pages.desktopAssist.noVideoFrame'));
            }
        } finally {
            if (capture.current === operation) {
                capture.current = null;
                setCapturing(false);
            }
        }
    };

    const upload = async (messageId: string, includeAnnotations: boolean, signal: AbortSignal) => {
        if (!preview || !target || preview.selecting || preview.expires <= Date.now()
            || monitor.current?.getVideoTrackId() !== preview.image.videoTrackId) {
            throw new Error(t('pages.desktopAssist.frameExpired'));
        }
        const { image } = preview;
        const result = await submitObservationFrame({
            observation_id: preview.id,
            controller_connection_id: target.controller_connection_id,
            connection_epoch: target.connection_epoch,
            request_id: messageId, input_kind: 'owner_new_request', trigger: 'initial',
            frame_seq: 1, input_version: 1, width: image.width, height: image.height,
            include_annotations: includeAnnotations && annotationsOn, user_focus_region: preview.focus,
        }, image.blob, signal);
        if (signal.aborted || preview.expires <= Date.now() || result.request_id !== messageId
            || result.observation_id !== preview.id || !result.frame_ref?.frame_ref_id) {
            throw new Error(t('pages.desktopAssist.frameExpired'));
        }
        if (preview.drift === drift.current && includeAnnotations && annotationsOn) {
            sentFrame.current = result.frame_ref.frame_ref_id;
            if (annotationTimer.current !== null) window.clearTimeout(annotationTimer.current);
            annotationTimer.current = window.setTimeout(clearAnnotations, 60_000);
        }
        return result.frame_ref.frame_ref_id;
    };

    const answer = (event: AiAgentEvent) => {
        const annotations = event.desktop_annotations;
        if (!annotationsOn || !annotations || annotations.frame_ref_id !== sentFrame.current) return;
        onAnnotations?.(annotations.items);
    };

    return { expired, expire, preview, setPreview, capturing, take, upload, remove, invalidate, answer, clearAnnotations, annotationsOn, setAnnotationsOn };
}
