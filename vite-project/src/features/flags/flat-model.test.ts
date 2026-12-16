import { describe, expect, it, vi } from 'vitest';
import { modelSource, modelLabel } from './flat-model';
import type { FlatContext, Resolver } from './flat-types';

const api = vi.hoisted(() => ({
    getModelProvider: vi.fn(), getApprovalModelProvider: vi.fn(),
    updateModelProvider: vi.fn(async () => ({ success: true })), updateApprovalModelProvider: vi.fn(async () => ({ success: true })),
}));
vi.mock('@/services/clients', () => api);
const initial = {
    wire_protocol: 'open_ai_chat_completions', max_context_bytes: 8000, connection_revision: 4, profile_revision: 5, api_key_set: true,
    request_options: { enable_thinking: true, thinking_budget: 250 },
};
async function load(approval = false) {
    const key = approval ? 'approval_gateway.enabled' : 'ai_gateway.model';
    const ctx = { t: (key: string) => key } as unknown as FlatContext;
    return modelSource({ key } as Parameters<Resolver>[0], ctx)!.load(new AbortController().signal);
}
const confirm = async () => true;

describe('flat model gateway', () => {
    it('keeps false distinct from inheriting and keeps unrelated options', async () => {
        api.getModelProvider.mockResolvedValue({ data: initial });
        const fields = await load();
        expect(Object.keys(fields).filter(k => !modelLabel(k))).toEqual([]);
        const field = fields['ai_gateway.request_options.enable_thinking'];
        await field.save!(false, confirm);
        expect(api.updateModelProvider).toHaveBeenCalledWith({ expected_connection_revision: 4, expected_profile_revision: 5,
            request_options: { enable_thinking: false, thinking_budget: 250 } });
        await field.save!(null, confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith({ expected_connection_revision: 4, expected_profile_revision: 5,
            request_options: { thinking_budget: 250 } });
        expect(fields['ai_gateway.api_key'].value).toBeNull();
        expect(fields['ai_gateway.request_options'].validate!([{ name: 'a', value: '1' }, { name: 'a', value: 'true' }])).toBeTruthy();
    });

    it('initializes an empty profile with both mandatory values in one write', async () => {
        api.getModelProvider.mockResolvedValue({ data: { ...initial, wire_protocol: null, max_context_bytes: null } });
        const fields = await load();
        expect(fields['ai_gateway.base_url'].disabled).toBe(true);
        await fields['ai_gateway.wire_protocol'].save!([{ protocol: initial.wire_protocol, bytes: 65536 }], confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith(expect.objectContaining({ wire_protocol: initial.wire_protocol, max_context_bytes: 65536 }));
    });

    it('switches to Responses with a clean profile and saves loading independently', async () => {
        api.getModelProvider.mockResolvedValue({ data: initial });
        await (await load())['ai_gateway.wire_protocol'].save!('open_ai_responses', confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith(expect.objectContaining({
            wire_protocol: 'open_ai_responses', request_options: {}, output_limit_field: 'max_output_tokens',
        }));
        const source = { ...initial, model: 'agent', base_url: 'https://example.test', wire_protocol: 'open_ai_responses', request_options: {}, reasoning_contract: 'deepseek_responses', native_tool_loading: false };
        api.getModelProvider.mockResolvedValue({ data: source });
        const fields = await load();
        expect(fields['ai_gateway.request_options.enable_thinking'].disabled).toBe(true);
        const effort = fields['ai_gateway.request_options.reasoning'];
        expect(effort.choices!.map(choice => choice.value)).toEqual(['none', 'low', 'high', 'max']);
        await effort.save!('max', confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith(expect.objectContaining({ request_options: { reasoning: { effort: 'max' } } }));
        expect(fields['ai_gateway.native_tool_loading'].disabled).toBe(false);
        await fields['ai_gateway.native_tool_loading'].save!(true, confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith({ expected_connection_revision: 4, expected_profile_revision: 5,
            native_tool_loading: true, expected_native_tool_loading: false, request_options: {} });
        api.getApprovalModelProvider.mockResolvedValue({ data: { ...source, enabled: true, configuration_revision: 9 } });
        expect((await load(true))['approval_gateway.native_tool_loading']).toBeUndefined();
    });

    it('uses approval revisions when clearing the stored key', async () => {
        api.getApprovalModelProvider.mockResolvedValue({ data: { ...initial, enabled: false, configuration_revision: 8 } });
        const fields = await load(true);
        await fields['approval_gateway.api_key'].save!(null, confirm);
        expect(api.updateApprovalModelProvider).toHaveBeenCalledWith({ expected_connection_revision: 4, expected_profile_revision: 5,
            expected_configuration_revision: 8, request_options: initial.request_options, api_key: '' });
    });

    it('confirms removal of adaptive effort and keeps the remaining Anthropic options', async () => {
        const prompt_cache = { mode: 'anthropic_explicit', cache_history: true };
        api.getModelProvider.mockResolvedValue({ data: { ...initial, wire_protocol: 'anthropic_messages',
            request_options: { thinking: { type: 'adaptive', display: 'omitted' }, output_config: { effort: 'high' }, prompt_cache } } });
        const field = (await load())['ai_gateway.request_options.thinking'];
        const change = [{ type: 'enabled', budget: 128 }];
        expect(typeof field.confirm === 'function' && field.confirm(change)).toContain('pages.aiModel.thinking.effort');
        await field.save!(change, confirm);
        expect(api.updateModelProvider).toHaveBeenLastCalledWith(expect.objectContaining({
            request_options: { thinking: { type: 'enabled', budget_tokens: 128, display: 'omitted' }, prompt_cache },
        }));
    });
});
