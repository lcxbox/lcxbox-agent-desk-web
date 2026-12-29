import { expect, it, vi } from 'vitest';
import * as api from '@/services/clients';
import * as user from '../desk/agent-data-api';
import { policyLabel, policySource } from './flat-policy';
import { deskErrorCodeEnum } from '@/services/types';
import { FlatInputError, type FlatContext, type Item } from './flat-types';

vi.mock('@/services/clients', () => ({
    getWebSearch: vi.fn(), updateWebSearch: vi.fn(),
    getIssueConnections: vi.fn(), updateIssueConnections: vi.fn(),
    getGoalBudgetPolicy: vi.fn(), updateGoalBudgetPolicy: vi.fn(),
    getAgentDataPolicy: vi.fn(), updateAgentDataPolicy: vi.fn(),
    getApprovalTraceSettings: vi.fn(), updateApprovalTraceSettings: vi.fn(),
    getModelMetricsSettings: vi.fn(), updateModelMetricsSettings: vi.fn(),
    getUsageRetention: vi.fn(), updateUsageRetention: vi.fn(),
    getAutomationPolicy: vi.fn(), updateAutomationPolicy: vi.fn(),
    listBundledSkills: vi.fn(), setBundledSkill: vi.fn(),
    getRedactionRules: vi.fn(), updateRedactionRules: vi.fn(),
    getContextManagement: vi.fn(), updateContextManagement: vi.fn(),
    getSubagentPolicy: vi.fn(), updateSubagentPolicy: vi.fn(),
}));

vi.mock('../desk/agent-data-api', async importOriginal => ({
    ...await importOriginal<typeof user>(),
    getAgentPersonalization: vi.fn(), getAgentDataSettings: vi.fn(), saveAgentDataSettings: vi.fn(),
}));

const ok = (data: unknown) => ({ success: true, code: 0, data }) as never;
const ctx: FlatContext = { t: ((key: string) => key) as FlatContext['t'], scope: 'local', identity: 'test' };
const source = (key: string) => policySource({ key, group: 'x', scope: ctx.scope, access: 'editable', applicable_roles: [] }, ctx)!;
const fields = (key: string) => source(key).load(new AbortController().signal);
const confirm = async () => true;

it('never preloads credentials or forwards them across search providers', async () => {
    const current = { provider: 'brave', has_api_key: true, revision: 17,
        providers: [{ provider: 'brave', display_name: 'Brave', requires_api_key: true }] };
    vi.mocked(api.getWebSearch).mockResolvedValue(ok(current));
    vi.mocked(api.updateWebSearch).mockResolvedValue(ok({}));
    const rows = await fields('web_search.api_key');
    const key = rows['web_search.api_key'];
    const provider = rows['web_search.provider'];
    expect(key).toMatchObject({ configured: true, value: null, disabled: false, draftScope: 'brave:17' });
    expect(key.validate?.(' ')).toBeTruthy();
    expect(key.validate?.(null)).toBeUndefined();
    await key.save!(null, confirm);
    expect(api.updateWebSearch).toHaveBeenCalledWith({ expected_revision: 17, provider: 'brave', api_key: '' });
    expect(typeof provider.confirm === 'function' && provider.confirm('another')).toBeTruthy();
    await provider.save!('another', confirm);
    expect(api.updateWebSearch).toHaveBeenLastCalledWith({ expected_revision: 17, provider: 'another' });
});

it('preserves connection refs and hidden credentials, and separates explicit clearing', async () => {
    const connection = { connection_ref: 'stable', enabled: true, platform: 'github', name: 'Example', instance_url: 'https://example.com',
        mcp_url: 'https://example.com/mcp', allowed_actor_ids: ['1'] };
    vi.mocked(api.getIssueConnections).mockResolvedValue(ok({ revision: 3, connections: [{ ...connection, has_token: true }] }));
    vi.mocked(api.updateIssueConnections).mockResolvedValue(ok({}));
    const key = 'issue_connections.connections';
    const field = (await fields(key))[key];
    expect(field.columns?.some(c => c.name === 'actors')).toBe(false);
    const first = (field.value as Item[])[0];
    expect(first.token).toBe('');
    expect(field.validate?.([{ ...first, clearToken: true, token: 'conflict' }])).toBeTruthy();
    await field.save!([{ ...first, clearCa: true }], confirm);
    expect(api.updateIssueConnections).toHaveBeenCalledWith({ expected_revision: 3, connections: [
        { ...connection, token: null, extra_ca_pem: '' },
    ] });
});

