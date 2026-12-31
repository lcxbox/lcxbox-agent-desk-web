import type { TFunction } from 'i18next';
import { deskErrorCodeEnum } from '@/services/types';
import { AGENT_SECRET_ERROR_KEYS, AGENT_UPLOAD_ERROR_KEYS, deskErrorMessage, type ErrorCodeKeyMap } from '@/lib/desk-error-i18n';

/**
 * Localize an agent error by its machine-readable `error_code`.
 *
 * Agent errors (agent / diagnose / terminal-complete / exec) ride the
 * `AgentError` wire shape, which carries an optional `error_code`. The backend
 * sends only the numeric code plus a raw English `message`; the control end maps
 * the code to a localized string here so the UI is never English-only. An error
 * without a known code falls back to the backend `message`.
 */

/** Codes reaching the agent-error wire that have a dedicated localized message. */
const CODE_TO_KEY: ErrorCodeKeyMap = {
    [deskErrorCodeEnum.SCHEDULE_MODEL_BUDGET_EXCEEDED]:
        'pages.agentError.scheduleModelBudgetExceeded',
    [deskErrorCodeEnum.AI_MODEL_NOT_CONFIGURED]: 'pages.agentError.aiModelNotConfigured',
    [deskErrorCodeEnum.AI_AGENT_STEP_LIMIT_EXCEEDED]: 'pages.agentError.agentStepLimit',
    [deskErrorCodeEnum.AI_AGENT_RESPONSE_TRUNCATED]: 'pages.agentError.agentTruncated',
    [deskErrorCodeEnum.AI_AGENT_PROTOCOL_VIOLATION]: 'pages.agentError.agentProtocolViolation',
    [deskErrorCodeEnum.AI_AGENT_TURN_BUSY]: 'pages.agentError.agentTurnBusy',
    [deskErrorCodeEnum.AI_AGENT_SUBJECT_MISMATCH]: 'pages.agentError.agentSubjectMismatch',
    [deskErrorCodeEnum.AGENT_SAME_TOOL_REPEAT_LIMIT]: 'pages.agentError.sameToolRepeatLimit',
    [deskErrorCodeEnum.RATE_LIMITED]: 'pages.agentError.aiRateDisabled',
    [deskErrorCodeEnum.AI_CONTEXT_LIMIT_EXCEEDED]: 'pages.agentError.aiContextLimitExceeded',
    [deskErrorCodeEnum.AI_CONTEXT_ITEM_TOO_LARGE]: 'pages.agentError.aiContextItemTooLarge',
    [deskErrorCodeEnum.AI_CONTEXT_COMPRESSION_FAILED]:
        'pages.agentError.aiContextCompressionFailed',
    [deskErrorCodeEnum.AI_CONTEXT_SUMMARY_OUTPUT_TRUNCATED]:
        'pages.agentError.aiContextSummaryOutputTruncated',
    [deskErrorCodeEnum.AI_PLATFORM_BUSY]: 'pages.agentError.aiPlatformBusy',
    [deskErrorCodeEnum.SERVICE_RESTARTING]: 'pages.agentError.serviceRestarting',
    [deskErrorCodeEnum.REMOTE_DESK_OFFLINE]: 'pages.agentError.remoteDeskOffline',
    [deskErrorCodeEnum.AI_MODEL_IMAGE_INPUT_UNSUPPORTED]:
        'pages.agentError.aiModelImageInputUnsupported',
    [deskErrorCodeEnum.AI_CONTENT_BLOCKED]: 'pages.agentError.aiContentBlocked',
    [deskErrorCodeEnum.AI_CONTENT_SAFETY_UNAVAILABLE]:
        'pages.agentError.aiContentSafetyUnavailable',
    [deskErrorCodeEnum.AI_CONTENT_SAFETY_NOT_CONFIGURED]:
        'pages.agentError.aiContentSafetyNotConfigured',
    [deskErrorCodeEnum.AI_CONTENT_SAFETY_IMAGE_UNSUPPORTED]:
        'pages.agentError.aiContentSafetyImageUnsupported',
    ...AGENT_SECRET_ERROR_KEYS,
    ...AGENT_UPLOAD_ERROR_KEYS,
};

/**
 * Resolve a display message for an agent error. Prefers the localized message
 * for a known `code`; otherwise returns `message` (the backend text) or, if that
 * is empty, `fallback`.
 */
export function agentErrorMessage(
    t: TFunction,
    code: number | null | undefined,
    message: string | null | undefined,
    fallback: string,
): string {
    if (code === deskErrorCodeEnum.DESKTOP_ASSISTANCE_SESSION_EXPIRED) {
        return message === 'Your answer was saved. The original desktop observation is unavailable. Observe the desktop again to continue.'
            ? t('pages.desktopAssist.answerSavedExpired')
            : t('pages.desktopAssist.observeAgain');
    }
    return deskErrorMessage(t, CODE_TO_KEY, code, message, fallback);
}

export type ContentRetractionReason =
    | 'policy_blocked'
    | 'safe_redirect'
    | 'safety_unavailable'
    | 'incomplete';

const RETRACTION_KEY: Record<ContentRetractionReason, string> = {
    policy_blocked: 'pages.agentError.aiContentBlocked',
    safe_redirect: 'pages.agentError.aiContentSafeRedirect',
    safety_unavailable: 'pages.agentError.aiContentSafetyUnavailable',
    incomplete: 'pages.agentError.aiContentIncomplete',
};

/** Select fixed local text from a closed retraction reason; never show provider prose. */
export function contentRetractionMessage(
    t: TFunction,
    reason: ContentRetractionReason,
): string {
    return t(RETRACTION_KEY[reason]);
}
