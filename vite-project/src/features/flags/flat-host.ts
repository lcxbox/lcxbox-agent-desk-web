import * as api from '@/services/clients';
import type { DesktopPatch, TurnPatch } from '@/services/types';
import type { Fields, FlatSource, Item, Resolver } from './flat-types';
import { hostPolicy } from './flat-host-policy';

function source(id: string, load: FlatSource['load']): FlatSource {
    return { id: 'host-' + id, load };
}

const choices = (values: string[]) => values.map(value => ({ value, label: value }));

export const localSource: Resolver = (entry, context) => {
    const { t } = context;
    const reset = t('flags.default');
    const unsafe = t('flags.unsafe');
    if (entry.key === 'system.telemetry_consent') return source('telemetry', async signal => {
        const d = (await api.queryTelemetryStatus({ signal })).data!;
        return { [entry.key]: {
            kind: 'select', value: d.consented ?? null, hint: t('pages.system.settings.telemetry.restartRequired'),
            choices: [
                ...(d.consented == null ? [{ value: null, label: t('flags.none'), disabled: true }] : []),
                { value: true, label: t('settings.choice.yes') }, { value: false, label: t('settings.choice.no') },
            ],
            save: value => api.updateTelemetryConsent({ consent: value === true }),
        } };
    });
    switch (entry.group) {
        case 'system': return source('system', async signal => {
            const d = (await api.querySettings({ signal })).data!;
            const fields: Fields = {
                'desk.display_name': { kind: 'text', value: d.display_name ?? null, defaultLabel: t('settings.choice.host'),
                    save: value => api.updateSettings({ display_name: value as string | null }) },
                'system.auto_start': { kind: 'select', value: d.auto_start ?? null, disabled: !d.auto_start_supported,
                    defaultLabel: d.system_managed_start ? undefined : t('settings.choice.os'),
                    save: value => api.updateSettings({ auto_start: value as boolean | null }) },
            };
            for (const key of ['port', 'enable_ipv6', 'host_access_indicator_enabled', 'listen_addr_ipv4', 'listen_addr_ipv6'] as const) {
                const value = d[key];
                if (value == null) continue;
                fields['system.' + key] = {
                    kind: typeof value === 'boolean' ? 'select' : typeof value === 'number' ? 'number' : 'text',
                    value, min: 1, max: 65535, required: true,
                    confirm: next => key === 'host_access_indicator_enabled' && !next ? t('pages.system.settings.hostAccessIndicator.confirm') : undefined,
                    save: next => api.updateSettings({ [key]: next }),
                };
            }
            return fields;
        });
        case 'outbound': return source('outbound', async signal => {
            const d = (await api.queryOutbound({ signal })).data!;
            const fields: Fields = {
                'system.manager_enabled': {
                    kind: 'select', value: d.manager_enabled ?? null,
                    defaultLabel: t('flags.choiceDefault', { value: t('settings.choice.on') }),
                    save: value => api.updateOutbound({ manager_enabled: value as boolean | null, manager: { expected_revision: d.manager_revision } }),
                },
                'system.require_secure_signaling': { kind: 'select', value: d.require_secure_signaling,
                    confirm: value => value ? undefined : unsafe,
                    save: value => api.updateOutbound({ require_secure_signaling: Boolean(value) }) },
            };
            for (const target of ['manager', 'signaling'] as const) {
                const revision = d[`${target}_revision`];
                const configured = d[`${target}_token_configured`];
                fields['system.' + target + '_url'] = {
                    kind: 'text', value: d[`${target}_url`] ?? null, draftScope: revision, defaultLabel: reset,
                    confirm: value => configured ? t('settings.choice.reuse', { url: String(value || '—') }) : undefined,
                    save: value => api.updateOutbound({ [target]: {
                        url: value || null, expected_revision: revision, ...(configured && { confirm_reuse: true }),
                    } }),
                };
                fields[target === 'manager' ? 'system.manager_api_token' : 'system.signaling_token'] = {
                    kind: 'password', value: null, configured, draftScope: revision,
                    defaultLabel: configured ? reset : undefined, confirm: configured ? t('settings.choice.replace') : undefined,
                    validate: value => value != null && !String(value).trim() ? t('flags.enterValue') : undefined,
                    save: value => api.updateOutbound({ [target]: { token: value || null, expected_revision: revision } }),
                };
            }
            return fields;
        });
        case 'log': return source('log', async signal => {
            const d = (await api.queryLogSettings({ signal })).data!;
            const fields: Fields = {};
            for (const key of ['log_level', 'traceback', 'log_retention_days', 'log_cleanup_threshold_percent', 'log_cleanup_interval_hours'] as const) {
                const percent = key === 'log_cleanup_threshold_percent';
                fields['log.' + key] = {
                    kind: typeof d[key] === 'number' ? 'number' : 'select', value: key === 'log_level' ? d[key].trim().toLowerCase() : d[key],
                    choices: key === 'log_level' ? choices(['trace', 'debug', 'info', 'warn', 'error']) : undefined,
                    min: percent ? 1 : 0, max: percent ? 100 : undefined,
                    save: value => api.updateLogSettings({ [key]: value }),
                };
            }
            return fields;
        });
        case 'traversal': return source('traversal', async signal => {
            const d = (await api.queryTurnClientSettings({ signal })).data!;
            return { [entry.key]: { kind: 'select', value: d.traversal_mode,
                hint: t('pages.turnClient.settings.traversalModeDesc'),
                choices: [
                    { value: 'turn', label: 'TURN (Relay)' },
                    { value: 'stun', label: 'STUN (P2P)' },
                    { value: 'none', label: 'None (Direct)' },
                ],
                save: value => api.updateTurnClientSettings({ traversal_mode: value as typeof d.traversal_mode }),
            } };
        });
        case 'turn': return source('turn', async signal => {
            const d = (await api.queryTurnSettings({ signal })).data!;
            const fields: Fields = {
                'turn.interfaces': {
                    kind: 'list', value: d.interfaces.map(item => ({ ...item })),
                    newItem: { transport: 'udp', listen: '', external: '' },
                    columns: [
                        { kind: 'select', name: 'transport', label: t('pages.turn.settings.transport'), choices: choices(['udp', 'tcp']) },
                        { kind: 'text', name: 'listen', label: t('pages.turn.settings.listen'), required: true },
                        { kind: 'text', name: 'external', label: t('pages.turn.settings.external'), required: true },
                    ],
                    save: value => api.updateTurnSettings({ interfaces: value as TurnPatch['interfaces'] }),
                },
            };
            for (const key of ['enable_turn', 'realm', 'relay_min_port', 'relay_max_port'] as const) {
                fields['turn.' + key] = {
                    kind: key === 'realm' ? 'text' : key === 'enable_turn' ? 'select' : 'number',
                    value: d[key], min: key === 'relay_max_port' ? d.relay_min_port : 1,
                    max: key === 'relay_min_port' ? d.relay_max_port : 65535, required: true,
                    save: value => api.updateTurnSettings({ [key]: value }),
                };
            }
            return fields;
        });
        case 'virtual': return source('virtual', async signal => {
            const d = (await api.queryVirtualDisplaySettings({ signal })).data!;
            const fields: Fields = {};
            for (const key of ['enabled', 'exclusive', 'prompt_ms'] as const) {
                fields['virtual_display.' + key] = {
                    kind: key === 'prompt_ms' ? 'number' : 'select', value: d[key], min: 0, max: 60000,
                    disabled: key !== 'enabled' && !d.enabled,
                    save: value => api.updateVirtualDisplaySettings({ [key]: value }),
                };
            }
            return fields;
        });
        case 'desktop': return source('desktop', async signal => {
            const d = (await api.queryDesktopPreferences({ signal })).data!;
            const fields: Fields = {
                'desk.audio_device': {
                    kind: 'list', fixed: true, defaultLabel: reset,
                    value: d.audio_device ? [{ audio_data_flow: d.audio_device.audio_data_flow, audio_device_id: d.audio_device.audio_device_id ?? '' }] : null,
                    newItem: { audio_data_flow: 'Render', audio_device_id: '' },
                    columns: [
                        { name: 'audio_data_flow', label: t('settings.choice.flow'), kind: 'select',
                            choices: ['Render', 'Capture'].map(value => ({ value, label: t('settings.choice.' + value) })) },
                        { name: 'audio_device_id', label: t('settings.choice.device'), kind: 'text' },
                    ],
                    save: value => {
                        const item = (value as Item[] | null)?.[0];
                        return api.updateDesktopPreferences({ audio_device: item ? {
                            audio_data_flow: item.audio_data_flow as 'Render' | 'Capture',
                            audio_device_id: String(item.audio_device_id).trim() || null,
                        } : null });
                    },
                },
            };
            for (const key of ['video_device_name', 'video_quality', 'video_fps', 'show_mouse', 'enable_dirty_rect', 'adaptive_bitrate'] as const) {
                fields['desk.' + key] = {
                    kind: typeof d[key] === 'number' ? 'number' : typeof d[key] === 'boolean' ? 'select' : 'text',
                    value: d[key], min: key === 'video_quality' ? 0 : 1, max: key === 'video_quality' ? 63 : 4294967295,
                    save: value => api.updateDesktopPreferences({ [key]: value }),
                };
            }
            for (const key of ['image_capture', 'video_encoder', 'audio_capture', 'audio_encoder', 'wayland_control_mode'] as const) {
                if (key === 'wayland_control_mode' && !d.wayland_supported) continue;
                fields['desk.' + key] = {
                    kind: 'select', defaultLabel: reset, value: d[key] ?? null,
                    choices: choices(key === 'wayland_control_mode' ? ['auto', 'none', 'uinput', 'portal'] : d[`${key}s`]),
                    save: value => api.updateDesktopPreferences({ [key]: value } as DesktopPatch),
                };
            }
            return fields;
        });
        case 'terminal': return source('terminal', async signal => {
            const d = (await api.queryTerminalPreferences({ signal })).data!;
            return { [entry.key]: {
                kind: 'select', value: d.current_terminal ? JSON.stringify(d.current_terminal) : null, defaultLabel: reset,
                choices: d.commands.map(cmd => ({ value: JSON.stringify(cmd), label: cmd.join(' ') })),
                save: value => api.updateTerminalPreferences({ current_terminal: value == null ? null : JSON.parse(String(value)) }),
            } };
        });
        default: return hostPolicy(entry, context);
    }
};
