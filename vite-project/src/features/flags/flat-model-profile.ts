import {
    outputLimitFields,
    patchNestedObjectOption,
    reasoningContracts,
    responseEfforts,
    sanitizeReasoningOptionsForContract,
} from '@/lib/model-protocol-options';
import type { TFunction } from 'i18next';
import type { Fields, Item, Value } from './flat-types';

const labels: Record<string, string> = {
    wire_protocol: 'pages.aiModel.settings.provider',
    model: 'pages.aiModel.settings.model',
    base_url: 'pages.aiModel.settings.baseUrl',
    api_key: 'pages.aiModel.settings.apiKey',
    reasoning_contract: 'pages.aiModel.thinking.contract',
    anthropic_prefix_binding: 'pages.aiModel.thinking.prefix',
    output_limit_field: 'pages.aiModel.settings.outputLimitField',
    runtime_max_output_tokens: 'pages.aiModel.settings.runtimeBudget',
    max_context_tokens: 'pages.aiModel.settings.maxContextTokens',
    supports_image_input: 'pages.aiModel.settings.supportsImageInput',
    request_options: 'pages.aiModel.settings.requestOptions',
    enable_thinking: 'flags.enableThinking',
    thinking_budget: 'flags.thinkingBudget',
    thinking: 'pages.aiModel.thinking.mode',
    native_tool_loading: 'pages.aiModel.settings.nativeToolLoading',
    reasoning: 'pages.aiModel.thinking.effort',
    reasoning_effort: 'pages.aiModel.thinking.effort',
    output_config: 'pages.aiModel.thinking.effort',
    prompt_cache: 'pages.aiModel.cache.label',
    context_management: 'pages.aiModel.thinking.clear',
};

export function profileLabel(key: string) {
    return labels[key.split('.').pop()!];
}

export const choices = (...values: string[]) => values.map(value => ({ value, label: value }));
export const protocols = (t: TFunction) => [
    { value: 'open_ai_chat_completions', label: t('pages.aiModel.settings.provider.openaiCompatible') },
    { value: 'open_ai_responses', label: t('pages.aiModel.settings.provider.responses') },
    { value: 'anthropic_messages', label: t('pages.aiModel.settings.provider.anthropic') },
];

interface Profile {
    max_context_tokens?: number | null;
    runtime_max_output_tokens: number;
    output_limit_field: string;
    reasoning_contract: string;
    anthropic_prefix_binding: boolean;
    request_options: object;
}

