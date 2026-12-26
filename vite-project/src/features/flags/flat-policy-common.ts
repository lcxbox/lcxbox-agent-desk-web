import type { TFunction } from 'i18next';
import { type PolicyClients, unwrap } from './flat-policy-client';
import { type AgentDataPolicy, deskErrorCodeEnum } from '@/services/types';
import { type Fields, type FlatField, FlatInputError, type FlatSource, type Resolver, type Value } from './flat-types';
import { ALL_FIELDS, readPath, writePath } from './flat-policy-limits';
import { policyLists } from './flat-policy-lists';
import {
    getAgentDataSettings, getAgentPersonalization, saveAgentDataSettings, saveAgentPersonalization, validPersonalization,
} from '../desk/agent-data-api';

const scheduleFields = {
    max_runs_per_utc_day: 10000, max_calls_per_run: 10000,
    max_model_tokens_per_run: Number.MAX_SAFE_INTEGER, max_runtime_seconds: 86400,
};
const subagentFields = {
    maxSubagentsPerRoot: ['subagentPolicySubagents', 32],
    activationModelCalls: ['subagentPolicyModelCalls', 10000],
    activationToolCalls: ['subagentPolicyToolCalls', 10000],
} as const;
const hour = 3600000;
const goalFields = {
    activeTimeMs: ['goalBudgetActiveHours', hour, 168],
    deadlineMs: ['goalBudgetDeadlineDays', 24 * hour, 30],
    modelTokens: ['goalBudgetTokens', 1, 10000000],
    modelCalls: ['goalBudgetModelCalls', 1, 10000],
    toolCalls: ['goalBudgetToolCalls', 1, 20000],
    slices: ['goalBudgetSlices', 1, 2000],
    stalledSlices: ['goalBudgetStalledSlices', 1, 10],
} as const;
const snake = (s: string) => s.replace(/[A-Z]/g, c => '_' + c.toLowerCase());
const labels: Record<string, string | undefined> = {
    'approval_trace.enabled': 'approval.recordEnabled',
    'approval_trace.retention_days': 'approval.retention',
    'approval_trace.max_trace_bytes': 'approval.singleSize',
    'approval_trace.storage_budget_bytes': 'approval.storage',
    'approval_runtime.format_retry_count': 'approval.formatRetryCount',
    'context_management.summary_max_output_tokens': 'pages.contextManagement.outputTokens',
    'context_management.compression_history_target_percent': 'pages.contextManagement.historyTarget',
    'context_management.compression_trigger_percent': 'pages.contextManagement.triggerPercent',
    'goal_budget_policy.device_unavailable_max_ms': 'pages.aiAgent.goalBudgetDeviceUnavailableHours',
    'goal_budget_policy.owner_question_timeout_ms': 'pages.aiAgent.goalQuestionTimeoutSeconds',
    'web_research_policy.max_fetch_bytes': 'pages.aiAgent.webResearchPolicyMaxFetch',
    'automation_policy.auto_trigger_enabled': 'pages.aiAgent.automationPolicyEnabled',
    'automation_policy.max_auto_turns_per_chain': 'pages.aiAgent.automationPolicyMaxTurns',
    'web_search.provider': 'pages.webSearch.provider',
    'web_search.api_key': 'pages.webSearch.apiKey',
    'redaction.rules': 'pages.redactionRules.title',
    'issue_connections.connections': 'pages.issueConnections.title',
    'agent_bundled_skills.disabled': 'flags.bundledSkillEnabled',
    'agent_skill_settings.enable_remote_skill_fetch': 'pages.agentSkills.remoteEnabled',
    'agent_data_settings.automatic_memory_enabled': 'pages.aiAgent.personalization.automaticMemory',
    'agent_data_settings.model_history_search_enabled': 'pages.aiAgent.personalization.historySearch',
    'agent_user_instructions.content': 'pages.aiAgent.personalization.instructionsLabel',
    'terminal_completion.max_output_tokens': 'pages.terminalCompletion.outputTokens',
    'usage_retention.agent_session_days': 'pages.usageRetention.agentSessionDays',
    'usage_retention.turn_days': 'pages.usageRetention.turnDays',
    'model_metrics.enabled': 'modelMetrics.enabled',
};
for (const [key, [label]] of Object.entries(goalFields)) labels['goal_budget_policy.limits.' + snake(key)] = 'pages.aiAgent.' + label;
for (const [key, [label]] of Object.entries(subagentFields)) labels['subagent_policy.limits.' + snake(key)] = 'pages.aiAgent.' + label;
for (const key of Object.keys(scheduleFields)) labels['schedule_budget_policy.maximum.' + key] = 'schedules.editor.' + key;
for (const spec of ALL_FIELDS) labels['agent_data_policy.' + spec.path] = spec.labelKey ?? 'flags.key.agent_data_policy.' + spec.path;

