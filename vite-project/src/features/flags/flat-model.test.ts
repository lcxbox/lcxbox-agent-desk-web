import { describe, expect, it, vi } from 'vitest';
import { modelSource, modelLabel } from './flat-model';
import type { FlatContext, Resolver } from './flat-types';

const api = vi.hoisted(() => ({
    getModelProvider: vi.fn(), getApprovalModelProvider: vi.fn(),
    updateModelProvider: vi.fn(async () => ({ success: true })), updateApprovalModelProvider: vi.fn(async () => ({ success: true })),
}));
vi.mock('@/services/clients', () => api);

const initialActive = {
    wire_protocol: 'open_ai_chat_completions', model: 'm-1', base_url: 'https://example.test/v1',
    max_context_tokens: 8000, connection_revision: '4', profile_revision: '5', configuration_revision: '6',
    api_key_set: true, request_options: { enable_thinking: true, thinking_budget: 250 },
    output_limit_field: 'max_tokens', runtime_max_output_tokens: 4096,
    reasoning_contract: 'conservative', anthropic_prefix_binding: false,
    native_tool_loading: false, supports_image_input: false, response_format: 'json_object',
    exec_enabled: true, max_steps_per_turn: 20, max_same_tool_calls_per_turn: 10,
    exec_approval_timeout_secs: 120, application_scope_default_uses: 8,
};
const initialProfiles = { revision: '9', active_profile_id: 'prof-1', profiles: [] };

async function load(approval = false) {
    const key = approval ? 'approval_gateway.enabled' : 'ai_gateway.model';
    const ctx = { t: (key: string, params?: Record<string, unknown>) => params ? `${key}:${JSON.stringify(params)}` : key } as unknown as FlatContext;
    return modelSource({ key } as Parameters<Resolver>[0], ctx)!.load(new AbortController().signal);
}
const confirm = async () => true;

describe('flat model gateway', () => {
    it('routes ai_gateway vs approval_gateway by prefix and omits unconditional request_options', async () => {
        api.getModelProvider.mockResolvedValue({ data: { active: initialActive, profiles: initialProfiles } });
        const fields = await load();
        expect(Object.keys(fields).filter(k => !modelLabel(k))).toEqual([]);

        // Endpoint fields are read-only with settings redirect guidance.
        expect(fields['ai_gateway.wire_protocol'].disabled).toBe(true);
        expect(fields['ai_gateway.base_url'].disabled).toBe(true);
        expect(fields['ai_gateway.api_key'].disabled).toBe(true);
        expect(fields['ai_gateway.wire_protocol'].hint).toContain('flags.hint.gatewayManagedInSettings');

        // Saving exec_enabled routes to updateModelProvider even though configuration_revision is present, without request_options.
        await fields['ai_gateway.exec_enabled'].save!(false, confirm);
        expect(api.updateModelProvider).toHaveBeenCalledWith({
            expected_connection_revision: '4',
            expected_profile_revision: '5',
            expected_configuration_revision: '6',
            expected_profiles_revision: '9',
            exec_enabled: false,
        });

        const field = fields['ai_gateway.request_options.enable_thinking'];
        await field.save!(false, confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith({
            expected_connection_revision: '4',
            expected_profile_revision: '5',
            expected_configuration_revision: '6',
            expected_profiles_revision: '9',
            request_options: { enable_thinking: false, thinking_budget: 250 },
        });
        await field.save!(null, confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith({
            expected_connection_revision: '4',
            expected_profile_revision: '5',
            expected_configuration_revision: '6',
            expected_profiles_revision: '9',
            request_options: { thinking_budget: 250 },
        });
        expect(fields['ai_gateway.request_options'].validate!([{ name: 'a', value: '1' }, { name: 'a', value: 'true' }])).toBeTruthy();
    });

    it('marks all fields read-only in State 1 (unconfigured) with guidance to settings page', async () => {
        api.getModelProvider.mockResolvedValue({
            data: { active: { ...initialActive, wire_protocol: null, model: null, base_url: null, max_context_tokens: null }, profiles: initialProfiles },
        });
        const fields = await load();
        expect(fields['ai_gateway.wire_protocol'].disabled).toBe(true);
        expect(fields['ai_gateway.model'].disabled).toBe(true);
        expect(fields['ai_gateway.max_context_tokens'].disabled).toBe(true);
        expect(fields['ai_gateway.exec_enabled'].disabled).toBe(true);
        expect(fields['ai_gateway.model'].hint).toContain('flags.hint.gatewayManagedInSettings');
    });

    it('includes profiles.revision and active_profile_id in draftScope and allows editing non-endpoint fields', async () => {
        const source = {
            ...initialActive, wire_protocol: 'open_ai_responses', request_options: {},
            reasoning_contract: 'deepseek_responses', native_tool_loading: false,
        };
        api.getModelProvider.mockResolvedValue({ data: { active: source, profiles: initialProfiles } });
        const fields = await load();
        expect(fields['ai_gateway.model'].draftScope).toBe('4:5:6:9:prof-1');
        expect(fields['ai_gateway.request_options.enable_thinking'].disabled).toBe(true);
        const effort = fields['ai_gateway.request_options.reasoning'];
        expect(effort.choices!.map(choice => choice.value)).toEqual(['none', 'low', 'high', 'max']);
        await effort.save!('max', confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith(expect.objectContaining({
            request_options: { reasoning: { effort: 'max' } },
        }));
        expect(fields['ai_gateway.native_tool_loading'].disabled).toBe(false);
        await fields['ai_gateway.native_tool_loading'].save!(true, confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith({
            expected_connection_revision: '4',
            expected_profile_revision: '5',
            expected_configuration_revision: '6',
            expected_profiles_revision: '9',
            native_tool_loading: true,
            expected_native_tool_loading: false,
        });

        api.getApprovalModelProvider.mockResolvedValue({
            data: { active: { ...source, enabled: true, configuration_revision: '9' }, profiles: { revision: '11', active_profile_id: 'app-1', profiles: [] } },
        });
        const approvalFields = await load(true);
        expect(approvalFields['approval_gateway.native_tool_loading']).toBeUndefined();
        expect(approvalFields['approval_gateway.enabled'].draftScope).toBe('4:5:9:11:app-1');
        await approvalFields['approval_gateway.enabled'].save!(false, confirm);
        expect(api.updateApprovalModelProvider).toHaveBeenCalledWith({
            expected_connection_revision: '4',
            expected_profile_revision: '5',
            expected_configuration_revision: '9',
            expected_profiles_revision: '11',
            enabled: false,
        });
    });

    it('confirms removal of adaptive effort and keeps the remaining Anthropic options', async () => {
        const prompt_cache = { mode: 'anthropic_explicit', cache_history: true };
        api.getModelProvider.mockResolvedValue({
            data: {
                active: {
                    ...initialActive, wire_protocol: 'anthropic_messages',
                    request_options: { thinking: { type: 'adaptive', display: 'omitted' }, output_config: { effort: 'high' }, prompt_cache },
                },
                profiles: initialProfiles,
            },
        });
        const field = (await load())['ai_gateway.request_options.thinking'];
        const change = [{ type: 'enabled', budget: 128 }];
        expect(typeof field.confirm === 'function' && field.confirm(change)).toContain('pages.aiModel.thinking.effort');
        await field.save!(change, confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith(expect.objectContaining({
            request_options: { thinking: { type: 'enabled', budget_tokens: 128, display: 'omitted' }, prompt_cache },
        }));
    });
});
