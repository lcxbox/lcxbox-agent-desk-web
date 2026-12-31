import { describe, expect, it } from 'vitest';
import type { TFunction } from 'i18next';

import { deskErrorCodeEnum } from '@/services/types';
import { agentErrorMessage } from './agent-error-i18n';

const t = ((key: string) => `t:${key}`) as unknown as TFunction;

describe('agentErrorMessage', () => {
    it('distinguishes a saved collaboration answer from other observation expiry', () => {
        const code = deskErrorCodeEnum.DESKTOP_ASSISTANCE_SESSION_EXPIRED;
        expect(agentErrorMessage(t, code, 'Your answer was saved. The original desktop observation is unavailable. Observe the desktop again to continue.', ''))
            .toBe('t:pages.desktopAssist.answerSavedExpired');
        expect(agentErrorMessage(t, code, 'The question closed', '')).toBe('t:pages.desktopAssist.observeAgain');
    });

    it.each([
        [deskErrorCodeEnum.SCHEDULE_MODEL_BUDGET_EXCEEDED, 'pages.agentError.scheduleModelBudgetExceeded'],
        [deskErrorCodeEnum.RATE_LIMITED, 'pages.agentError.aiRateDisabled'],
        [
            deskErrorCodeEnum.AI_CONTEXT_LIMIT_EXCEEDED,
            'pages.agentError.aiContextLimitExceeded',
        ],
        [
            deskErrorCodeEnum.AI_CONTEXT_COMPRESSION_FAILED,
            'pages.agentError.aiContextCompressionFailed',
        ],
        [
            deskErrorCodeEnum.AI_CONTEXT_SUMMARY_OUTPUT_TRUNCATED,
            'pages.agentError.aiContextSummaryOutputTruncated',
        ],
        [deskErrorCodeEnum.AI_PLATFORM_BUSY, 'pages.agentError.aiPlatformBusy'],
        [
            deskErrorCodeEnum.AI_MODEL_IMAGE_INPUT_UNSUPPORTED,
            'pages.agentError.aiModelImageInputUnsupported',
        ],
        [deskErrorCodeEnum.AI_CONTENT_BLOCKED, 'pages.agentError.aiContentBlocked'],
        [
            deskErrorCodeEnum.AI_CONTENT_SAFETY_UNAVAILABLE,
            'pages.agentError.aiContentSafetyUnavailable',
        ],
        [
            deskErrorCodeEnum.AI_CONTENT_SAFETY_NOT_CONFIGURED,
            'pages.agentError.aiContentSafetyNotConfigured',
        ],
        [
            deskErrorCodeEnum.AI_CONTENT_SAFETY_IMAGE_UNSUPPORTED,
            'pages.agentError.aiContentSafetyImageUnsupported',
        ],
    ])('localizes platform AI safeguard code %s', (code, key) => {
        expect(agentErrorMessage(t, code, 'raw backend text', 'fallback')).toBe(`t:${key}`);
    });
});
