import { afterEach, expect, it, vi } from 'vitest';
import { fetchGoalBudgetPolicy, type GoalBudgetPolicy } from './goal-budget-policy';

const validPolicy: GoalBudgetPolicy = {
    schemaVersion: 2,
    revision: 3,
    deviceUnavailableMaxMs: 24 * 3_600_000,
    ownerQuestionTimeoutMs: 30_000,
    limits: {
        activeTimeMs: null,
        deadlineMs: 7 * 86_400_000,
        modelTokens: 1_000_000,
        modelCalls: 100,
        toolCalls: 200,
        slices: 20,
        stalledSlices: 3,
    },
};

afterEach(() => {
    vi.restoreAllMocks();
});

it('parses a valid goal budget policy response', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue({
        ok: true,
        json: async () => ({ success: true, data: validPolicy }),
    } as Response);

    const policy = await fetchGoalBudgetPolicy();
    expect(policy).toEqual(validPolicy);
    expect(fetchMock).toHaveBeenCalledWith(
        '/api/my/ai-agent-session/goal/budget-policy',
        { credentials: 'include', cache: 'no-store' },
    );
});

it('rejects responses with invalid schema, out-of-range limits, or HTTP failure', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValueOnce({
        ok: true,
        json: async () => ({ success: true, data: { ...validPolicy, schemaVersion: 1 } }),
    } as Response);
    await expect(fetchGoalBudgetPolicy()).rejects.toThrow('Goal budget policy unavailable');

    vi.spyOn(globalThis, 'fetch').mockResolvedValueOnce({
        ok: true,
        json: async () => ({
            success: true,
            data: { ...validPolicy, limits: { ...validPolicy.limits, stalledSlices: 99 } },
        }),
    } as Response);
    await expect(fetchGoalBudgetPolicy()).rejects.toThrow('Goal budget policy unavailable');

    vi.spyOn(globalThis, 'fetch').mockResolvedValueOnce({
        ok: false,
        json: async () => ({ success: false, message: 'Forbidden' }),
    } as Response);
    await expect(fetchGoalBudgetPolicy()).rejects.toThrow('Forbidden');
});