it('updates one nested limit without mutating the live policy or dropping siblings', async () => {
    const policy = { revision: 4, limits: { retrieval: { episode: { read_calls: 1, read_bytes: 1000 } } } };
    vi.mocked(api.getAgentDataPolicy).mockResolvedValue(ok({
        policy,
        issues: [{ level: 'warning', code: 'x', fields: ['limits.retrieval.episode.read_calls'], message: 'Clamped to runtime cap' }],
    }));
    vi.mocked(api.updateAgentDataPolicy).mockRejectedValueOnce({
        code: 1,
        message: 'Validation failed',
        data: { issues: [{ level: 'error', code: 'response_too_small', fields: ['limits.retrieval.episode.response_bytes'], message: 'Response limit is too small' }] },
    });
    const key = 'agent_data_policy.limits.retrieval.episode.read_calls';
    const rows = await fields(key);
    expect(Object.keys(rows)).toHaveLength(65);
    expect(rows[key].hint).toContain('Clamped to runtime cap');
    expect(rows['agent_data_policy.memory_idle_ttl_days'].hint).toBe('pages.aiAgentDataPolicy.fields.memoryIdleTtlDaysHint');
    await expect(rows[key].save!(0, confirm)).rejects.toThrow('Response limit is too small');
    vi.mocked(api.updateAgentDataPolicy).mockRejectedValueOnce({
        code: deskErrorCodeEnum.INVALID_PARAMS,
        message: 'Bad field value',
    });
    await expect(rows[key].save!(0, confirm)).rejects.toSatisfy(
        (error: unknown) => error instanceof FlatInputError && error.message === 'Bad field value',
    );
    // Non-error issues and unknown error codes must not be promoted to FlatInputError.
    const internal = new Error('Internal database detail');
    Object.assign(internal, {
        code: deskErrorCodeEnum.SYSTEM_ERROR,
        data: { issues: [{ level: 'warning', code: 'w', fields: [], message: 'Non-fatal warning' }] },
    });
    vi.mocked(api.updateAgentDataPolicy).mockRejectedValueOnce(internal);
    await expect(rows[key].save!(0, confirm)).rejects.toBe(internal);
    expect(api.updateAgentDataPolicy).toHaveBeenCalledWith({ expected_revision: 4,
        policy: { revision: 4, limits: { retrieval: { episode: { read_calls: 0, read_bytes: 1000 } } } } });
    expect(policy.limits.retrieval.episode.read_calls).toBe(1);
});

it('converts budget units and resets only the chosen limit', async () => {
    const current = { revision: 13, deviceUnavailableMaxMs: 3600000, ownerQuestionTimeoutMs: 30000,
        limits: { activeTimeMs: 7200000, deadlineMs: 86400000, modelCalls: 7 } };
    vi.mocked(api.getGoalBudgetPolicy).mockResolvedValue(ok(current));
    vi.mocked(api.updateGoalBudgetPolicy).mockResolvedValue(ok({}));
    const key = 'goal_budget_policy.limits.active_time_ms';
    expect(policyLabel(key)).toBe('pages.aiAgent.goalBudgetActiveHours');
    const field = (await fields(key))[key];
    expect(field.value).toBe(2);
    await field.save!(null, confirm);
    expect(api.updateGoalBudgetPolicy).toHaveBeenCalledWith({
        expectedRevision: 13, deviceUnavailableMaxMs: 3600000, ownerQuestionTimeoutMs: 30000,
        limits: { ...current.limits, activeTimeMs: null },
    });
});

