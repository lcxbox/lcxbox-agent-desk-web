import { useLayoutEffect, useState } from 'react';
import type { SteerTarget } from '@/services/types';

export type AgentInputMode = 'queue' | 'steer';

export function sameSteerTarget(left?: SteerTarget | null, right?: SteerTarget | null) {
    return !!left && !!right && left.anchor === right.anchor && left.phaseVersion === right.phaseVersion
        && left.controlRevision === right.controlRevision && left.inputRevision === right.inputRevision;
}

type Binding = { scope: string; model: string; mode: AgentInputMode; expected?: SteerTarget | null };

/** A preference can follow a conversation, a nonempty draft cannot follow a change of work. */
export function useAgentInputMode(scope: string, model: string, draftKey: string, hasContent: boolean,
    busy: boolean, target?: SteerTarget | null, persist = true) {
    const [composing, setComposing] = useState(false);
    const editing = hasContent || composing;
    const [preferences, setPreferences] = useState<Map<string, AgentInputMode>>(() => new Map());
    const marker = 'ai-agent-steer-draft:' + draftKey;
    const [binding, setBinding] = useState<Binding | null>(() => {
        try {
            if (hasContent && sessionStorage.getItem(marker)) return { scope, model, mode: 'steer' };
        } catch { /* Storage is optional. */ }
        return null;
    });
    const preferred = busy ? preferences.get(scope) ?? 'queue' : 'queue';
    const mode = binding?.mode ?? preferred;
    const expected = mode === 'steer' ? (binding ? binding.expected : target) : undefined;
    const stale = !!binding && (binding.scope !== scope || binding.model !== model
        || (mode === 'steer' && !sameSteerTarget(expected, target)));
    useLayoutEffect(() => {
        if (editing && !binding) setBinding({ scope, model, mode, expected });
        if (!editing && binding) setBinding(null);
        try {
            if (persist && editing && mode === 'steer') sessionStorage.setItem(marker, '1');
            else sessionStorage.removeItem(marker);
        } catch { /* Keep the binding in memory. */ }
    }, [editing, binding, expected, marker, mode, model, persist, scope]);
    function choose(next: AgentInputMode) {
        setPreferences(current => new Map(current).set(scope, next));
        setBinding(editing ? { scope, model, mode: next, expected: next === 'steer' ? target : undefined } : null);
    }
    return { mode, expected, stale, choose, setComposing, binding,
        disabled: stale || (mode === 'steer' && !target), visible: busy || stale || mode === 'steer' };
}
