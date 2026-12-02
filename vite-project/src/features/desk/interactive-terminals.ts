import { useSyncExternalStore } from 'react';

/**
 * Permission requests whose interactive terminal is held open on this page.
 * An approved request stays with the open cards while its terminal is shown:
 * unmounting the card closes the carrier, which stops the command.
 */
const held = new Set<string>();
const listeners = new Set<() => void>();
let snapshot: ReadonlySet<string> = new Set();

function publish() {
    snapshot = new Set(held);
    for (const listener of listeners) listener();
}

export function holdInteractiveTerminal(requestId: string) {
    if (held.has(requestId)) return;
    held.add(requestId);
    publish();
}

export function releaseInteractiveTerminal(requestId: string) {
    if (held.delete(requestId)) publish();
}

function subscribe(listener: () => void) {
    listeners.add(listener);
    return () => { listeners.delete(listener); };
}

export function useHeldInteractiveTerminals(): ReadonlySet<string> {
    return useSyncExternalStore(subscribe, () => snapshot);
}
