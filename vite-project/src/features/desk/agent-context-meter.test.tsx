import { fireEvent, render, screen, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { AgentContextMeter, contextBudgetShare, contextMeterValues, contextRequestBudget, estimateDraftTokens } from './agent-context-meter';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ i18n: { language: 'en' }, t: (key: string, args?: { percent?: number; value?: string }) => `${key}${args?.value ?? args?.percent ?? ''}` }) }));

const baseUsage = {
    usedTokens: 250,
    maxContextTokens: 1000,
    triggerLimitTokens: 800,
    triggerPercent: 80,
    historyUsedTokens: 150,
    historyLimitTokens: 500,
    calibrationPermille: 1000,
    usageSource: 'estimated' as const,
    historyIsEstimated: true,
    breakdown: { messagesTokens: 100, toolsTokens: 40, replayTokens: 0, projectedTokens: 10 },
};

describe('token context meter', () => {
    it('shows calibration delta, source label, and prepared wire bytes footer', async () => {
        const usage = {
            ...baseUsage,
            usageSource: 'provider_anchored' as const,
            historyIsEstimated: false,
            preparedRequestBytes: 1700,
            breakdown: { messagesTokens: 100, toolsTokens: 40, replayTokens: 0, projectedTokens: 10, calibrationDeltaTokens: -20 },
        };
        const view = render(<AgentContextMeter usage={usage} draft="" />);
        fireEvent.click(screen.getByRole('button'));
        const panel = await screen.findByRole('dialog');
        expect(within(panel).getByText('pages.aiAgent.contextMeter.source').nextElementSibling).toHaveTextContent('sourceAnchored');
        expect(within(panel).getByText('pages.aiAgent.contextMeter.breakdown.calibrationDeltaTokens').nextElementSibling).toHaveTextContent('tokens-20');
        expect(within(panel).getByText('pages.aiAgent.contextMeter.preparedBytes').nextElementSibling).toHaveTextContent('bytes1,700');
        expect(within(panel).getByText('pages.aiAgent.contextMeter.prepared')).toBeInTheDocument();
        view.rerender(<AgentContextMeter usage={{ ...usage, usageSource: 'estimated', historyIsEstimated: true }} draft="" />);
        expect(within(panel).getByText('pages.aiAgent.contextMeter.source').nextElementSibling).toHaveTextContent('sourceEstimated');
        expect(within(panel).getByText('pages.aiAgent.contextMeter.estimated')).toBeInTheDocument();
    });

    it('uses maxContextTokens as the ring denominator and share denominator, switching warning color at triggerPercent', async () => {
        const usage = {
            ...baseUsage,
            usedTokens: 800,
            maxContextTokens: 1000,
            triggerLimitTokens: 800,
            triggerPercent: 80,
            historyLimitTokens: 520,
            requestBudget: { systemPromptTokens: 80, toolDefinitionsTokens: 160, skillTokens: 0, otherOverheadTokens: 40 },
        };
        const view = render(<AgentContextMeter usage={usage} draft="" />);
        expect(screen.getByRole('button')).toHaveAttribute('aria-label', expect.stringContaining('percent80'));
        expect(screen.getByRole('button').querySelectorAll('circle')[1]).toHaveClass('text-amber-500');
        fireEvent.click(screen.getByRole('button'));
        const panel = await screen.findByRole('dialog');
        const request = within(within(panel).getByRole('region', { name: 'pages.aiAgent.contextMeter.requestTitle' }));
        expect(request.getByText('pages.aiAgent.contextMeter.request.systemPromptTokens').nextElementSibling).toHaveTextContent('tokens80');
        expect(request.getByText('pages.aiAgent.contextMeter.request.systemPromptTokens').nextElementSibling).toHaveTextContent('share8');
        expect(request.getByText('pages.aiAgent.contextMeter.request.toolDefinitionsTokens').nextElementSibling).toHaveTextContent('share16');
        expect(request.getByText('pages.aiAgent.contextMeter.request.otherOverheadTokens').nextElementSibling).toHaveTextContent('share4');
        view.rerender(<AgentContextMeter usage={{ ...usage, usedTokens: 790 }} draft="" />);
        expect(screen.getByRole('button').querySelectorAll('circle')[1]).toHaveClass('text-primary');
    });

    it('validates the four-client integer identity and rejects unsafe or inconsistent budgets', () => {
        const usage = {
            ...baseUsage,
            maxContextTokens: 1000,
            triggerLimitTokens: 800,
            historyLimitTokens: 450,
            requestBudget: { systemPromptTokens: 80, toolDefinitionsTokens: 160, skillTokens: 70, otherOverheadTokens: 40 },
        };
        expect(contextRequestBudget(usage)).toEqual(usage.requestBudget);
        expect(contextRequestBudget({ ...usage, historyLimitTokens: 520 })).toBeNull();
        expect(contextRequestBudget({ ...usage, triggerLimitTokens: 1100 })).toBeNull();
        expect(contextRequestBudget({ ...usage, historyLimitTokens: 0 })).toBeNull();
        for (const requestBudget of [
            { ...usage.requestBudget, otherOverheadTokens: 39 },
            { ...usage.requestBudget, skillTokens: -1 },
            { ...usage.requestBudget, systemPromptTokens: Number.MAX_SAFE_INTEGER + 1 },
            { ...usage.requestBudget, toolDefinitionsTokens: NaN },
        ]) {
            expect(contextRequestBudget({ ...usage, requestBudget })).toBeNull();
            expect(contextMeterValues({ ...usage, requestBudget }, '')?.remaining).toBe(550);
        }
    });

    it('distinguishes small nonzero shares from zero and avoids premature rounding to 100%', () => {
        expect(contextBudgetShare(0, 1000)).toBe(0);
        expect(contextBudgetShare(2, 16384)).toBe('small');
        expect(contextBudgetShare(1, 1000)).toBe(0.1);
        expect(contextBudgetShare(9999, 10000)).toBe(99.9);
        expect(contextBudgetShare(10000, 10000)).toBe(100);
        expect(contextBudgetShare(-1, 1000)).toBeNull();
        expect(contextBudgetShare(1, 0)).toBeNull();
        expect(contextBudgetShare(1001, 1000)).toBeNull();
    });

    it('estimates draft tokens with ASCII/CJK weights, +4 frame overhead, and calibration permille', () => {
        expect(estimateDraftTokens('', 1000)).toBe(0);
        // "abcd" = 4 ASCII -> ceil(4/4) + 4 = 5 tokens
        expect(estimateDraftTokens('abcd', 1000)).toBe(5);
        // "你好" = 6 non-ASCII bytes -> ceil(6/2) + 4 = 7 tokens
        expect(estimateDraftTokens('你好', 1000)).toBe(7);
        // With 1200 permille: ceil(7 * 1200 / 1000) = 9 tokens
        expect(estimateDraftTokens('你好', 1200)).toBe(9);
        const value = contextMeterValues({ ...baseUsage, calibrationPermille: 1200 }, '你好');
        expect(value).toMatchObject({ percent: 25, remaining: 550, draftTokens: 9, isWarning: false });
    });

    it('shows zero for a measured empty window and rejects invalid limits', () => {
        expect(contextMeterValues({ ...baseUsage, usedTokens: 0 }, '')).toMatchObject({ percent: 0, remaining: 800, draftTokens: 0, isWarning: false });
        expect(contextMeterValues(null, '')).toBeNull();
        expect(contextMeterValues({ ...baseUsage, usedTokens: -1 }, '')).toBeNull();
        expect(contextMeterValues({ ...baseUsage, maxContextTokens: 0 }, '')).toBeNull();
        expect(contextMeterValues({ ...baseUsage, triggerLimitTokens: 1200 }, '')).toBeNull();
    });

    it('clamps overflow and renders provider observation even when usage is invalid', async () => {
        expect(contextMeterValues({ ...baseUsage, usedTokens: 999 }, '')?.percent).toBe(99);
        expect(contextMeterValues({ ...baseUsage, usedTokens: 1200 }, '')).toMatchObject({ percent: 100, remaining: 0, isWarning: true });
        render(<AgentContextMeter usage={{
            ...baseUsage,
            usedTokens: -1,
            latestModelCall: {
                observedAtUnixMs: 1_800_000_000_000, stale: true, inputTokens: 1500,
                clearedThinkingTurns: 2, clearedInputTokens: 700, requestBytes: 900,
            },
        }} draft="" />);
        fireEvent.click(screen.getByRole('button'));
        const panel = await screen.findByRole('dialog');
        expect(within(panel).getByText('pages.aiAgent.contextMeter.inputTokens').nextElementSibling).toHaveTextContent('1,500');
        expect(within(panel).getByText('pages.aiAgent.contextMeter.clearedTokens').nextElementSibling).toHaveTextContent('700');
        expect(within(panel).getByText('pages.aiAgent.contextMeter.stale')).toBeInTheDocument();
        expect(within(panel).getByText('pages.aiAgent.contextMeter.reasoningTokens').nextElementSibling).toHaveTextContent('—');
    });
});