it('keeps approval trace storage in decimal strings and rejects failed saves', async () => {
    const current = { revision: '23', enabled: true, max_trace_bytes: 262144, storage_budget_bytes: '16777216', retention_days: 8 };
    vi.mocked(api.getApprovalTraceSettings).mockResolvedValue(ok(current));
    vi.mocked(api.updateApprovalTraceSettings).mockResolvedValue({ success: false, code: 42 } as never);
    const key = 'approval_trace.storage_budget_bytes';
    const rows = await fields(key);
    expect(rows['approval_trace.max_trace_bytes'].value).toBe(0.25);
    await expect(rows[key].save!(32, confirm)).rejects.toMatchObject({ code: 42 });
    expect(api.updateApprovalTraceSettings).toHaveBeenCalledWith({ ...current, storage_budget_bytes: '33554432' });
});

it('respects metric cross-field limits', async () => {
    const current = { revision: '2', enabled: true, detail_days: 9, hourly_days: 12, five_minute_days: 6, mutable_days: 5,
        compact_row_budget: 10000, detail_row_budget: 2000, event_row_budget: 20000, rollup_row_budget: 25000, series_per_bucket: 256 };
    vi.mocked(api.getModelMetricsSettings).mockResolvedValue(ok(current));
    vi.mocked(api.updateModelMetricsSettings).mockResolvedValue(ok({}));
    const key = 'model_metrics.compact_row_budget';
    const rows = await fields(key);
    expect(rows['model_metrics.detail_days']).toMatchObject({ min: 5, max: 12 });
    expect(rows['model_metrics.hourly_days'].min).toBe(9);
    expect(rows['model_metrics.storage_budget_bytes']).toBeUndefined();
    await rows[key].save!(20000, confirm);
    expect(api.updateModelMetricsSettings).toHaveBeenCalledWith({ ...current, compact_row_budget: 20000 });
});

it('retains the other usage window and prompts only for a shorter session lifetime', async () => {
    vi.mocked(api.getUsageRetention).mockResolvedValue(ok({ agent_session_days: 90, turn_days: 120 }));
    vi.mocked(api.updateUsageRetention).mockResolvedValue(ok({}));
    const key = 'usage_retention.agent_session_days';
    const row = (await fields(key))[key];
    expect(typeof row.confirm === 'function' && row.confirm(80)).toBeTruthy();
    expect(typeof row.confirm === 'function' && row.confirm(100)).toBeUndefined();
    await row.save!(80, confirm);
    expect(api.updateUsageRetention).toHaveBeenCalledWith({ agent_session_days: 80, turn_days: 120 });
});

it('sends OSS automation revision and no schema metadata', async () => {
    vi.mocked(api.getAutomationPolicy).mockResolvedValue(ok({ revision: 7, schemaVersion: 2, autoTriggerEnabled: true, maxAutoTurnsPerChain: 4 }));
    vi.mocked(api.updateAutomationPolicy).mockResolvedValue(ok({}));
    const key = 'automation_policy.auto_trigger_enabled';
    await (await fields(key))[key].save!(false, confirm);
    expect(api.updateAutomationPolicy).toHaveBeenCalledWith({ expectedRevision: 7, autoTriggerEnabled: false, maxAutoTurnsPerChain: 4 });
});

it('loads bundled skills independently and sends name and revision for the chosen skill', async () => {
    vi.mocked(api.listBundledSkills).mockResolvedValue(ok({ revision: 8, skills: [{ name: 'example', enabled: false }] }));
    vi.mocked(api.setBundledSkill).mockResolvedValue(ok({}));
    const key = 'agent_bundled_skills.disabled';
    expect(source(key).id).not.toEqual(source('agent_skill_settings.enable_remote_skill_fetch').id);
    const row = (await fields(key))[key];
    expect(row.objects?.[0].field.value).toBe(false);
    await row.objects?.[0].field.save!(true, confirm);
    expect(api.setBundledSkill).toHaveBeenCalledWith('example', { expectedRevision: 8, enabled: true });
});