export function policyLabel(key: string) {
    if (Object.hasOwn(labels, key)) return labels[key];
    if (key.startsWith('model_metrics.')) return 'modelMetrics.setting.' + key.slice('model_metrics.'.length);
}

export function numeric(value: number | null, min: number, max: number,
    save: (next: number) => Promise<unknown>): FlatField {
    return { kind: 'number', value, required: true, min, max, step: 1, save: next => save(Number(next)) };
}

function extractPolicyError(error: unknown): FlatInputError | undefined {
    if (!error || typeof error !== 'object') return undefined;
    const data = 'data' in error ? (error as { data?: { issues?: { level?: string; message?: string }[] } }).data : undefined;
    const issues = Array.isArray(data?.issues) ? data.issues : [];
    const messages = issues
        .filter(item => item?.level === 'error' && typeof item.message === 'string' && item.message.trim())
        .map(item => item.message!.trim());
    if (messages.length) return new FlatInputError(messages.join(' '));
    const code = 'code' in error ? (error as { code?: unknown }).code : undefined;
    const message = 'message' in error ? (error as { message?: unknown }).message : undefined;
    if (code === deskErrorCodeEnum.INVALID_PARAMS && typeof message === 'string' && message.trim()) {
        return new FlatInputError(message.trim());
    }
    return undefined;
}

function policyData(api: PolicyClients, t: TFunction): FlatSource {
    return { id: 'agent-data', async load(signal) {
        const { policy, issues } = unwrap(await api.getAgentDataPolicy({ signal }));
        const fields: Fields = {};
        for (const { path, min, max, hintKey } of ALL_FIELDS) {
            const matched = (issues ?? []).filter(item => item.fields.includes(path));
            const hints = [
                hintKey ? t(hintKey) : undefined,
                ...matched.map(item => item.message?.trim()).filter(Boolean),
            ].filter(Boolean);
            fields['agent_data_policy.' + path] = {
                ...numeric(readPath(policy, path) ?? null, min, max, next => api.updateAgentDataPolicy({
                    expected_revision: policy.revision, policy: writePath(policy, path, next) as AgentDataPolicy,
                }).then(unwrap).catch(error => {
                    throw extractPolicyError(error) ?? error;
                })),
                hint: hints.length ? hints.join(' · ') : undefined,
                invalid: matched.some(item => item.level === 'error'),
            };
        }
        return fields;
    } };
}

function metrics(api: PolicyClients, t: TFunction): FlatSource {
    return { id: 'model-metrics', async load(signal) {
        const value = unwrap(await api.getModelMetricsSettings({ signal }));
        const save = (key: keyof typeof value, next: Value) =>
            api.updateModelMetricsSettings({ ...value, [key]: next }).then(unwrap);
        const limits = {
            detail_days: [value.mutable_days, Math.min(90, value.hourly_days)],
            five_minute_days: [1, Math.min(30, value.hourly_days)],
            hourly_days: [Math.max(value.detail_days, value.five_minute_days), 365],
            mutable_days: [1, Math.min(value.detail_days, value.hourly_days)],
            detail_row_budget: [1000, value.compact_row_budget], event_row_budget: [1000, 1000000],
            compact_row_budget: [value.detail_row_budget, 5000000], rollup_row_budget: [1000, 1000000],
            series_per_bucket: [16, 1024],
        };
        const fields: Fields = {
            'model_metrics.enabled': { kind: 'select', value: value.enabled, save: next => save('enabled', next) },
            'model_metrics.storage_budget_bytes': {
                ...numeric(Number(value.storage_budget_bytes), 16 * 1024 ** 2, 16 * 1024 ** 3,
                    next => save('storage_budget_bytes', String(next))),
                hint: t('modelMetrics.settingBoundsHint'),
            },
        };
        for (const key of Object.keys(limits) as (keyof typeof limits)[]) {
            const [min, max] = limits[key];
            fields['model_metrics.' + key] = numeric(value[key], min, max, next => save(key, next));
        }
        return fields;
    } };
}

