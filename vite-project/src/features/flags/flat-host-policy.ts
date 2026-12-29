import * as api from '@/services/clients';
import { DEFAULT_APPROVAL_TIMEOUT } from '../settings/security-timeout';
import type { Fields, Item, Resolver } from './flat-types';

export const hostPolicy: Resolver = ({ group, key }, { t }) => {
    const confirm = t('flags.unsafe');
    if (group === 'security') return { id: 'host-security', async load(signal) {
        const d = (await api.querySecuritySettings({ signal })).data!;
        const fields: Fields = {
            'security.approval_timeout': {
                kind: 'select', value: d.approval_timeout ?? DEFAULT_APPROVAL_TIMEOUT,
                choices: [0, 10, DEFAULT_APPROVAL_TIMEOUT, 60, 120, 300].map(value => ({
                    value, label: value === DEFAULT_APPROVAL_TIMEOUT ? t('flags.choiceDefault', { value: value + 's' })
                        : value ? value + 's' : t('security.timeout.never'),
                })),
                save: value => api.updateSecuritySettings({ ...d, approval_timeout: Number(value) }),
            },
        };
        for (const name of ['allow_remote_control', 'allow_clipboard_sync', 'allow_system_audio_capture', 'allow_private_screen',
            'allow_whiteboard', 'allow_terminal', 'allow_file_browse', 'allow_file_delete', 'allow_file_transfer'] as const) {
            fields['security.' + name] = {
                kind: 'select', value: d[name] ?? null, defaultLabel: t('security.select.prompt'),
                choices: [{ value: true, label: t('security.select.allow') }, { value: false, label: t('security.select.deny') }],
                confirm: value => value === true ? confirm : undefined,
                save: value => api.updateSecuritySettings({ ...d, [name]: value }),
            };
        }
        return fields;
    } };
    if (key === 'device_codes.length') return { id: 'device-length', async load(signal) {
        const d = (await api.getDeviceCodeSettings({ signal })).data!;
        return { [key]: { kind: 'number', min: 6, max: 64, value: d.length, confirm,
            save: value => api.updateDeviceCodeSettings({ length: Number(value), expected_revision: d.revision }) } };
    } };
    if (key.startsWith('access_code_protection.')) return { id: 'access-policy', async load(signal) {
        const { policy, revision } = (await api.getAccessCodeProtection({ signal })).data!;
        const fields: Fields = {};
        for (const name of ['request_window_sec', 'network_max_attempts', 'backoff_enabled', 'failure_window_sec',
            'max_failures', 'lock_base_sec', 'lock_max_sec'] as const) {
            fields['access_code_protection.policy.' + name] = {
                kind: name === 'backoff_enabled' ? 'select' : 'number', value: policy[name], confirm,
                min: name === 'lock_max_sec' ? policy.lock_base_sec : 1,
                max: name === 'lock_base_sec' ? policy.lock_max_sec : name.endsWith('_sec') ? 86400 : 100000,
                save: value => api.updateAccessCodeProtection({ policy: { ...policy, [name]: value }, expected_revision: revision }),
            };
        }
        return fields;
    } };
    if (group !== 'ai-policy') return;
    if (key === 'ai_agent.enabled') return { id: 'host-agent', async load(signal) {
        const d = (await api.queryAiAgentSettings({ signal })).data!;
        return { [key]: { kind: 'select', value: d.enabled, confirm: t('pages.aiPolicy.aiAgent.switchDescription'),
            save: value => api.updateAiAgentSettings({ enabled: Boolean(value), expected_revision: d.revision }) } };
    } };
    if (key.startsWith('ai_policy.')) return { id: 'host-policy', async load(signal) {
        const d = (await api.queryAiPolicySettings({ signal })).data!;
        const fields: Fields = {};
        for (const name of ['exec_enabled', 'exec_pty_enabled', 'interactive_elevation_enabled', 'allow_secrets_over_lan_plain_ws'] as const) {
            const disabled = name === 'exec_pty_enabled' && !d.exec_pty_supported
                || name === 'interactive_elevation_enabled' && !d.interactive_elevation_supported;
            fields['ai_policy.' + name] = {
                kind: 'select', value: d[name], disabled, hint: disabled ? t('flags.depends') : undefined,
                confirm: value => !value ? undefined : name === 'allow_secrets_over_lan_plain_ws' ? t('pages.aiPolicy.lanSecrets.confirmDescription') : confirm,
                save: value => api.updateAiPolicySettings({ [name]: value }),
            };
        }
        for (const [name, min, max] of [
            ['max_concurrent_executions', 1, 128], ['max_background_executions', 1, 64],
            ['max_command_runtime_seconds', 10, 7200], ['windows_sandbox_label_idle_minutes', 5, 1440],
        ] as const) {
            fields['ai_policy.' + name] = { kind: 'number', value: d[name], min, max,
                save: value => api.updateAiPolicySettings({ [name]: value }) };
        }
        return fields;
    } };
    if (key.startsWith('collection_policy.')) return { id: 'host-collection', async load(signal) {
        const d = (await api.queryCollectionPolicySettings({ signal })).data!;
        const fields: Fields = {};
        for (const name of ['allow_logs', 'allow_screen'] as const) {
            fields['collection_policy.' + name] = { kind: 'select', value: d[name] ?? (name === 'allow_screen'), confirm,
                save: value => api.updateCollectionPolicySettings({ [name]: value }) };
        }
        return fields;
    } };
    if (key === 'computer_use.allowed_application_paths') return { id: 'host-paths', manual: true, async load(signal) {
        const d = (await api.queryComputerUseApplicationPolicy({ signal })).data!;
        return { [key]: {
            kind: 'list', value: d.allowed_application_paths.map(path => ({ path })), newItem: { path: '' },
            columns: [{ kind: 'text', name: 'path', label: t('pages.applicationPolicy.paths'), required: true }],
            validate: value => (value as Item[]).some(row => !String(row.path).trim()) ? t('flags.enterValue') : undefined,
            confirm: value => (value as Item[]).length ? confirm : t('pages.applicationPolicy.unrestricted') + ' · ' + confirm,
            save: value => api.updateComputerUseApplicationPolicy({ expected_revision: d.revision,
                allowed_application_paths: (value as Item[]).map(item => String(item.path).trim()) }),
        } };
    } };
    if (key === 'computer_use.browser_semantic' || key === 'computer_use.communication_handoff') {
        return { id: 'host-communication', manual: true, async load(signal) {
            const { revision, enabled, ...settings } = (await api.queryComputerUseCommunicationPolicy({ signal })).data!;
            const fields: Fields = {};
            for (const name of ['browser_semantic', 'communication_handoff'] as const) {
                fields['computer_use.' + name] = { kind: 'select', value: settings[name], confirm,
                    hint: enabled ? undefined : t('pages.computerUseSwitches.masterOff'),
                    save: value => api.updateComputerUseCommunicationPolicy({ ...settings, expected_revision: revision, [name]: value }),
                };
            }
            return fields;
        } };
    }
    if (key.startsWith('computer_use.')) return { id: 'host-capabilities', refresh: ['host-communication'], manual: true, async load(signal) {
        const { revision, platform: _platform, ...settings } = (await api.queryComputerUseSwitches({ signal })).data!;
        const fields: Fields = {};
        for (const name of ['enabled', 'observe', 'office_semantic', 'iwork_semantic', 'generic_semantic_ui', 'raw_input_fallback'] as const) {
            const disabled = name !== 'enabled' && !settings.enabled;
            fields['computer_use.' + name] = {
                kind: 'select', value: settings[name], disabled, hint: disabled ? t('pages.computerUseSwitches.masterOff') : undefined,
                confirm: t('pages.computerUseSwitches.saveEffect'),
                save: value => api.updateComputerUseSwitches({ ...settings, expected_revision: revision, [name]: value }),
            };
        }
        return fields;
    } };
};
