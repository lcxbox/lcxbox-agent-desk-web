import { createBrowserRouter, Navigate } from 'react-router-dom';
import { AI_AGENT_CRUMB, DESK_CRUMB, SETTINGS_CRUMB, USAGE_CRUMB, crumbs } from '@/features/layout/route-crumbs';

export const router = createBrowserRouter([
    { path: '/desk/session/:connectionId', lazy: async () => ({ Component: (await import('@/features/desk/finite-device-target')).default }) },
    {
        path: '/user/login',
        lazy: async () => ({
            Component: (await import('@/features/auth/login-page')).default,
        }),
    },
    {
        path: '/init',
        lazy: async () => ({
            Component: (await import('@/features/auth/init-page')).default,
        }),
    },
    {
        path: '/private-screen',
        lazy: async () => ({
            Component: (await import('@/features/desk/private-screen-page')).default,
        }),
    },
    {
        path: '/whiteboard',
        lazy: async () => ({
            Component: (await import('@/features/desk/whiteboard-page')).default,
        }),
    },
    {
        path: '/security-approval',
        lazy: async () => ({
            Component: (await import('@/features/desk/security-approval-page')).default,
        }),
    },
    {
        path: '/host-access-status',
        lazy: async () => ({
            Component: (await import('@/features/desk/host-access-status-page')).default,
        }),
    },
    {
        path: '/',
        lazy: async () => ({
            Component: (await import('@/features/layout/layout')).AuthenticatedLayout,
        }),
        children: [
            {
                index: true,
                element: <Navigate to="/desk/list" replace />,
            },
            {
                path: 'app',
                lazy: async () => ({
                    Component: (await import('@/App')).default,
                }),
            },
            {
                path: 'schedules',
                handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'schedules.title' }),
                lazy: async () => ({ Component: (await import('@/features/schedules/oss-page')).default }),
            },
            {
                path: 'ai-agent',
                handle: crumbs({ titleKey: 'pages.aiAgent.title' }),
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-overview')).AiAgentOverview }),
            },
            {
                path: 'ai-agent/conversations',
                handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'pages.aiAgent.overview.conversationsTitle' }),
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-conversations')).default }),
            },
            {
                path: 'ai-agent/workbench',
                handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'pages.aiAgent.workbench.title' }),
                lazy: async () => ({ Component: (await import('@/features/desk/agent-workbench')).default }),
            },
            {
                path: 'ai-agent/attention',
                handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'pages.aiAgentAttention.title' }),
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-attention-page')).default }),
            },
            {
                path: 'ai-agent/conversation',
                handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'pages.aiAgent.conversations.personal' }),
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-page')).PersonalAiAgentPage }),
            },
            {
                        path: 'ai-agent/processing',
                        handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'pages.aiAgent.processing.title' }),
                        lazy: async () => ({ Component: (await import('@/features/desk/agent-processing')).default }),
                    },
                    {
                        path: 'ai-agent/history',
                        handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'pages.aiAgent.historySearch.title' }),
                        lazy: async () => ({ Component: (await import('@/features/desk/agent-history-search')).default }),
                    },
                    {
                path: 'ai-agent/memories',
                handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'pages.aiAgent.memory.title' }),
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-memories')).default }),
            },
            {
                path: 'ai-agent/personalization',
                handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'pages.aiAgent.personalization.title' }),
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-personalization')).default }),
            },
            {
                path: 'ai-agent/skills',
                handle: crumbs(AI_AGENT_CRUMB, { titleKey: 'pages.agentSkills.personal.title' }),
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-skills')).default }),
            },
            {
                path: 'desk/list',
                handle: crumbs({ titleKey: 'menu.desk' }),
                lazy: async () => ({
                    Component: (await import('@/features/desk/desk-list')).default,
                }),
            },
            { path: 'desk/device/:deviceId', handle: crumbs(DESK_CRUMB), lazy: async () => ({ Component: (await import('@/features/desk/device-target')).default }),
                children: [
                    { index: true, handle: crumbs({ titleKey: 'pages.deskDashboard.crumb' }), lazy: async () => ({ Component: (await import('@/features/desk/desk-dashboard')).default }) },
                    { path: 'control', handle: crumbs({ titleKey: 'menu.desktop' }), lazy: async () => ({ Component: (await import('@/features/desk/desk-session')).default }) },
                    { path: 'files', handle: crumbs({ titleKey: 'menu.file-list' }), lazy: async () => ({ Component: (await import('@/features/file-manager/file-list')).default }) },
                    { path: 'terminal', handle: crumbs({ titleKey: 'menu.terminal' }), lazy: async () => ({ Component: (await import('@/features/terminal/terminal-session-launcher')).default }) },
                    { path: 'browser-setup', handle: crumbs({ titleKey: 'pages.aiAgent.browserSetup.crumb' }), lazy: async () => ({ Component: (await import('@/features/desk/browser-setup-page')).default }) },
                    { path: 'agent', handle: crumbs({ titleKey: 'pages.aiAgent.title' }), lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-page')).default }) },
                ],
            },
            {
                path: 'support',
                handle: crumbs({ titleKey: 'menu.support' }),
                lazy: async () => ({
                    Component: (await import('@/features/support/support-page')).SupportPage,
                }),
            },
            {
                path: 'system',
                handle: crumbs(SETTINGS_CRUMB),
                lazy: async () => ({
                    Component: (await import('@/features/settings/settings-layout')).SettingsLayout,
                }),
                children: [
                    {
                        index: true,
                        lazy: async () => ({
                            Component: (await import('@/features/settings/settings-overview')).SettingsOverview,
                        }),
                    },
                    {
                        path: 'flags',
                        handle: crumbs({ titleKey: 'flags.title' }),
                        lazy: async () => ({ Component: (await import('@/features/flags/host-flags')).default }),
                    },
                    {
                        path: 'settings',
                        handle: crumbs({ titleKey: 'menu.settings.system' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/system-settings')).SystemSettings,
                        }),
                    },
                    {
                        path: 'turn',
                        handle: crumbs({ titleKey: 'menu.settings.turn' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/turn-settings')).TurnSettings,
                        }),
                    },
                    {
                        path: 'turn-client',
                        handle: crumbs({ titleKey: 'menu.settings.turnClient' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/turn-client-settings')).TurnClientSettingsPage,
                        }),
                    },
                    {
                        path: 'desk-connection',
                        handle: crumbs({ titleKey: 'menu.settings.deskConnection' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/desk-connection-settings')).DeskConnectionSettings,
                        }),
                    },
                    {
                        path: 'signal-token',
                        handle: crumbs({ titleKey: 'menu.settings.signalToken' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/signal-token-settings')).SignalTokenSettings,
                        }),
                    },
                    {
                        path: 'log',
                        handle: crumbs({ titleKey: 'menu.settings.log' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/log-settings')).LogSettings,
                        }),
                    },
                    {
                        path: 'security',
                        handle: crumbs({ titleKey: 'menu.settings.security' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/security-settings')).SecuritySettings,
                        }),
                    },
                    {
                        path: 'device-codes',
                        handle: crumbs({ titleKey: 'menu.settings.deviceCode' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/device-code-list')).DeviceCodeList,
                        }),
                    },
                    {
                        path: 'virtual-display',
                        handle: crumbs({ titleKey: 'menu.settings.virtualDisplay' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/virtual-display-settings')).VirtualDisplaySettings,
                        }),
                    },
                    {
                        path: 'ai-model',
                        handle: crumbs({ titleKey: 'menu.settings.aiModel' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/ai-model-settings')).AiModelSettings,
                        }),
                    },
                    {
                        path: 'approval-model',
                        handle: crumbs({ titleKey: 'pages.approvalModel.title' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/approval-model-settings')).ApprovalModelSettings,
                        }),
                    },
                    {
                        path: 'ai-policy',
                        handle: crumbs({ titleKey: 'menu.settings.aiPolicy' }),
                        lazy: async () => ({
                            Component: (await import('@/features/settings/ai-policy-settings')).AiPolicySettings,
                        }),
                    },
                    {
                        path: 'web-search',
                        handle: crumbs({ titleKey: 'pages.webSearch.title' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/web-search-settings')).WebSearchSettings }),
                    },
                    {
                        path: 'issue-connections',
                        handle: crumbs({ titleKey: 'pages.issueConnections.title' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/issue-connections-settings')).IssueConnectionsSettings }),
                    },
                    {
                        path: 'agent-skills',
                        handle: crumbs({ titleKey: 'pages.agentSkills.platform.title' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/agent-skills-settings')).PlatformAgentSkills }),
                    },
                    {
                        path: 'schedule-budget',
                        handle: crumbs({ titleKey: 'schedules.policy.title' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/schedule-budget-settings')).default }),
                    },
                    {
                        path: 'subagent-policy',
                        handle: crumbs({ titleKey: 'pages.aiAgent.subagentPolicyTitle' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/subagent-policy-settings')).default }),
                    },
                    {
                        path: 'automation-policy',
                        handle: crumbs({ titleKey: 'pages.aiAgent.automationPolicyTitle' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/automation-policy-settings')).default }),
                    },
                    {
                        path: 'web-research-policy',
                        handle: crumbs({ titleKey: 'pages.aiAgent.webResearchPolicyTitle' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/web-research-policy-settings')).default }),
                    },
                    {
                        path: 'goal-budget',
                        handle: crumbs({ titleKey: 'pages.aiAgent.goalBudgetPolicyTitle' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/goal-budget-policy-settings')).default }),
                    },
                    {
                        path: 'terminal-completion',
                        handle: crumbs({ titleKey: 'pages.terminalCompletion.title' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/terminal-completion-settings')).TerminalCompletionSettings }),
                    },
                    {
                        path: 'context-management',
                        handle: crumbs({ titleKey: 'pages.contextManagement.title' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/context-management-settings')).ContextManagementSettings }),
                    },
                    {
                        path: 'redaction-rules',
                        handle: crumbs({ titleKey: 'pages.redactionRules.title' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/redaction-rules-settings')).RedactionRulesSettings }),
                    },
                    {
                        path: 'ai-agent-data',
                        handle: crumbs({ titleKey: 'pages.aiAgentDataPolicy.title' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/agent-data-policy-settings')).default }),
                    },
                    {
                        path: 'model-metrics-settings',
                        handle: crumbs({ titleKey: 'modelMetrics.settingsTitle' }),
                        lazy: async () => ({ Component: (await import('@/features/settings/model-metrics-settings')).default }),
                    },
                ]
            },
            {
                path: 'model-metrics',
                handle: crumbs(USAGE_CRUMB, { titleKey: 'modelMetrics.title' }),
                lazy: async () => ({ Component: (await import('@/features/model-metrics/page')).default }),
            },
            {
                path: 'usage',
                handle: crumbs(USAGE_CRUMB),
                lazy: async () => ({
                    Component: (await import('@/features/usage/usage-layout')).UsageLayout,
                }),
                children: [
                    {
                        index: true,
                        lazy: async () => ({
                            Component: (await import('@/features/usage/usage-overview')).UsageOverview,
                        }),
                    },
                    {
                        path: 'turn',
                        handle: crumbs({ titleKey: 'menu.usage.turn' }),
                        lazy: async () => ({
                            Component: (await import('@/features/usage/turn-usage')).TurnUsagePage,
                        }),
                    },
                    {
                        path: 'retention',
                        handle: crumbs({ titleKey: 'menu.usage.retention' }),
                        lazy: async () => ({
                            Component: (await import('@/features/usage/usage-retention')).UsageRetentionPage,
                        }),
                    },
                ]
            },
            {
                path: 'user/settings',
                handle: crumbs({ titleKey: 'pages.user.settings.title' }),
                lazy: async () => ({
                    Component: (await import('@/features/settings/user-settings')).UserSettings,
                }),
            },
        ]
    },
]);
