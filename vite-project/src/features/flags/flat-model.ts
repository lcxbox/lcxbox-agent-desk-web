import { supportsNativeToolLoading } from '@/lib/model-protocol-options';
import { getApprovalModelProvider, getModelProvider, updateApprovalModelProvider, updateModelProvider } from '@/services/clients';
import type { ApprovalModelUpdate, ModelProviderUpdate, ResponseFormatMode } from '@/services/types';
import type { Fields, Resolver } from './flat-types';
import { profileFields, profileLabel, protocols } from './flat-model-profile';

const gatewayLabels: Record<string, string> = {
    enabled: 'pages.approvalModel.enabled',
    response_format: 'pages.aiModel.settings.responseFormat',
    exec_enabled: 'pages.aiModel.settings.execEnabled',
    max_steps_per_turn: 'pages.aiModel.settings.maxStepsPerTurn',
    max_same_tool_calls_per_turn: 'pages.aiModel.settings.maxSameToolCallsPerTurn',
    exec_approval_timeout_secs: 'pages.aiModel.settings.execApprovalTimeout',
    application_scope_default_uses: 'pages.aiModel.settings.applicationScopeUses',
};

export function modelLabel(key: string): string | undefined {
    if (!key.startsWith('ai_gateway.') && !key.startsWith('approval_gateway.')) return;
    return gatewayLabels[key.split('.')[1]] ?? profileLabel(key);
}

export const modelSource: Resolver = ({ key }, { t }) => {
    const prefix = key.split('.')[0];
    if (prefix !== 'ai_gateway' && prefix !== 'approval_gateway') return;
    return { id: prefix, load: async signal => {
        const response = prefix === 'ai_gateway' ? await getModelProvider({ signal }) : await getApprovalModelProvider({ signal });
        const snapshot = response.data;
        const current = snapshot?.active;
        const profiles = snapshot?.profiles;
        if (!current || !profiles) throw new Error(t('flags.loadFailed'));
        const save = async (patch: Partial<ModelProviderUpdate & ApprovalModelUpdate>) => {
            const payload = {
                ...patch,
                expected_connection_revision: current.connection_revision,
                expected_profile_revision: current.profile_revision,
                expected_configuration_revision: current.configuration_revision,
                expected_profiles_revision: profiles.revision,
            };
            const result = prefix === 'approval_gateway'
                ? await updateApprovalModelProvider(payload)
                : await updateModelProvider(payload);
            if (!result.success) throw new Error(result.message || t('flags.saveFailed'));
        };
        const pageLabel = prefix === 'ai_gateway' ? t('pages.aiModel.settings.title') : t('pages.approvalModel.title');
        const redirectHint = t('flags.hint.gatewayManagedInSettings', { page: pageLabel });
        const fields: Fields = {
            ...profileFields(t, current.wire_protocol, current, save),
            wire_protocol: { kind: 'select', value: current.wire_protocol ?? null, choices: protocols(t), disabled: true, hint: redirectHint },
            model: { kind: 'text', required: true, value: current.model ?? '', save: async v => save({ model: String(v) }) },
            base_url: { kind: 'text', required: true, value: current.base_url ?? '', disabled: true, hint: redirectHint },
            api_key: { kind: 'password', value: null, configured: current.api_key_set, disabled: true, hint: redirectHint },
        };
        if (prefix === 'approval_gateway' && 'enabled' in current) {
            fields.enabled = { kind: 'select', value: current.enabled, confirm: t('flags.confirm'), save: async v => save({ enabled: v === true }) };
        } else if (prefix === 'ai_gateway' && 'native_tool_loading' in current) {
            fields.native_tool_loading = { kind: 'select', value: current.native_tool_loading,
                disabled: !current.model || !current.base_url || !current.api_key_set ||
                    !supportsNativeToolLoading(current.wire_protocol, current.anthropic_prefix_binding),
                confirm: t('pages.aiModel.settings.nativeToolLoadingHint'),
                save: async v => save({ native_tool_loading: v === true, expected_native_tool_loading: current.native_tool_loading }) };
            fields.supports_image_input = { kind: 'select', value: current.supports_image_input, save: async v => save({ supports_image_input: v === true }) };
            fields.response_format = { kind: 'select', choices: [
                { value: 'none', label: t('pages.aiModel.settings.responseFormat.none') },
                { value: 'json_object', label: t('pages.aiModel.settings.responseFormat.jsonObject') },
                { value: 'json_schema', label: t('pages.aiModel.settings.responseFormat.jsonSchema') },
            ], value: current.response_format,
                save: async v => save({ response_format: v as ResponseFormatMode }) };
            fields.exec_enabled = { kind: 'select', value: current.exec_enabled, confirm: t('flags.confirm'), save: async v => save({ exec_enabled: v === true }) };
            for (const [name, min, max] of [
                ['max_steps_per_turn', current.max_same_tool_calls_per_turn, 1000],
                ['max_same_tool_calls_per_turn', 1, Math.min(current.max_steps_per_turn, 500)],
                ['exec_approval_timeout_secs', 30, 1800],
                ['application_scope_default_uses', 1, 16],
            ] as const) {
                fields[name] = { kind: 'number', value: current[name], min, max, required: true, save: async v => save({ [name]: Number(v) }) };
            }
        }
        // State 1 initialization and endpoint mutations stay on the dedicated gateway settings page.
        if (!current.wire_protocol || !current.model || !current.base_url || current.max_context_tokens == null) {
            for (const field of Object.values(fields)) Object.assign(field, { disabled: true, hint: redirectHint });
        }
        const draftScope = [
            current.connection_revision,
            current.profile_revision,
            current.configuration_revision,
            profiles.revision,
            profiles.active_profile_id ?? '',
        ].join(':');
        return Object.fromEntries(Object.entries(fields).map(([name, field]) => [prefix + '.' + name, { ...field, draftScope }]));
    } };
};
