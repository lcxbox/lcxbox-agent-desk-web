import { useCallback, useEffect, useRef, useState } from 'react';
import { v4 } from 'uuid';

import {
    SIGNALING_TYPE_CODE_AI_AGENT_OBJECT_CONTEXT_UPDATED,
    SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
} from '@/features/desk/constants';
import { signalingFailure, type SignalingSubscriber } from '@/features/desk/use-desk-signaling';

export type AgentTerminalObjectRef = {
    token: string;
    snapshot_id: string;
    object_kind: 'terminal_output';
    expires_at: string;
};

type ConversationTarget = 'fixed_device' | 'selectable_devices';

type Props = {
    deskId: string;
    personalScope?: string;
    subscribe: (handler: SignalingSubscriber) => () => void;
    sendMessage: (
        type: number,
        data: unknown,
        connectionId?: string,
        requestId?: string,
    ) => string;
};

function storageKey(deskId: string) {
    return `ai-agent-conversation:${deskId}`;
}

export function useAiAgentTerminalContext({ deskId, personalScope, subscribe, sendMessage }: Props) {
    const [target, setTarget] = useState<ConversationTarget>();
    const [pending, setPending] = useState(false);
    const [added, setAdded] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const requestId = useRef<string | null>(null);
    const timer = useRef<number | null>(null);

    useEffect(() => subscribe((message) => {
        if (
            message.signaling_type !==
                SIGNALING_TYPE_CODE_AI_AGENT_OBJECT_CONTEXT_UPDATED
            || message.request_id !== requestId.current
        ) return;
        if (timer.current !== null) window.clearTimeout(timer.current);
        timer.current = null;
        requestId.current = null;
        // A refused update is answered with the envelope failure and no ack.
        const ack = message.signaling_data as { error?: string | null } | null;
        const failure = signalingFailure(message);
        const error = ack?.error ?? (failure || !ack ? failure?.message ?? 'failed' : null);
        setPending(false);
        setAdded(!error);
        setError(error);
    }), [subscribe]);

    useEffect(() => () => {
        if (timer.current !== null) window.clearTimeout(timer.current);
    }, []);

    const attach = useCallback((
        objectRef: AgentTerminalObjectRef,
        conversationTarget: ConversationTarget = 'fixed_device',
    ) => {
        if (requestId.current) return false;
        const scope = conversationTarget === 'selectable_devices' ? personalScope : deskId;
        if (!scope) return false;
        let conversationId: string;
        try {
            const previous = localStorage.getItem(storageKey(scope));
            if (!previous && conversationTarget === 'selectable_devices') return false;
            conversationId = previous ?? v4();
            localStorage.setItem(storageKey(scope), conversationId);
        } catch {
            if (conversationTarget === 'selectable_devices') return false;
            conversationId = v4();
        }
        setTarget(conversationTarget);
        setPending(true);
        setAdded(false);
        setError(null);
        requestId.current = sendMessage(
            SIGNALING_TYPE_CODE_UPDATE_AI_AGENT_OBJECT_CONTEXT,
            {
                conversation_id: conversationId,
                client_request_id: v4(),
                conversation_target: conversationTarget,
                operation: {
                    kind: 'attach_terminal_output',
                    object_ref: objectRef,
                    display_summary: 'Recent output from the current terminal',
                },
            },
            deskId,
        );
        timer.current = window.setTimeout(() => {
            requestId.current = null;
            timer.current = null;
            setPending(false);
            setError('timeout');
        }, 10_000);
        return true;
    }, [deskId, personalScope, sendMessage]);

    let personalAvailable = false;
    try {
        personalAvailable = !!personalScope && !!localStorage.getItem(storageKey(personalScope));
    } catch {
        // Access to local preferences may be disabled.
    }
    return { attach, target, pending, added, error, personalAvailable };
}