function goal(api: PolicyClients, t: TFunction): FlatSource {
    return { id: 'goal', async load(signal) {
        const { revision, limits, deviceUnavailableMaxMs, ownerQuestionTimeoutMs } = unwrap(await api.getGoalBudgetPolicy({ signal }));
        const base = { expectedRevision: revision, limits, deviceUnavailableMaxMs, ownerQuestionTimeoutMs };
        const fields: Fields = {
            'goal_budget_policy.device_unavailable_max_ms': numeric(deviceUnavailableMaxMs / hour, 1, 720,
                next => api.updateGoalBudgetPolicy({ ...base, deviceUnavailableMaxMs: next * hour }).then(unwrap)),
            'goal_budget_policy.owner_question_timeout_ms': numeric(ownerQuestionTimeoutMs / 1000, 1, Math.floor(Number.MAX_SAFE_INTEGER / 1000),
                next => api.updateGoalBudgetPolicy({ ...base, ownerQuestionTimeoutMs: next * 1000 }).then(unwrap)),
        };
        for (const key of Object.keys(goalFields) as (keyof typeof goalFields)[]) {
            const [, scale, max] = goalFields[key];
            const value = limits[key];
            fields['goal_budget_policy.limits.' + snake(key)] = {
                kind: 'number', value: value === null ? null : value / scale, min: 1, max,
                defaultLabel: t('pages.aiAgent.goalBudgetDisabled'),
                hint: t('pages.aiAgent.goalBudgetUnlimitedHint'),
                save: next => api.updateGoalBudgetPolicy({ ...base,
                    limits: { ...limits, [key]: next === null ? null : Number(next) * scale },
                }).then(unwrap),
            };
        }
        return fields;
    } };
}


function personalization(t: TFunction): FlatSource {
    return { id: 'personalization', async load() {
        const [{ settings, policy }, instructions] = await Promise.all([getAgentDataSettings(), getAgentPersonalization()]);
        const fields: Fields = {
            'agent_user_instructions.content': {
                kind: 'textarea', value: instructions.content,
                validate: v => validPersonalization(String(v), policy.limits?.memory?.user_instructions_bytes)
                    ? undefined : t('pages.aiAgent.personalization.invalid'),
                save: v => saveAgentPersonalization({ expected_revision: instructions.revision, content: String(v) }),
            },
        };
        for (const key of ['automatic_memory_enabled', 'model_history_search_enabled'] as const) {
            fields['agent_data_settings.' + key] = { kind: 'select', value: settings[key],
                save: next => saveAgentDataSettings({
                    expected_revision: settings.revision,
                    automatic_memory_enabled: settings.automatic_memory_enabled,
                    model_history_search_enabled: settings.model_history_search_enabled,
                    explanation_version: Math.max(1, settings.explanation_version), [key]: next,
                }),
            };
        }
        return fields;
    } };
}

function trace(api: PolicyClients): FlatSource {
    return { id: 'approval-trace', async load(signal) {
        const current = unwrap(await api.getApprovalTraceSettings({ signal }));
        const save = (key: keyof typeof current, next: Value) =>
            api.updateApprovalTraceSettings({ ...current, [key]: next }).then(unwrap);
        const mib = 1024 ** 2;
        return {
            'approval_trace.enabled': { kind: 'select', value: current.enabled, save: v => save('enabled', v) },
            'approval_trace.retention_days': numeric(current.retention_days, 1, 3650, v => save('retention_days', v)),
            'approval_trace.max_trace_bytes': {
                ...numeric(current.max_trace_bytes / mib, 0.25, 64, v => save('max_trace_bytes', v * mib)), step: 0.25,
            },
            'approval_trace.storage_budget_bytes': numeric(Number(current.storage_budget_bytes) / mib, 16, 16384,
                v => save('storage_budget_bytes', String(v * mib))),
        };
    } };
}

