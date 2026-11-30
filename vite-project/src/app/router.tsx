import { createBrowserRouter, Navigate } from 'react-router-dom';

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
                lazy: async () => ({ Component: (await import('@/features/schedules/oss-page')).default }),
            },
            {
                path: 'ai-agent',
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-overview')).AiAgentOverview }),
            },
            {
                path: 'ai-agent/conversations',
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-conversations')).default }),
            },
            {
                path: 'ai-agent/workbench',
                lazy: async () => ({ Component: (await import('@/features/desk/agent-workbench')).default }),
            },
            {
                path: 'ai-agent/attention',
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-attention-page')).default }),
            },
            {
                path: 'ai-agent/conversation',
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-page')).PersonalAiAgentPage }),
            },
            {
                        path: 'ai-agent/processing',
                        lazy: async () => ({ Component: (await import('@/features/desk/agent-processing')).default }),
                    },
                    {
                        path: 'ai-agent/history',
                        lazy: async () => ({ Component: (await import('@/features/desk/agent-history-search')).default }),
                    },
                    {
                path: 'ai-agent/memories',
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-memories')).default }),
            },
            {
                path: 'ai-agent/personalization',
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-personalization')).default }),
            },
            {
                path: 'ai-agent/skills',
                lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-skills')).default }),
            },
            {
                path: 'desk/list',
                lazy: async () => ({
                    Component: (await import('@/features/desk/desk-list')).default,
                }),
            },
            { path: 'desk/device/:deviceId', lazy: async () => ({ Component: (await import('@/features/desk/device-target')).default }),
                children: [
                    { index: true, lazy: async () => ({ Component: (await import('@/features/desk/desk-dashboard')).default }) },
                    { path: 'control', lazy: async () => ({ Component: (await import('@/features/desk/desk-session')).default }) },
                    { path: 'files', lazy: async () => ({ Component: (await import('@/features/file-manager/file-list')).default }) },
                    { path: 'terminal', lazy: async () => ({ Component: (await import('@/features/terminal/terminal-session-launcher')).default }) },
                    { path: 'browser-setup', lazy: async () => ({ Component: (await import('@/features/desk/browser-setup-page')).default }) },
                    { path: 'agent', lazy: async () => ({ Component: (await import('@/features/desk/ai-agent-page')).default }) },
                ],
            },
            {
                path: 'support',
                lazy: async () => ({
                    Component: (await import('@/features/support/support-page')).SupportPage,
                }),
            },
            {
                path: 'system',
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
                        path: 'settings',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/system-settings')).SystemSettings,
                        }),
                    },
                    {
                        path: 'turn',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/turn-settings')).TurnSettings,
                        }),
                    },
                    {
                        path: 'turn-client',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/turn-client-settings')).TurnClientSettingsPage,
                        }),
                    },
                    {
                        path: 'desk-connection',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/desk-connection-settings')).DeskConnectionSettings,
                        }),
                    },
                    {
                        path: 'signal-token',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/signal-token-settings')).SignalTokenSettings,
                        }),
                    },
                    {
                        path: 'log',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/log-settings')).LogSettings,
                        }),
                    },
                    {
                        path: 'security',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/security-settings')).SecuritySettings,
                        }),
                    },
                    {
                        path: 'device-codes',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/device-code-list')).DeviceCodeList,
                        }),
                    },
                    {
                        path: 'virtual-display',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/virtual-display-settings')).VirtualDisplaySettings,
                        }),
                    },
                    {
                        path: 'ai-model',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/ai-model-settings')).AiModelSettings,
                        }),
                    },
                    {
                        path: 'approval-model',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/approval-model-settings')).ApprovalModelSettings,
                        }),
                    },
                    {
                        path: 'ai-policy',
                        lazy: async () => ({
                            Component: (await import('@/features/settings/ai-policy-settings')).AiPolicySettings,
                        }),
                    },
                    {
                        path: 'web-search',
                        lazy: async () => ({ Component: (await import('@/features/settings/web-search-settings')).WebSearchSettings }),
                    },
                    {
                        path: 'issue-connections',
                        lazy: async () => ({ Component: (await import('@/features/settings/issue-connections-settings')).IssueConnectionsSettings }),
                    },
                    {
                        path: 'agent-skills',
                        lazy: async () => ({ Component: (await import('@/features/settings/agent-skills-settings')).PlatformAgentSkills }),
                    },
                    {
                        path: 'schedule-budget',
                        lazy: async () => ({ Component: (await import('@/features/settings/schedule-budget-settings')).default }),
                    },
                    {
                        path: 'subagent-policy',
                        lazy: async () => ({ Component: (await import('@/features/settings/subagent-policy-settings')).default }),
                    },
                    {
                        path: 'automation-policy',
                        lazy: async () => ({ Component: (await import('@/features/settings/automation-policy-settings')).default }),
                    },
                    {
                        path: 'web-research-policy',
                        lazy: async () => ({ Component: (await import('@/features/settings/web-research-policy-settings')).default }),
                    },
                    {
                        path: 'goal-budget',
                        lazy: async () => ({ Component: (await import('@/features/settings/goal-budget-policy-settings')).default }),
                    },
                    {
                        path: 'terminal-completion',
                        lazy: async () => ({ Component: (await import('@/features/settings/terminal-completion-settings')).TerminalCompletionSettings }),
                    },
                    {
                        path: 'context-management',
                        lazy: async () => ({ Component: (await import('@/features/settings/context-management-settings')).ContextManagementSettings }),
                    },
                    {
                        path: 'redaction-rules',
                        lazy: async () => ({ Component: (await import('@/features/settings/redaction-rules-settings')).RedactionRulesSettings }),
                    },
                    {
                        path: 'model-metrics-settings',
                        lazy: async () => ({ Component: (await import('@/features/settings/model-metrics-settings')).default }),
                    },
                ]
            },
            {
                path: 'model-metrics',
                lazy: async () => ({ Component: (await import('@/features/model-metrics/page')).default }),
            },
            {
                path: 'usage',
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
                        lazy: async () => ({
                            Component: (await import('@/features/usage/turn-usage')).TurnUsagePage,
                        }),
                    },
                    {
                        path: 'retention',
                        lazy: async () => ({
                            Component: (await import('@/features/usage/usage-retention')).UsageRetentionPage,
                        }),
                    },
                ]
            },
            {
                path: 'user/settings',
                lazy: async () => ({
                    Component: (await import('@/features/settings/user-settings')).UserSettings,
                }),
            },
        ]
    },
]);
