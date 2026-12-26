import { describe, expect, it } from 'vitest';
import { agentModelMissing, resolveAgentReadinessBlocked } from './agent-model-readiness';

const answered = (config: { api_key_set?: boolean; model?: string | null }) => ({
    isPending: false, isSuccess: true, data: { data: { active: config } },
});

describe('agentModelMissing', () => {
    it('waits while the provider query is loading', () => {
        expect(agentModelMissing({ isPending: true, isSuccess: false })).toBe(true);
    });

    it('blocks when the host reports no key or no model', () => {
        expect(agentModelMissing(answered({ api_key_set: false, model: 'm' }))).toBe(true);
        expect(agentModelMissing(answered({ api_key_set: true, model: null }))).toBe(true);
        expect(agentModelMissing(answered({ api_key_set: true, model: 'm' }))).toBe(false);
    });

    it('does not block on a host without the provider query', () => {
        expect(agentModelMissing({ isPending: false, isSuccess: false })).toBe(false);
    });
});

describe('resolveAgentReadinessBlocked', () => {
    it('falls back to local agentModelMissing when external context is absent', () => {
        expect(resolveAgentReadinessBlocked(undefined, answered({ api_key_set: false, model: 'm' }))).toBe(true);
        expect(resolveAgentReadinessBlocked(undefined, answered({ api_key_set: true, model: 'm' }))).toBe(false);
    });

    it('uses external readiness state when provided', () => {
        const readyProvider = answered({ api_key_set: true, model: 'm' });
        const missingProvider = answered({ api_key_set: false, model: null });
        expect(resolveAgentReadinessBlocked({ isPending: true, ready: true }, readyProvider)).toBe(true);
        expect(resolveAgentReadinessBlocked({ isPending: false, ready: false }, readyProvider)).toBe(true);
        expect(resolveAgentReadinessBlocked({ isPending: false, ready: true }, missingProvider)).toBe(false);
    });
});