export function profileFields(t: TFunction, protocol: string | null | undefined, profile: Profile,
    save: (change: Partial<Profile>) => Promise<unknown>): Fields {
    const anthropic = protocol === 'anthropic_messages';
    const responses = protocol === 'open_ai_responses';
    const contracts = reasoningContracts(protocol);
    const options = (profile.request_options ?? {}) as Record<string, unknown>;
    const fallback = t('flags.providerDefault');
    const invalid = t('pages.aiModel.thinking.invalidJson');
    const writeOption = (key: string, value: unknown) => {
        const next = { ...options };
        if (value == null) delete next[key];
        else next[key] = value;
        return save({ request_options: next });
    };
    const rows = (obj: object) => Object.entries(obj).map(([name, value]) => ({ name, value: JSON.stringify(value) }));
    const decode = (value: Value) => {
        const entries = (value as Item[]).map(row => [String(row.name).trim(), JSON.parse(String(row.value))] as const);
        const data = Object.fromEntries(entries);
        if (entries.length !== Object.keys(data).length || Object.hasOwn(data, '')) throw new Error(invalid);
        return data;
    };
    const columns = [
        { name: 'name', label: t('common.name'), kind: 'text' as const, required: true },
        { name: 'value', label: 'JSON', kind: 'textarea' as const, required: true },
    ];
    const validate = (v: Value) => {
        if (v == null) return;
        try { decode(v); } catch { return invalid; }
    };
    const fields: Fields = {
        max_context_tokens: { kind: 'number', value: profile.max_context_tokens ?? null, min: 4096, max: 10000000, required: true,
            save: async v => save({ max_context_tokens: Number(v) }) },
        runtime_max_output_tokens: { kind: 'number', value: profile.runtime_max_output_tokens, min: 1, max: Number.MAX_SAFE_INTEGER, required: true,
            save: async v => save({ runtime_max_output_tokens: Number(v) }) },
        output_limit_field: { kind: 'select', value: profile.output_limit_field,
            choices: choices(...outputLimitFields(protocol)),
            save: async v => save({ output_limit_field: String(v) }) },
        reasoning_contract: { kind: 'select', value: profile.reasoning_contract,
            choices: contracts.map(value => ({ value, label: t('pages.aiModel.thinking.contract.' + value) })),
            confirm: v => profile.anthropic_prefix_binding && v !== 'anthropic_messages'
                ? t('pages.aiModel.thinking.prefix') + ' → ' + t('settings.choice.off') : undefined,
            save: async v => {
                const next = sanitizeReasoningOptionsForContract(options, protocol, String(v));
                const changed = next.reasoning !== options.reasoning || JSON.stringify(next.reasoning) !== JSON.stringify(options.reasoning);
                return save({
                    reasoning_contract: String(v),
                    anthropic_prefix_binding: v === 'anthropic_messages' && profile.anthropic_prefix_binding,
                    ...(changed && { request_options: next }),
                });
            } },
        anthropic_prefix_binding: { kind: 'select', value: profile.anthropic_prefix_binding, disabled: profile.reasoning_contract !== 'anthropic_messages',
            save: async v => save({ anthropic_prefix_binding: v === true }) },
        request_options: { kind: 'list', value: rows(options), columns, newItem: { name: '', value: '' }, validate,
            save: async v => save({ request_options: decode(v) }) },
        'request_options.enable_thinking': { kind: 'select', disabled: anthropic || responses, defaultLabel: fallback,
            value: typeof options.enable_thinking === 'boolean' ? options.enable_thinking : null,
            save: async v => writeOption('enable_thinking', v) },
        'request_options.thinking_budget': { kind: 'number', disabled: anthropic || responses, defaultLabel: fallback, min: 1,
            value: typeof options.thinking_budget === 'number' ? options.thinking_budget : null,
            save: async v => writeOption('thinking_budget', v) },
        'request_options.reasoning': { kind: 'select', disabled: !responses, defaultLabel: fallback,
            choices: choices(...responseEfforts(profile.reasoning_contract)),
            value: (options.reasoning as { effort?: string })?.effort ?? null,
            save: async v => save({
                request_options: patchNestedObjectOption(options, 'reasoning', { effort: v == null ? null : v }),
            }) },
        'request_options.reasoning_effort': { kind: 'select', disabled: anthropic || responses, defaultLabel: fallback,
            choices: profile.reasoning_contract === 'deepseek_chat' ? choices('low','high','max') : choices('none','minimal','low','medium','high','xhigh'),
            value: typeof options.reasoning_effort === 'string' ? options.reasoning_effort : null,
            save: async v => writeOption('reasoning_effort', v) },
    };
    const thinking = options.thinking as { type?: string; budget_tokens?: number; display?: string } | undefined;
    const output = options.output_config as { effort?: string } | undefined;
    const cache = options.prompt_cache as { mode?: string; cache_history?: boolean } | undefined;
    const context = options.context_management as { edits?: { keep?: 'all' | { value: number } }[] } | undefined;
    const keep = context?.edits?.[0]?.keep;
    const modes = ['enabled', 'disabled', ...(anthropic ? ['adaptive'] : [])]
        .map(value => ({ value, label: t('pages.aiModel.thinking.mode.' + value) }));
    fields['request_options.thinking'] = {
        kind: 'list', fixed: true, defaultLabel: fallback, disabled: responses || profile.reasoning_contract === 'openai_chat',
        columns: [
            { name: 'type', kind: 'select', label: t('pages.aiModel.thinking.mode'), choices: modes, required: true },
            ...(anthropic ? [{ name: 'budget', kind: 'number' as const, min: 1, label: t('pages.aiModel.thinking.manualBudget') }] : []),
        ],
        value: thinking ? [{ type: thinking.type ?? null, budget: thinking.budget_tokens ?? null }] : null,
        newItem: { type: null, budget: null },
        validate: v => {
            const item = Array.isArray(v) && v[0];
            if (anthropic && item && item.type === 'enabled' && !item.budget) return t('pages.aiModel.thinking.manualBudget');
        },
        confirm: v => anthropic && output && (!Array.isArray(v) || v[0].type !== 'adaptive')
            ? t('pages.aiModel.thinking.effort') + ' → ' + fallback : undefined,
        save: async v => {
            const item = Array.isArray(v) ? v[0] : null;
            const next = { ...options };
            if (item) {
                next.thinking = {
                    type: item.type,
                    ...(anthropic && item.type === 'enabled' && { budget_tokens: item.budget }),
                    ...(anthropic && item.type !== 'disabled' && thinking?.display && { display: thinking.display }),
                };
            } else delete next.thinking;
            if (anthropic && item?.type !== 'adaptive') delete next.output_config;
            return save({ request_options: next });
        },
    };
    fields['request_options.output_config'] = {
        kind: 'select', defaultLabel: fallback, disabled: !anthropic || thinking?.type !== 'adaptive',
        choices: choices('low', 'medium', 'high', 'max'), value: output?.effort ?? null,
        save: async v => writeOption('output_config', v == null ? null : { ...output, effort: v }),
    };
    fields['request_options.prompt_cache'] = {
        kind: 'list', fixed: true, disabled: !anthropic, defaultLabel: t('pages.aiModel.cache.default'),
        columns: [{ name: 'history', kind: 'select', label: t('pages.aiModel.cache.history') }],
        hint: t('pages.aiModel.cache.explicit'), value: cache ? [{ history: cache.cache_history ?? false }] : null,
        newItem: { history: false }, save: async v => writeOption('prompt_cache',
            Array.isArray(v) ? { mode: 'anthropic_explicit', cache_history: v[0].history } : null),
    };
    fields['request_options.context_management'] = {
        kind: 'list', fixed: true, defaultLabel: fallback, disabled: !anthropic,
        columns: [
            { name: 'all', kind: 'select', label: t('pages.aiModel.thinking.keepAll') },
            { name: 'turns', kind: 'number', min: 1, label: t('pages.aiModel.thinking.keepTurns') },
        ],
        value: context ? [{ all: keep === 'all', turns: keep === 'all' ? null : keep?.value ?? null }] : null,
        newItem: { all: false, turns: 1 },
        validate: v => Array.isArray(v) && !v[0].all && !v[0].turns ? t('pages.aiModel.thinking.keepTurns') : undefined,
        save: async v => writeOption('context_management', Array.isArray(v) ? { edits: [{
            type: 'clear_thinking_20251015', keep: v[0].all ? 'all' : { type: 'thinking_turns', value: v[0].turns },
        }] } : null),
    };
    return fields;
}
