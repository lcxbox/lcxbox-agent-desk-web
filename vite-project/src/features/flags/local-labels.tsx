import type { TFunction } from 'i18next'

import type { DesktopPatch, LogPatch, OutboundPatch, SystemPatch, TerminalPatch, TurnPatch, VirtualDisplayPatch } from '@/services/types'

// Additions to the public patch types need a searchable field name.
type LocalKey = `system.${Exclude<keyof SystemPatch,'display_name'>}`
    | `desk.${keyof DesktopPatch | 'display_name'}`
    | `system.${Exclude<keyof OutboundPatch, 'signaling' | 'manager'>}`
    | `system.${'signaling' | 'manager'}_url` | 'system.signaling_token' | 'system.manager_api_token'
    | `terminal.${keyof TerminalPatch}` | `log.${keyof LogPatch}` | `turn.${keyof TurnPatch}`
    | `virtual_display.${keyof VirtualDisplayPatch}`

// Search by the same names users see on the dedicated settings pages.
const labels: Record<string, string> = {
    'system.local_signaling_token': 'flags.group.signal-token',
    'turn_client.traversal_mode': 'pages.turnClient.settings.traversalMode',
    'ai_agent.enabled': 'pages.aiPolicy.aiAgent.switch',
    'ai_policy.allow_secrets_over_lan_plain_ws': 'pages.aiPolicy.lanSecrets',
    'computer_use.allowed_application_paths': 'pages.applicationPolicy.title',
    'computer_use.browser_semantic': 'pages.communicationPolicy.browser_semantic',
    'computer_use.communication_handoff': 'pages.communicationPolicy.communication_handoff',
    'device_codes.length': 'pages.deviceCodeSettings.length',
    'access_code_protection.policy.request_window_sec': 'pages.accessCodeProtection.requestWindow',
    'access_code_protection.policy.network_max_attempts': 'pages.accessCodeProtection.networkAttempts',
    'access_code_protection.policy.backoff_enabled': 'pages.accessCodeProtection.enabled',
    'access_code_protection.policy.failure_window_sec': 'pages.accessCodeProtection.failureWindow',
    'access_code_protection.policy.max_failures': 'pages.accessCodeProtection.maxFailures',
    'access_code_protection.policy.lock_base_sec': 'pages.accessCodeProtection.lockBase',
    'access_code_protection.policy.lock_max_sec': 'pages.accessCodeProtection.lockMax',
    'system.listen_addr_ipv4': 'pages.system.settings.listenAddrIpv4',
    'system.listen_addr_ipv6': 'pages.system.settings.listenAddrIpv6',
    'system.port': 'pages.system.settings.port',
    'system.enable_ipv6': 'pages.system.settings.enableIpv6',
    'system.auto_start': 'pages.system.settings.auto_start',
    'system.host_access_indicator_enabled': 'pages.system.settings.hostAccessIndicator',
    'system.telemetry_consent': 'pages.system.settings.telemetry.title',
    'system.manager_enabled': 'pages.deskConnection.managerEnabled',
    'system.manager_url': 'pages.system.settings.managerUrl',
    'system.manager_api_token': 'pages.system.settings.managerApiToken',
    'system.signaling_url': 'pages.system.settings.signalingUrl',
    'system.signaling_token': 'pages.system.settings.signalingToken',
    'system.require_secure_signaling': 'pages.deskConnection.requireSecureSignaling',
    'desk.video_device_name': 'settings.choice.video_device_name',
    'desk.image_capture': 'settings.choice.image_capture',
    'desk.show_mouse': 'settings.choice.show_mouse',
    'desk.video_encoder': 'settings.choice.video_encoder',
    'desk.video_quality': 'settings.choice.video_quality',
    'desk.video_fps': 'settings.choice.video_fps',
    'desk.enable_dirty_rect': 'settings.choice.enable_dirty_rect',
    'desk.adaptive_bitrate': 'settings.choice.adaptive_bitrate',
    'desk.audio_capture': 'settings.choice.audio_capture',
    'desk.audio_device': 'settings.choice.audio_device',
    'desk.audio_encoder': 'settings.choice.audio_encoder',
    'desk.wayland_control_mode': 'settings.choice.wayland_control_mode',
    'desk.display_name': 'settings.choice.display',
    'log.log_level': 'pages.system.settings.logLevel',
    'log.traceback': 'pages.system.settings.traceback',
    'log.log_retention_days': 'pages.system.settings.logCleanup.logRetentionDays',
    'log.log_cleanup_threshold_percent': 'pages.system.settings.logCleanup.logCleanupThresholdPercent',
    'log.log_cleanup_interval_hours': 'pages.system.settings.logCleanup.logCleanupIntervalHours',
    'turn.enable_turn': 'pages.turn.settings.enableTurn',
    'turn.interfaces': 'pages.turn.settings.interfaces',
    'turn.realm': 'pages.turn.settings.realm',
    'turn.relay_min_port': 'pages.turn.settings.relayMinPort',
    'turn.relay_max_port': 'pages.turn.settings.relayMaxPort',
    'virtual_display.prompt_ms': 'pages.virtualDisplay.exclusive.promptMsLabel',
    'virtual_display.enabled': 'pages.virtualDisplay.enabled.title',
    'virtual_display.exclusive': 'pages.virtualDisplay.exclusive.title',
    'security.approval_timeout': 'security.permission.approvalTimeout',
    'terminal.current_terminal': 'settings.choice.terminal',
    'ai_policy.exec_enabled': 'pages.aiPolicy.execEnabled',
    'ai_policy.max_concurrent_executions': 'pages.aiPolicy.maxConcurrentExecutions',
    'ai_policy.max_background_executions': 'pages.aiPolicy.maxBackgroundExecutions',
    'ai_policy.max_command_runtime_seconds': 'pages.aiPolicy.maxCommandRuntime',
    'ai_policy.exec_pty_enabled': 'pages.aiPolicy.execPty',
    'ai_policy.interactive_elevation_enabled': 'pages.aiPolicy.interactiveElevation',
    'ai_policy.windows_sandbox_label_idle_minutes': 'pages.aiPolicy.windowsSandboxLabelIdle',
    'collection_policy.allow_logs': 'pages.collectionPolicy.allowLogs',
    'collection_policy.allow_screen': 'pages.collectionPolicy.allowScreen',
} satisfies Record<LocalKey, string> & Record<string, string>

export function localSettingTitle(key: string, t: TFunction): string | undefined {
    if (key === "desk.private_screen.*") return t("flags.deployment.private")
    if (key === "desk.adaptive_web_page_resolution") return t("flags.deployment.adaptive")
    if (key.startsWith('security.allow_')) return t('pages.init.security.' + key.slice('security.'.length))
    if (key.endsWith('.enable_thinking')) return t('flags.enableThinking')
    if (key.endsWith('.thinking_budget')) return t('flags.thinkingBudget')
    if (Object.hasOwn(labels,key)) return t(labels[key])
    if (key.startsWith('computer_use.')) return t('pages.computerUseSwitches.' + key.split('.')[1])
}