it('validates instructions by UTF-8 bytes and preserves unrelated preferences', async () => {
    const settings = { revision: 31, automatic_memory_enabled: true, model_history_search_enabled: false, explanation_version: 3 };
    vi.mocked(user.getAgentDataSettings).mockResolvedValue({ settings, policy: { limits: { memory: { user_instructions_bytes: 4 } } } } as never);
    vi.mocked(user.getAgentPersonalization).mockResolvedValue({ revision: 23, content: 'test' } as never);
    const key = 'agent_data_settings.automatic_memory_enabled';
    const rows = await fields(key);
    expect(rows['agent_user_instructions.content'].validate?.('abc')).toBeUndefined();
    expect(rows['agent_user_instructions.content'].validate?.('ééé')).toBeTruthy();
    await rows[key].save!(false, confirm);
    expect(user.saveAgentDataSettings).toHaveBeenCalledWith({
        expected_revision: 31, automatic_memory_enabled: false, model_history_search_enabled: false, explanation_version: 3,
    });
});

it('saves one limit while preserving the other context limits', async () => {
    const limits = { summaryMaxOutputTokens: 100, compressionHistoryTargetPercent: 50, compressionTriggerPercent: 80 };
    vi.mocked(api.getContextManagement).mockResolvedValue(ok({ revision: 8, ...limits }));
    vi.mocked(api.updateContextManagement).mockResolvedValue(ok({}));
    const key = 'context_management.compression_history_target_percent';
    const row = (await fields(key))[key];
    expect(row.value).toBe(50);
    await row.save!(65, confirm);
    expect(api.updateContextManagement).toHaveBeenCalledWith({ expectedRevision: 8, ...limits, compressionHistoryTargetPercent: 65 });
    const triggerKey = 'context_management.compression_trigger_percent';
    const triggerRow = (await fields(triggerKey))[triggerKey];
    expect(triggerRow.value).toBe(80);
    await triggerRow.save!(75, confirm);
    expect(api.updateContextManagement).toHaveBeenCalledWith({ expectedRevision: 8, ...limits, compressionTriggerPercent: 75 });
});

it('limits custom rules and replaces the revisioned list', async () => {
    const rules = [{ kind: 'secret', matchType: 'field', value: 'my-field' }];
    vi.mocked(api.getRedactionRules).mockResolvedValue(ok({ revision: 7, rules }));
    vi.mocked(api.updateRedactionRules).mockResolvedValue(ok({}));
    const key = 'redaction.rules';
    const row = (await fields(key))[key];
    expect(row.validate?.(Array(65).fill(rules[0]))).toBeTruthy();
    expect(row.validate?.([{ ...rules[0], matchType: 'pattern', value: 'x'.repeat(513) }])).toBeTruthy();
    await row.save!([], confirm);
    expect(api.updateRedactionRules).toHaveBeenCalledWith({ expectedRevision: 7, rules: [] });
});

it('bounds max subagents per root at 64', async () => {
    const limits = { maxSubagentsPerRoot: 16, activationModelCalls: 100, activationToolCalls: 200 };
    vi.mocked(api.getSubagentPolicy).mockResolvedValue(ok({ revision: 5, limits }));
    vi.mocked(api.updateSubagentPolicy).mockResolvedValue(ok({}));
    const key = 'subagent_policy.limits.max_subagents_per_root';
    const row = (await fields(key))[key];
    expect(row).toMatchObject({ kind: 'number', value: 16, min: 1, max: 64, step: 1 });
    expect(64 >= row.min! && 64 <= row.max!).toBe(true);
    expect(65 >= row.min! && 65 <= row.max!).toBe(false);
    await row.save!(64, confirm);
    expect(api.updateSubagentPolicy).toHaveBeenCalledWith({
        expectedRevision: 5,
        limits: { ...limits, maxSubagentsPerRoot: 64 },
    });
});
