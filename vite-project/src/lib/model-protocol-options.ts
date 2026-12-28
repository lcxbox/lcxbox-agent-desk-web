import { DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS } from './output-token-settings';

export const PROFILE_PRESETS = ['standard', 'deepseek', 'openai_responses', 'deepseek_responses', 'anthropic_adaptive', 'anthropic_manual', 'custom'] as const;
export const modelProtocols = ['open_ai_chat_completions', 'open_ai_responses', 'anthropic_messages'] as const;
export type ReasoningContract = 'conservative' | 'openai_chat' | 'deepseek_chat' | 'openai_responses' | 'deepseek_responses' | 'anthropic_messages';

export function reasoningContracts(protocol?: string | null): ReasoningContract[] {
    if (protocol === 'anthropic_messages') return ['conservative', 'anthropic_messages'];
    if (protocol === 'open_ai_responses') return ['conservative', 'openai_responses', 'deepseek_responses'];
    return ['conservative', 'openai_chat', 'deepseek_chat'];
}

export function outputLimitFields(protocol?: string | null) {
    if (protocol === 'open_ai_responses') return ['max_output_tokens'];
    if (protocol === 'anthropic_messages') return ['max_tokens'];
    return ['max_tokens', 'max_completion_tokens'];
}

export function responseEfforts(contract: string) {
    if (contract === 'openai_responses') return ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'];
    if (contract === 'deepseek_responses') return ['none', 'low', 'high', 'max'];
    return ['none'];
}

export function supportsNativeToolLoading(protocol?: string | null, prefixBinding = false) {
    return !prefixBinding && (protocol === 'anthropic_messages' || protocol === 'open_ai_responses');
}

export function presetProtocol(preset: string) {
    if (preset.endsWith('_responses')) return 'open_ai_responses';
    return preset.startsWith('anthropic') ? 'anthropic_messages' : 'open_ai_chat_completions';
}

export function presetContract(preset: string): ReasoningContract {
    if (preset === 'openai_responses' || preset === 'deepseek_responses') return preset;
    if (preset === 'deepseek') return 'deepseek_chat';
    return preset.startsWith('anthropic') ? 'anthropic_messages' : 'openai_chat';
}

// A confirmation applies only to the connection and model profile shown when the editor opened.
export const CONTEXT_WINDOW_TOKEN_PRESETS = [
    { value: 64_000, label: '64K' },
    { value: 128_000, label: '128K' },
    { value: 200_000, label: '200K' },
    { value: 256_000, label: '256K' },
    { value: 1_000_000, label: '1M' },
] as const;

export const MIN_MODEL_CONTEXT_TOKENS = 4_096;
export const MAX_MODEL_CONTEXT_TOKENS = 10_000_000;
export const DEFAULT_MODEL_CONTEXT_TOKENS = 128_000;

export function loadingProfileChanged<T extends object>(initial: Partial<T> | undefined, draft: T) {
    return !initial || (Object.keys(draft) as (keyof T)[]).some(key =>
        ['wire_protocol', 'base_url', 'model', 'api_key', 'clear_api_key', 'role', 'supports_image_input',
            'reasoning_contract', 'anthropic_prefix_binding', 'request_options_text', 'output_limit_field',
            'runtime_max_output_tokens', 'max_context_tokens'].includes(String(key)) && initial[key] !== draft[key]);
}

export function responsePreview(protocol: string | undefined, contract: string, safety = false) {
    if (protocol !== 'open_ai_responses') return {};
    return {
        stream: true,
        ...(contract !== 'deepseek_responses' && { store: false }),
        ...(contract === 'openai_responses' && { include: ['reasoning.encrypted_content'] }),
        ...(safety && { text: { format: { type: 'json_object' } } }),
    };
}

export function isProfilePresetSelectable(preset: string): preset is (typeof PROFILE_PRESETS)[number] {
    return PROFILE_PRESETS.some(value => preset === value);
}

export function presetProfile(preset: string) {
    const requestOptions = preset === 'deepseek_responses' ? { reasoning: { effort: 'none' } }
        : preset === 'deepseek' ? { thinking: { type: 'disabled' } }
        : preset === 'anthropic_adaptive' ? { thinking: { type: 'adaptive', display: 'omitted' } }
        : preset === 'anthropic_manual' ? { thinking: { type: 'enabled', budget_tokens: 2048, display: 'omitted' } }
        : {};
    return { requestOptions, runtimeBudget: DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS };
}

export const RESPONSE_REASONING_SUMMARIES = ['auto', 'concise', 'detailed'] as const;

export function supportsResponseReasoningSummary(protocol: string | null | undefined, contract: string): boolean {
    return protocol === 'open_ai_responses' && contract === 'openai_responses';
}

export function patchNestedObjectOption(
    options: Record<string, unknown>,
    key: string,
    patch: Record<string, unknown>,
): Record<string, unknown> {
    const next = { ...options };
    const existing = options[key];
    const base = existing && typeof existing === 'object' && !Array.isArray(existing)
        ? { ...(existing as Record<string, unknown>) }
        : {};
    for (const [field, value] of Object.entries(patch)) {
        if (value === null || value === undefined) delete base[field];
        else base[field] = value;
    }
    if (Object.keys(base).length === 0) delete next[key];
    else next[key] = base;
    return next;
}

export function updateNestedThinkingOption(
    text: string,
    key: string,
    patch: Record<string, unknown>,
): string {
    try {
        const parsed = JSON.parse(text);
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return text;
        return JSON.stringify(patchNestedObjectOption(parsed as Record<string, unknown>, key, patch), null, 2);
    } catch {
        return text;
    }
}

export function sanitizeReasoningOptionsForContract(
    options: Record<string, unknown>,
    protocol: string | null | undefined,
    nextContract: string,
): Record<string, unknown> {
    if (protocol !== 'open_ai_responses') return options;
    const reasoning = options.reasoning;
    if (!reasoning || typeof reasoning !== 'object' || Array.isArray(reasoning)) return options;
    const current = reasoning as Record<string, unknown>;
    const patch: Record<string, unknown> = {};
    if (typeof current.effort === 'string' && !responseEfforts(nextContract).includes(current.effort)) {
        patch.effort = null;
    }
    if (nextContract !== 'openai_responses' && Object.hasOwn(current, 'summary')) {
        patch.summary = null;
    }
    if (Object.keys(patch).length === 0) return options;
    return patchNestedObjectOption(options, 'reasoning', patch);
}

export function sanitizeThinkingTextForContract(
    text: string,
    protocol: string | null | undefined,
    nextContract: string,
): string {
    try {
        const parsed = JSON.parse(text);
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return text;
        const next = sanitizeReasoningOptionsForContract(parsed as Record<string, unknown>, protocol, nextContract);
        if (next === parsed) return text;
        return JSON.stringify(next, null, 2);
    } catch {
        return text;
    }
}

export function updateThinkingOption(text: string, key: string, value: unknown): string {
    const options = JSON.parse(text);
    if (!options || typeof options !== 'object' || Array.isArray(options)) throw new Error('Invalid request options');
    if (value === undefined) delete options[key];
    else options[key] = value;
    return JSON.stringify(options, null, 2);
}
