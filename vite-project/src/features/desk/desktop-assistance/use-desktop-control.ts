import { useCallback, useEffect, useRef, useState, type RefObject } from 'react';
import { useTranslation } from 'react-i18next';
import type { useDeskSignaling } from '../use-desk-signaling';
import type { DesktopAssistanceAnnotation } from './annotation-state';
import {
    desktopControl, fetchCapabilities, type ControlAction, type DesktopAssistanceCapabilities,
    type DesktopControl, type DesktopTarget, type ExecutionScope,
} from './api';

export type AgentDesktop = {
    signaling: ReturnType<typeof useDeskSignaling>;
    connectionEpoch: string | null;
    videoRef: RefObject<HTMLVideoElement | null>;
    remoteStream: MediaStream | null;
    videoSource: string;
    videoReady: boolean;
    remoteMicActive: boolean;
    controls: RefObject<HTMLDivElement | null>;
    open: boolean;
    minimized: boolean;
    onExpand: () => void;
    onAnnotations: (items: DesktopAssistanceAnnotation[]) => void;
};

export function desktopSource(desktop?: AgentDesktop) {
    if (!desktop) return undefined;
    const { controllerConnectionId, isConnected } = desktop.signaling;
    return isConnected && controllerConnectionId && desktop.connectionEpoch ? {
        controller_connection_id: controllerConnectionId,
        connection_epoch: desktop.connectionEpoch,
    } : null;
}

const defaults: DesktopControl = { execution_scope: 'executable', mode_revision: 0, control_revision: 0, paused: false };

export function useDesktopControl(desktop: AgentDesktop | undefined, deviceId: string, conversationKey: string,
    ensureConversation: () => string, readOnly: boolean, snapshotRevision: number | undefined) {
    const { t } = useTranslation();
    const source = desktopSource(desktop);
    const [target, setTarget] = useState<DesktopTarget>();
    const [control, setControl] = useState<DesktopControl>();
    const [caps, setCaps] = useState<DesktopAssistanceCapabilities>();
    const [error, setError] = useState('');
    const [pending, setPending] = useState(false);
    const current = useRef<DesktopControl>(defaults);
    const lastConversation = useRef<string | null>(null);
    const request = useRef<AbortController | null>(null);
    const emergencyPending = useRef(false);
    const [unconfirmed, setUnconfirmed] = useState(false);
    const open = desktop?.open;

    useEffect(() => {
        current.current = defaults;
        // A view-only archive must not disable connection-wide emergency stop.
        if (source && deviceId && !readOnly) lastConversation.current = ensureConversation();
        setTarget(source && deviceId && lastConversation.current
            ? { ...source, device_id: deviceId, conversation_id: lastConversation.current } : undefined);
        setControl(undefined);
        setError('');
        setPending(false);
        return () => {
            request.current?.abort();
            request.current = null;
        };
    }, [source?.controller_connection_id, source?.connection_epoch, deviceId, conversationKey, ensureConversation, readOnly]);

    useEffect(() => {
        setCaps(undefined);
        if (!target || !open) return;
        const abort = new AbortController();
        void fetchCapabilities(abort.signal).then(value => {
            if (!abort.signal.aborted) setCaps(value);
        }).catch(() => { /* Optional media failures do not block ordinary text. */ });
        return () => abort.abort();
    }, [target, open]);

    const change = useCallback(async (action: ControlAction, scope?: ExecutionScope) => {
        const emergency = action === 'emergency_stop';
        if (!target) {
            if (emergency) setUnconfirmed(true);
            return;
        }
        if (emergencyPending.current || (request.current && action === 'status')) return;
        request.current?.abort();
        const abort = new AbortController();
        request.current = abort;
        if (emergency) {
            emergencyPending.current = true;
            setUnconfirmed(true);
        }
        if (action !== 'status') setPending(true);
        const timer = window.setTimeout(() => abort.abort(), 10_000);
        try {
            const next = await desktopControl(target, action, current.current, scope, abort.signal);
            if (request.current !== abort) return;
            current.current = next;
            setControl(prev => prev && prev.control_revision === next.control_revision
                && prev.mode_revision === next.mode_revision && prev.execution_scope === next.execution_scope
                && prev.paused === next.paused ? prev : next);
            setError('');
            if (emergency) setUnconfirmed(false);
        } catch {
            if (request.current === abort) {
                setControl(undefined);
                setError(t('pages.desktopAssist.controlFailed'));
            }
        } finally {
            window.clearTimeout(timer);
            if (emergency) emergencyPending.current = false;
            if (request.current === abort) {
                request.current = null;
                setPending(false);
            }
        }
    }, [target, t]);

    useEffect(() => {
        if (!target) return;
        const refresh = () => void change('status');
        refresh();
        if (!open) return;
        const timer = window.setInterval(refresh, 5000);
        window.addEventListener('focus', refresh);
        return () => {
            window.clearInterval(timer);
            window.removeEventListener('focus', refresh);
        };
    }, [target, open, snapshotRevision, change]);

    return { target, control, caps, change, pending, unconfirmed, error };
}
