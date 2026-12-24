import { SettingsScope } from './settings-scope';
import { getSettingsCatalog, queryHostFlags, updateHostFlags } from '@/services/clients';
import { useGetCurrentUser } from '@/services/hooks/userController/useGetCurrentUser';
import { useQueryServerInfo } from '@/services/hooks/systemController/useQueryServerInfo';
import type { HostFlagsPatch } from '@/services/types';
import SettingsExplorer from './settings-explorer';
import type { Fields, FlatField, Resolver, Value } from './flat-types';
import { localSource } from './flat-host';
import { policySource, policyLabel } from './flat-policy';
import { modelSource, modelLabel } from './flat-model';

type HostFlagRule = {
    kind?: FlatField['kind'];
    min?: number;
    max?: number;
    choices?: readonly string[];
    defaultLabelKey?: string;
    validate?: (value: Value, t: Parameters<Resolver>[1]['t']) => string | undefined;
};

function validateSessionUploadDir(value: Value, t: Parameters<Resolver>[1]['t']): string | undefined {
    if (value == null) return undefined;
    if (typeof value !== 'string') return t('flags.invalidSessionUploadDir');
    const trimmed = value.trim();
    if (!trimmed || trimmed.length > 4096) return t('flags.invalidSessionUploadDir');
    for (let i = 0; i < trimmed.length; i += 1) {
        const code = trimmed.charCodeAt(i);
        // verify-error-codes: allow
        if (code < 0x20 || code === 0x7f) return t('flags.invalidSessionUploadDir');
    }
    if (trimmed.startsWith('\\\\') || trimmed.startsWith('//')) return t('flags.invalidSessionUploadDir');
    const isUnixAbs = trimmed.startsWith('/');
    const isWinAbs = /^[A-Za-z]:[\\/]/.test(trimmed);
    if (!isUnixAbs && !isWinAbs) return t('flags.invalidSessionUploadDir');
    if (trimmed === '/' || /^[A-Za-z]:[\\/]?$/.test(trimmed)) return t('flags.invalidSessionUploadDir');
    if (trimmed.split(/[\\/]+/).some(segment => segment === '..')) return t('flags.invalidSessionUploadDir');
    return undefined;
}

const controls = {
    max_ancestor_depth: { min: 0, max: 32 },
    max_ancestor_labels: { min: 0, max: 8 },
    max_context_ancestors: { min: 0, max: 3 },
    ui_readback_initial_delay_ms: { min: 10, max: 200 },
    ui_readback_retries: { min: 0, max: 4 },
    ui_readback_batch_budget_ms: { min: 0, max: 3000 },
    webrtc_ice_disconnected_timeout_secs: { min: 1 },
    webrtc_ice_failed_timeout_secs: { min: 1 },
    worker_heartbeat_timeout_secs: { min: 6 },
    worker_heartbeat_watchdog_enabled: {},
    adaptive_debounce_ms: { min: 100, max: 3600000 },
    adaptive_min_delta_px: { min: 1, max: 1024 },
    adaptive_throttle_ms: { min: 0, max: 60000 },
    tokio_console_enabled: {},
    enable_d3d_debug: {},
    x264_encoder_quality: { min: 1, max: 51 },
    x264_encoder_gop: { max: 4294967295 },
    h264_encoder_bps: { min: 1, max: 4294967295 },
    h264_encoder_gop: { max: 4294967295 },
    vp8_encoder_bps: { min: 1000, max: 4294967295 },
    vp8_encoder_quality: { max: 63 },
    vp9_encoder_bps: { min: 1000, max: 4294967295 },
    vp9_encoder_quality: { max: 63 },
    av1_encoder_crf: { max: 63 },
    av1_encoder_preset: { max: 13 },
    av1_encoder_rtc: {},
    av1_encoder_target_bps: { max: 4294967295 },
    opus_encoder_application: { choices: ['Audio', 'Voip', 'LowDelay'] },
    agent_session_upload_dir: {
        kind: 'text',
        defaultLabelKey: 'flags.defaultSessionUploadDir',
        validate: validateSessionUploadDir,
    },
} satisfies Record<keyof HostFlagsPatch, HostFlagRule>;

export const resolveHost: Resolver = (entry, ctx) => {
    if (!Object.hasOwn(controls, entry.key)) return localSource(entry, ctx) ?? modelSource(entry, ctx) ?? policySource(entry, ctx);
    const { t } = ctx;
    return { id: 'host-tuning', async load(signal) {
        const data = (await queryHostFlags({ signal })).data! as Record<string, { default?: unknown; override?: unknown; invalid: boolean } | null | undefined>;
        const fields: Fields = {};
        for (const [name, rule] of Object.entries(controls)) {
            const key = name as keyof typeof controls;
            const view = data[key];
            if (!view) continue;
            const { choices, min, max, kind: explicitKind, defaultLabelKey, validate } = rule as HostFlagRule;
            const d = view.default;
            const kind: FlatField['kind'] = explicitKind ?? (typeof d === 'boolean' || choices ? 'select' : 'number');
            const disabled = key === 'av1_encoder_target_bps' && (data.av1_encoder_rtc?.override ?? data.av1_encoder_rtc?.default) === false;
            const defaultValue = defaultLabelKey
                ? t(defaultLabelKey)
                : d == null ? t('flags.auto') : typeof d === 'boolean' ? t(d ? 'settings.choice.on' : 'settings.choice.off') : String(d);
            fields[key] = {
                kind,
                value: (view.override ?? null) as Value,
                defaultLabel: t('flags.choiceDefault', {
                    value: defaultValue,
                    ...(defaultLabelKey ? { interpolation: { escapeValue: false } } : {}),
                }),
                invalid: view.invalid,
                ...(kind === 'number' ? { min: min ?? 0, max } : {}),
                disabled,
                hint: key.startsWith('ui_readback_') || key.startsWith('max_ancestor_') || key === 'max_context_ancestors' || key === 'agent_session_upload_dir'
                    ? t('flags.hint.' + key)
                    : disabled ? t('flags.av1RequiresRtc')
                    : key.includes('_encoder_') || key === 'enable_d3d_debug' || key === 'tokio_console_enabled' ? t('flags.restart') : undefined,
                choices: choices?.map(value => ({ value, label: value })),
                ...(validate ? { validate: (value: Value) => validate(value, t) } : {}),
                save: value => updateHostFlags({ [key]: value } as HostFlagsPatch),
            };
        }
        return fields;
    } };
};

function labelFor(key: string) {
    return modelLabel(key) ?? policyLabel(key);
}

export default function HostFlags() {
    const user = useGetCurrentUser().data?.data;
    const mode = useQueryServerInfo().data?.data?.startup_mode;
    if (!mode || !user || user.target_connection_id != null) return null;
    return <SettingsScope><SettingsExplorer resolve={resolveHost} labelFor={labelFor} scope="local" identity={`local:${user.user_id ?? user.name}:${mode}`}
        load={(custom, signal) => getSettingsCatalog(custom ? { view: 'customized' } : {}, { signal })} /></SettingsScope>;
}
