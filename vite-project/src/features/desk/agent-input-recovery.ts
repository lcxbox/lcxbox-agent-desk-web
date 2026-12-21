import { forgetSubmittedDraft } from './agent-draft';
import type { AiAgentAsk, MainRequestReceipt, SteerTarget } from '@/services/types';

export const REQUEST_QUEUE_PATH = '/api/my/ai-agent-session/requests';
const PENDING_PREFIX = 'ai-agent-pending:';

export type PendingInputIdentity = {
    clientMessageId: string;
    intent: AiAgentAsk['intent'];
    session?: string;
    requestId?: string;
};

export type Promotion = { expected: SteerTarget; state: 'sending' | 'checking' | 'failed' };

function identityKey(scope: string, conversation: string) {
    return PENDING_PREFIX + JSON.stringify([scope, conversation]);
}

export function readInputIdentities(scope: string, conversation: string): PendingInputIdentity[] {
    try {
        const entries = JSON.parse(sessionStorage.getItem(identityKey(scope, conversation)) ?? '[]');
        return Array.isArray(entries) ? entries : [];
    } catch { return []; }
}

export function storeInputIdentity(scope: string, conversation: string, id: string, entry?: PendingInputIdentity) {
    if (!scope) return;
    const key = identityKey(scope, conversation);
    const identities = readInputIdentities(scope, conversation).filter(item => item.clientMessageId !== id);
    if (entry) identities.push(entry);
    else forgetSubmittedDraft(scope, id);
    try {
        if (identities.length) sessionStorage.setItem(key, JSON.stringify(identities));
        else sessionStorage.removeItem(key);
    } catch { /* Retain the live submission only. */ }
}

export function forgetInputIdentities(scope: string, conversation: string) {
    try { sessionStorage.removeItem(identityKey(scope, conversation)); } catch { /* Storage unavailable. */ }
}

/** A later login must not inherit an earlier login's unresolved submissions. */
export function clearPendingAgentInputs() {
    try {
        for (let index = sessionStorage.length - 1; index >= 0; index--) {
            const key = sessionStorage.key(index);
            if (key?.startsWith(PENDING_PREFIX)) sessionStorage.removeItem(key);
        }
    } catch { /* Storage unavailable. */ }
}

/** Null means an authoritative lookup found no receipt. Undefined means the read failed. */
export async function lookupInput(identity: PendingInputIdentity, conversation: string, deskId: string, signal?: AbortSignal) {
    const query = identity.session ? new URLSearchParams({ session: identity.session })
        : new URLSearchParams(deskId ? { connection: deskId, conversation } : { conversation });
    if (identity.requestId) query.set('request', identity.requestId);
    else query.set('clientMessageId', identity.clientMessageId);
    const controller = new AbortController();
    const abort = () => controller.abort();
    signal?.addEventListener('abort', abort, { once: true });
    const timeout = window.setTimeout(() => controller.abort(), 30_000);
    try {
        const response = await fetch(`${REQUEST_QUEUE_PATH}?${query}`, {
            credentials: 'include', cache: 'no-store', headers: { Accept: 'application/json' },
            signal: controller.signal,
        });
        const body = response.ok ? await response.json() : null;
        if (body?.success !== true || !Array.isArray(body.data?.items)
            || (identity.session && identity.session !== body.data.sessionId)) return undefined;
        const receipt = (body.data.items as MainRequestReceipt[]).find(item => item.clientMessageId === identity.clientMessageId
            && (!identity.requestId || item.requestId === identity.requestId));
        return receipt ?? null;
    } catch { return undefined; } finally {
        window.clearTimeout(timeout);
        signal?.removeEventListener('abort', abort);
    }
}
