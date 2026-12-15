import { DeploymentNote } from './local-labels';
import { SettingsScope } from './settings-scope';
import { lazy } from 'react';
import { getSettingsCatalog, queryHostFlags, updateHostFlags } from '@/services/clients';
import { useGetCurrentUser } from '@/services/hooks/userController/useGetCurrentUser';
import { useQueryServerInfo } from '@/services/hooks/systemController/useQueryServerInfo';
import type { HostFlagsPatch } from '@/services/types';
import SettingsExplorer, { type Editors, type GroupProps } from './settings-explorer';
import { OverrideGroup, type Field } from './override-group';

const controls = {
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
} satisfies Record<keyof HostFlagsPatch, Omit<Field, 'key'>>;

function HostTuning({ keys, group }: GroupProps) {
    const user = useGetCurrentUser().data?.data;
    return <OverrideGroup group={group} scope={'local:' + (user?.user_id ?? user?.name)}
        fields={keys.map(key => ({ key, ...controls[key as keyof typeof controls] }))}
        load={async signal => (await queryHostFlags({ signal })).data!}
        save={async changes => (await updateHostFlags(changes as HostFlagsPatch)).data!} />;
}

const editors: Editors = {
    deployment: DeploymentNote,
    ice: HostTuning, watchdog: HostTuning, debug: HostTuning, display: HostTuning, encoders: HostTuning,
    'system': lazy(() => import('@/features/settings/system-settings').then(m => ({ default: m.SystemSettings }))),
    'outbound': lazy(() => import('@/features/settings/desk-connection-settings').then(m => ({ default: m.DeskConnectionSettings }))),
    'log': lazy(() => import('@/features/settings/log-settings').then(m => ({ default: m.LogSettings }))),
    'turn': lazy(() => import('@/features/settings/turn-settings').then(m => ({ default: m.TurnSettings }))),
    'traversal': lazy(() => import('@/features/settings/turn-client-settings').then(m => ({ default: m.TurnClientSettingsPage }))),
    'security': lazy(() => import('@/features/settings/security-settings').then(m => ({ default: m.SecuritySettings }))),
    'signal-token': lazy(() => import('@/features/settings/signal-token-settings').then(m => ({ default: m.SignalTokenSettings }))),
    'device-codes': lazy(() => import('@/features/settings/device-code-list').then(m => ({ default: m.DeviceCodeList }))),
    'virtual': lazy(() => import('@/features/settings/virtual-display-settings').then(m => ({ default: m.VirtualDisplaySettings }))),
    'ai-policy': lazy(() => import('@/features/settings/ai-policy-settings').then(m => ({ default: m.AiPolicySettings }))),
    'terminal': lazy(() => import('@/features/settings/host-preferences').then(m => ({ default: m.TerminalPreferences }))),
    'desktop': lazy(() => import('@/features/settings/host-preferences').then(m => ({ default: m.DesktopPreferences }))),
    'gateway': lazy(() => import('@/features/settings/ai-model-settings').then(m => ({ default: m.AiModelSettings }))),
    'approval': lazy(() => import('@/features/settings/approval-model-settings').then(m => ({ default: m.ApprovalModelSettings }))),
    'search': lazy(() => import('@/features/settings/web-search-settings').then(m => ({ default: m.WebSearchSettings }))),
    'issues': lazy(() => import('@/features/settings/issue-connections-settings').then(m => ({ default: () => <m.IssueConnectionsSettings /> }))),
    'skills': lazy(() => import('@/features/settings/agent-skills-settings').then(m => ({ default: m.PlatformAgentSkills }))),
    'schedule': lazy(() => import('@/features/settings/schedule-budget-settings')),
    'subagent': lazy(() => import('@/features/settings/subagent-policy-settings')),
    'automation': lazy(() => import('@/features/settings/automation-policy-settings')),
    'research': lazy(() => import('@/features/settings/web-research-policy-settings')),
    'goal': lazy(() => import('@/features/settings/goal-budget-policy-settings')),
    'completion': lazy(() => import('@/features/settings/terminal-completion-settings').then(m => ({ default: m.TerminalCompletionSettings }))),
    'context': lazy(() => import('@/features/settings/context-management-settings').then(m => ({ default: m.ContextManagementSettings }))),
    'redaction': lazy(() => import('@/features/settings/redaction-rules-settings').then(m => ({ default: m.RedactionRulesSettings }))),
    'agent-data': lazy(() => import('@/features/settings/agent-data-policy-settings')),
    'model-metrics': lazy(() => import('@/features/settings/model-metrics-settings')),
    personalization: lazy(() => import('@/features/desk/ai-agent-personalization').then(m => ({ default: m.AgentPreferences }))),
    controller: lazy(() => import('./controller-preferences').then(m => ({ default: () => <m.ControllerPreferences owner="standalone-owner" /> }))),
    usage: lazy(() => import('@/features/usage/usage-retention').then(m => ({ default: m.UsageRetentionPage }))),
};

export default function HostFlags() {
    const user = useGetCurrentUser().data?.data;
    const mode = useQueryServerInfo().data?.data?.startup_mode;
    if (!mode || !user || user.target_connection_id != null) return null;
    return <SettingsScope><SettingsExplorer editors={editors} scope="local" identity={`local:${user.user_id ?? user.name}:${mode}`}
        load={(custom, signal) => getSettingsCatalog(custom ? { view: 'customized' } : {}, { signal })} /></SettingsScope>;
}
