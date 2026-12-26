import { createContext, useContext } from 'react';

/** The parts of the model provider query the composer reads. */
export type ModelProviderQueryState = {
    isPending: boolean;
    isSuccess: boolean;
    data?: { data?: { active?: { api_key_set?: boolean; model?: string | null } | null } | null };
};

export type AgentReadinessAction = {
    label: string;
    to: string;
};

/** External readiness state injected by a host that manages models centrally. */
export type AgentReadinessState = {
    isPending: boolean;
    ready: boolean;
    message?: string;
    action?: AgentReadinessAction;
};

export const AgentReadinessContext = createContext<AgentReadinessState | undefined>(undefined);

export function useAgentReadiness(): AgentReadinessState | undefined {
    return useContext(AgentReadinessContext);
}

/**
 * Whether the composer must wait for a chat model. Only a host that answers the
 * device-local provider query can report a missing model; a host without that
 * query (the manager keeps models per account) leaves the check to the central,
 * which refuses the turn with its own error.
 */
export function agentModelMissing(query: ModelProviderQueryState): boolean {
    if (query.isPending) return true;
    if (!query.isSuccess) return false;
    const config = query.data?.data?.active;
    return !config?.api_key_set || !config?.model;
}

/**
 * Resolve whether the composer is blocked by readiness. When a host provides
 * `AgentReadinessContext`, it is authoritative and local provider probing is
 * bypassed.
 */
export function resolveAgentReadinessBlocked(
    external: AgentReadinessState | undefined,
    provider: ModelProviderQueryState,
): boolean {
    if (external !== undefined) {
        return external.isPending || !external.ready;
    }
    return agentModelMissing(provider);
}
