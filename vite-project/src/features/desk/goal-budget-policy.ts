export type GoalBudgetLimits = {
    activeTimeMs: number | null;
    deadlineMs: number | null;
    modelTokens: number | null;
    modelCalls: number | null;
    toolCalls: number | null;
    slices: number | null;
    stalledSlices: number | null;
};

export type GoalBudgetPolicy = {
    schemaVersion: number;
    revision: number;
    limits: GoalBudgetLimits;
    /** How long a goal may wait for an unavailable device; always enforced. */
    deviceUnavailableMaxMs: number;
    ownerQuestionTimeoutMs: number;
};

const HOUR_MS = 3_600_000;
const DEVICE_UNAVAILABLE_MIN_HOURS = 1;
const DEVICE_UNAVAILABLE_MAX_HOURS = 720;

function validDeviceUnavailableMax(value: number): boolean {
    return Number.isSafeInteger(value)
        && value >= DEVICE_UNAVAILABLE_MIN_HOURS * HOUR_MS
        && value <= DEVICE_UNAVAILABLE_MAX_HOURS * HOUR_MS;
}

const fields = [
    { key: 'activeTimeMs', scale: 3_600_000, maximum: 168 },
    { key: 'deadlineMs', scale: 86_400_000, maximum: 30 },
    { key: 'modelTokens', scale: 1, maximum: 10_000_000 },
    { key: 'modelCalls', scale: 1, maximum: 10_000 },
    { key: 'toolCalls', scale: 1, maximum: 20_000 },
    { key: 'slices', scale: 1, maximum: 2_000 },
    { key: 'stalledSlices', scale: 1, maximum: 10 },
] as const;

function validPolicy(value: GoalBudgetPolicy): boolean {
    return value.schemaVersion === 2
        && Number.isSafeInteger(value.ownerQuestionTimeoutMs)
        && value.ownerQuestionTimeoutMs > 0
        && value.ownerQuestionTimeoutMs % 1000 === 0
        && Number.isSafeInteger(value.revision)
        && validDeviceUnavailableMax(value.deviceUnavailableMaxMs)
        && fields.every(({ key, scale, maximum }) => value.limits[key] === null
            || (Number.isSafeInteger(value.limits[key]) && value.limits[key]! >= scale
                && value.limits[key]! <= scale * maximum));
}

export async function fetchGoalBudgetPolicy(
    path = '/api/my/ai-agent-session/goal/budget-policy',
): Promise<GoalBudgetPolicy> {
    const response = await fetch(path, { credentials: 'include', cache: 'no-store' });
    const body = await response.json();
    if (!response.ok || !body?.success || !body.data || !validPolicy(body.data)) {
        throw new Error(body?.message ?? 'Goal budget policy unavailable');
    }
    return body.data as GoalBudgetPolicy;
}
