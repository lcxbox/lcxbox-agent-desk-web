import { describe, expect, it } from 'vitest';
import { startupModeEnum, type ServerInfo } from '@/services/types';
import { canOpenSetting } from './settings-access';
import { buildSettingsNav } from './settings-nav';

const info = (startup_mode: ServerInfo['startup_mode'], platform = 'linux'): ServerInfo =>
    ({ startup_mode, platform } as ServerInfo);

const pages = (server: ServerInfo) => {
    const nav = buildSettingsNav(server);
    return {
        groups: nav.groups.map(group => ({ id: group.id, pages: group.items.map(item => item.page) })),
        advanced: nav.advancedItem?.page ?? null,
    };
};

describe('buildSettingsNav', () => {
    it('groups default mode on Windows into 4 task groups plus flags (17 total)', () => {
        const result = pages(info(startupModeEnum.default, 'windows'));
        expect(result.groups).toEqual([
            { id: 'general', pages: ['setup-wizard', 'settings', 'log'] },
            { id: 'network', pages: ['desk-connection', 'signal-token', 'turn', 'device-codes'] },
            { id: 'host', pages: ['security', 'ai-policy', 'virtual-display'] },
            { id: 'ai', pages: ['ai-model', 'approval-model', 'web-search', 'speech-gateway', 'issue-connections', 'agent-skills', 'redaction-rules'] },
        ]);
        expect(result.advanced).toBe('flags');
    });

    it('keeps signal-token and turn separate and drops virtual-display off Windows', () => {
        const result = pages(info(startupModeEnum.default, 'linux'));
        const network = result.groups.find(g => g.id === 'network')!;
        expect(network.pages).toContain('signal-token');
        expect(network.pages).toContain('turn');
        expect(result.groups.find(g => g.id === 'host')!.pages).not.toContain('virtual-display');
    });

    it('exposes the exact signaling mode items (14 total)', () => {
        const result = pages(info(startupModeEnum.signaling, 'windows'));
        expect(result.groups).toEqual([
            { id: 'general', pages: ['setup-wizard', 'settings', 'log'] },
            { id: 'network', pages: ['signal-token', 'turn', 'device-codes'] },
            { id: 'host', pages: ['ai-policy'] },
            { id: 'ai', pages: ['ai-model', 'approval-model', 'web-search', 'speech-gateway', 'issue-connections', 'agent-skills', 'redaction-rules'] },
        ]);
        expect(result.advanced).toBe('flags');
    });

    it('hides the AI group on desk-server and keeps host settings (7 non-Windows / 8 Windows)', () => {
        const linux = pages(info(startupModeEnum['desk-server'], 'linux'));
        expect(linux.groups).toEqual([
            { id: 'general', pages: ['setup-wizard', 'settings', 'log'] },
            { id: 'network', pages: ['desk-connection'] },
            { id: 'host', pages: ['security', 'ai-policy'] },
        ]);
        expect(linux.advanced).toBe('flags');

        const windows = pages(info(startupModeEnum['desk-server'], 'windows'));
        expect(windows.groups.find(g => g.id === 'host')!.pages).toEqual(['security', 'ai-policy', 'virtual-display']);
    });

    it('keeps signal-token without turn on service-daemon', () => {
        const network = pages(info(startupModeEnum['service-daemon'], 'windows')).groups.find(g => g.id === 'network')!;
        expect(network.pages).toEqual(['desk-connection', 'signal-token', 'device-codes']);
    });

    it('denies removed sink pages and everything in session-worker mode', () => {
        for (const removed of [
            'turn-client',
            'schedule-budget',
            'subagent-policy',
            'automation-policy',
            'web-research-policy',
            'goal-budget',
            'terminal-completion',
            'context-management',
            'ai-agent-data',
            'model-metrics-settings',
        ]) {
            expect(canOpenSetting(info(startupModeEnum.default, 'windows'), removed)).toBe(false);
        }
        expect(pages(info(startupModeEnum['session-worker'], 'windows'))).toEqual({
            groups: [],
            advanced: null,
        });
    });
});
