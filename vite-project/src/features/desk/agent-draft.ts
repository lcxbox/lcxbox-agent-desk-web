// The composer text survives a remount of the agent page, which happens
// when the device target is looked up again after the host reconnected.
const PREFIX = 'ai-agent-draft:';
const SUBMISSION = 'ai-agent-pending:draft:';

// A remount can recover the submitted draft without copying its text into the receipt record.
export function bindSubmittedDraft(scope: string, id: string) {
    try {
        if (readAgentDraft(scope)) sessionStorage.setItem(SUBMISSION + scope, id);
    } catch { /* Live inputs still have their in-memory generation. */ }
}

export function submittedDraft(scope: string, id: string) {
    try {
        return sessionStorage.getItem(SUBMISSION + scope) === id ? readAgentDraft(scope) : '';
    } catch { return ''; }
}

export function forgetSubmittedDraft(scope: string, id: string) {
    try {
        if (sessionStorage.getItem(SUBMISSION + scope) === id) sessionStorage.removeItem(SUBMISSION + scope);
    } catch { /* Storage unavailable. */ }
}

export function readAgentDraft(scope: string): string {
    try {
        return sessionStorage.getItem(PREFIX + scope) ?? '';
    } catch {
        return '';
    }
}

export function writeAgentDraft(scope: string, text: string): void {
    try {
        if (readAgentDraft(scope) !== text) sessionStorage.removeItem(SUBMISSION + scope);
        if (text) sessionStorage.setItem(PREFIX + scope, text);
        else sessionStorage.removeItem(PREFIX + scope);
    } catch {
        // Storage unavailable: the draft lives only in memory.
    }
}