function context(api: PolicyClients, t: TFunction): FlatSource {
    return { id: 'context', async load(signal) {
        const { revision, summaryMaxOutputTokens, compressionHistoryTargetPercent, compressionTriggerPercent } =
            unwrap(await api.getContextManagement({ signal }));
        const base = { expectedRevision: revision, summaryMaxOutputTokens, compressionHistoryTargetPercent, compressionTriggerPercent };
        return {
            'context_management.summary_max_output_tokens': {
                ...numeric(summaryMaxOutputTokens, 1, 0xffff_ffff,
                    v => api.updateContextManagement({ ...base, summaryMaxOutputTokens: v }).then(unwrap)),
                hint: [t('pages.contextManagement.outputHint'), t('pages.contextManagement.warning')].join(' '),
            },
            'context_management.compression_history_target_percent': {
                ...numeric(compressionHistoryTargetPercent, 1, 99,
                    v => api.updateContextManagement({ ...base, compressionHistoryTargetPercent: v }).then(unwrap)),
                hint: t('pages.contextManagement.historyTargetHint'),
            },
            'context_management.compression_trigger_percent': {
                ...numeric(compressionTriggerPercent, 50, 95,
                    v => api.updateContextManagement({ ...base, compressionTriggerPercent: v }).then(unwrap)),
                hint: t('pages.contextManagement.triggerPercentHint'),
            },
        };
    } };
}

function schedule(api: PolicyClients): FlatSource {
    return { id: 'schedule', async load(signal) {
        const { maximum, revision } = unwrap(await api.getScheduleBudgetPolicy({ signal }));
        const fields: Fields = {};
        for (const key of Object.keys(scheduleFields) as (keyof typeof scheduleFields)[]) {
            fields['schedule_budget_policy.maximum.' + key] = numeric(maximum[key], 1, scheduleFields[key],
                v => api.updateScheduleBudgetPolicy({ expected_revision: revision, maximum: { ...maximum, [key]: v } }).then(unwrap));
        }
        return fields;
    } };
}

function subagent(api: PolicyClients): FlatSource {
    return { id: 'subagent', async load(signal) {
        const { limits, revision } = unwrap(await api.getSubagentPolicy({ signal }));
        const fields: Fields = {};
        for (const key of Object.keys(subagentFields) as (keyof typeof subagentFields)[]) {
            fields['subagent_policy.limits.' + snake(key)] = numeric(limits[key], 1, subagentFields[key][1],
                v => api.updateSubagentPolicy({ expectedRevision: revision, limits: { ...limits, [key]: v } }).then(unwrap));
        }
        return fields;
    } };
}

type Automation = { autoTriggerEnabled: boolean; maxAutoTurnsPerChain: number };
export function automation(value: Automation, save: (next: Automation) => Promise<unknown>): Fields {
    const { autoTriggerEnabled, maxAutoTurnsPerChain } = value;
    return {
        'automation_policy.auto_trigger_enabled': { kind: 'select', value: autoTriggerEnabled,
            save: next => save({ autoTriggerEnabled: Boolean(next), maxAutoTurnsPerChain }) },
        'automation_policy.max_auto_turns_per_chain': numeric(maxAutoTurnsPerChain, 1, 500,
            next => save({ autoTriggerEnabled, maxAutoTurnsPerChain: next })),
    };
}

export function createPolicySource(api: PolicyClients, manager: boolean): Resolver {
    return ({ key }, { t }) => {
        switch (key.split('.')[0]) {
            case 'agent_data_policy': return policyData(api, t);
            case 'model_metrics': return metrics(api, t);
            case 'context_management': return context(api, t);
            case 'schedule_budget_policy': return schedule(api);
            case 'subagent_policy': return subagent(api);
            case 'goal_budget_policy': return goal(api, t);
            case 'agent_data_settings':
            case 'agent_user_instructions': return personalization(t);
            case 'approval_trace': return trace(api);
            case 'approval_runtime': return { id: 'approval-runtime', async load(signal) {
                const value = unwrap(await api.getApprovalRuntimeSettings({ signal }));
                return { 'approval_runtime.format_retry_count': numeric(value.format_retry_count, 0, 0xffff_ffff,
                    v => api.updateApprovalRuntimeSettings({ ...value, format_retry_count: v }).then(unwrap)) };
            } };
            case 'web_research_policy': return { id: 'research', async load(signal) {
                const { revision, maxFetchBytes } = unwrap(await api.getWebResearchPolicy({ signal }));
                return { 'web_research_policy.max_fetch_bytes': numeric(maxFetchBytes / 1024, 16, 1024,
                    v => api.updateWebResearchPolicy({ expectedRevision: revision, maxFetchBytes: v * 1024 }).then(unwrap)) };
            } };
            default: return policyLists(api, key, t, manager);
        }
    };
}
