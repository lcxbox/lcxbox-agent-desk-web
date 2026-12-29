import type { ComponentType } from 'react';
import {
    BookOpen,
    EyeOff,
    FileText,
    Key,
    KeyRound,
    Link2,
    Monitor,
    Search,
    Server,
    Settings,
    Shield,
    ShieldCheck,
    SlidersHorizontal,
    Sparkles,
    Volume2,
} from 'lucide-react';
import { AiAgentIcon } from '@/components/ai-agent-icon';
import type { ServerInfo } from '@/services/types';
import { canOpenSetting } from './settings-access';

export type SettingsNavItem = {
    page: string;
    to: string;
    labelKey: string;
    icon: ComponentType<{ className?: string }>;
};

export type SettingsNavGroup = {
    id: 'general' | 'network' | 'host' | 'ai';
    labelKey: string;
    items: SettingsNavItem[];
};

const GROUPS: SettingsNavGroup[] = [
    {
        id: 'general',
        labelKey: 'pages.settings.category.general',
        items: [
            { page: 'setup-wizard', to: '/system/setup-wizard', labelKey: 'menu.settings.setupWizard', icon: Sparkles },
            { page: 'settings', to: '/system/settings', labelKey: 'menu.settings.system', icon: Settings },
            { page: 'log', to: '/system/log', labelKey: 'menu.settings.log', icon: FileText },
        ],
    },
    {
        id: 'network',
        labelKey: 'pages.settings.category.network',
        items: [
            { page: 'desk-connection', to: '/system/desk-connection', labelKey: 'menu.settings.deskConnection', icon: Link2 },
            { page: 'signal-token', to: '/system/signal-token', labelKey: 'menu.settings.signalToken', icon: KeyRound },
            { page: 'turn', to: '/system/turn', labelKey: 'menu.settings.turn', icon: Server },
            { page: 'device-codes', to: '/system/device-codes', labelKey: 'menu.settings.deviceCode', icon: Key },
        ],
    },
    {
        id: 'host',
        labelKey: 'pages.settings.category.host',
        items: [
            { page: 'security', to: '/system/security', labelKey: 'menu.settings.security', icon: Shield },
            { page: 'ai-policy', to: '/system/ai-policy', labelKey: 'menu.settings.aiPolicy', icon: ShieldCheck },
            { page: 'virtual-display', to: '/system/virtual-display', labelKey: 'menu.settings.virtualDisplay', icon: Monitor },
        ],
    },
    {
        id: 'ai',
        labelKey: 'pages.settings.category.ai',
        items: [
            { page: 'ai-model', to: '/system/ai-model', labelKey: 'menu.settings.aiModel', icon: AiAgentIcon },
            { page: 'approval-model', to: '/system/approval-model', labelKey: 'pages.approvalModel.title', icon: ShieldCheck },
            { page: 'web-search', to: '/system/web-search', labelKey: 'pages.webSearch.title', icon: Search },
            { page: 'speech-gateway', to: '/system/speech-gateway', labelKey: 'pages.speechGateway.title', icon: Volume2 },
            { page: 'issue-connections', to: '/system/issue-connections', labelKey: 'pages.issueConnections.title', icon: Link2 },
            { page: 'agent-skills', to: '/system/agent-skills', labelKey: 'pages.agentSkills.platform.title', icon: BookOpen },
            { page: 'redaction-rules', to: '/system/redaction-rules', labelKey: 'pages.redactionRules.title', icon: EyeOff },
        ],
    },
];

const ADVANCED_ITEM: SettingsNavItem = {
    page: 'flags',
    to: '/system/flags',
    labelKey: 'flags.title',
    icon: SlidersHorizontal,
};

export function buildSettingsNav(info: ServerInfo): {
    groups: SettingsNavGroup[];
    advancedItem: SettingsNavItem | null;
} {
    const groups = GROUPS
        .map(group => ({
            ...group,
            items: group.items.filter(item => canOpenSetting(info, item.page)),
        }))
        .filter(group => group.items.length > 0);
    return {
        groups,
        advancedItem: canOpenSetting(info, ADVANCED_ITEM.page) ? ADVANCED_ITEM : null,
    };
}
