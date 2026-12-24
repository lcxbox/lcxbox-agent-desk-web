import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { createInstance } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import en from '@/locales/en-US';
import zh from '@/locales/zh-CN';
import { MemoryRouter } from 'react-router-dom';
import { expect, it, vi } from 'vitest';
import { resolveHost } from './host-flags';
import SettingsExplorer, { type Entry } from './settings-explorer';

const api = vi.hoisted(() => ({ queryHostFlags: vi.fn(), updateHostFlags: vi.fn() }));
vi.mock('@/services/clients', () => api);

it.each(['en-US', 'zh-CN'])('groups, filters and resets UI rechecks in %s, keeping zero distinct from the default', async lng => {
    vi.clearAllMocks();
    const i18n = createInstance();
    await i18n.init({ lng, keySeparator: false, fallbackLng: false, resources: {
        'en-US': { translation: en }, 'zh-CN': { translation: zh },
    } });
    const chinese = lng === 'zh-CN';
    const flags = {
        max_ancestor_depth: { default: 16, override: null, invalid: false },
        max_ancestor_labels: { default: 4, override: null, invalid: false },
        max_context_ancestors: { default: 2, override: null, invalid: false },

        ui_readback_initial_delay_ms: { default: 70, override: null, invalid: false },
        ui_readback_retries: { default: 3, override: null, invalid: false },
        ui_readback_batch_budget_ms: { default: 1000, override: null, invalid: false },
    };
    api.queryHostFlags.mockImplementation(async () => ({ data: flags }));
    api.updateHostFlags.mockImplementation(async patch => {
        for (const key of Object.keys(patch) as (keyof typeof flags)[]) flags[key].override = patch[key];
    });
    const load = async (custom: boolean) => {
        const entries: Entry[] = Object.entries(flags)
            .filter(([, field]) => !custom || field.override != null)
            .map(([key, field]) => ({ key, group: 'computer_use', scope: 'local', applicable_roles: ['default'],
                access: 'editable', origin: field.override == null ? 'default' : 'overridden' }));
        return { data: { entries } };
    };
    render(<MemoryRouter><QueryClientProvider client={new QueryClient()}>
        <I18nextProvider i18n={i18n}>
            <SettingsExplorer identity="local" scope="local" resolve={resolveHost} load={load} />
        </I18nextProvider>
    </QueryClientProvider></MemoryRouter>);
    const delay = await screen.findByRole('spinbutton', { name: chinese ? '首次追加回读间隔（毫秒）' : 'Initial recheck delay (ms)' });
    expect(delay.closest('section')).toHaveAttribute('data-settings-module', 'computer_use');
    expect(delay).toHaveAttribute('placeholder', chinese ? '默认（70）' : 'Default (70)');
    expect(screen.getByText(chinese ? /保存后从下一批生效/ : /Changes apply to the next batch/)).toBeVisible();
    fireEvent.change(delay, { target: { value: '201' } });
    fireEvent.keyDown(delay, { key: 'Enter' });
    expect(screen.getByText(chinese ? '请输入 10 到 200 之间的值' : 'Enter a value between 10 and 200.')).toBeVisible();
    expect(api.updateHostFlags).not.toHaveBeenCalled();
    fireEvent.keyDown(delay, { key: 'Escape' });
    for (const [label, max] of [
        [chinese ? '向上查找的最大层数' : 'Maximum ancestor depth', 32],
        [chinese ? '最多显示的祖先名称数' : 'Maximum ancestor labels', 8],
        [chinese ? '每条路径最多补充的容器数' : 'Maximum extra containers per path', 3],
    ] as const) {
        const field = screen.getByRole('spinbutton', { name: label });
        expect(field.closest('section')).toHaveAttribute('data-settings-module', 'computer_use');
        fireEvent.change(field, { target: { value: String(max + 1) } });
        fireEvent.keyDown(field, { key: 'Enter' });
        expect(screen.getByText(chinese ? `请输入 0 到 ${max} 之间的值` : `Enter a value between 0 and ${max}.`)).toBeVisible();
        fireEvent.keyDown(field, { key: 'Escape' });
    }
    expect(api.updateHostFlags).not.toHaveBeenCalled();
    const search = screen.getByRole('searchbox');
    fireEvent.change(search, { target: { value: chinese ? '桌面与应用操作 最多追加回读次数' : 'computer use maximum rechecks' } });
    const retries = screen.getByRole('spinbutton');
    fireEvent.change(retries, { target: { value: '0' } });
    fireEvent.keyDown(retries, { key: 'Enter' });
    await waitFor(() => expect(api.updateHostFlags).toHaveBeenCalledWith({ ui_readback_retries: 0 }));
    fireEvent.change(search, { target: { value: '' } });
    fireEvent.click(screen.getByRole('checkbox', { name: chinese ? /仅看自定义/ : /Customized only/ }));
    expect(await screen.findByRole('spinbutton')).toHaveValue(0);
    const reset = await screen.findByRole('button', { name: chinese ? '恢复默认' : 'Reset to default' });
    await waitFor(() => expect(reset).toBeEnabled());
    fireEvent.click(reset);
    await waitFor(() => expect(api.updateHostFlags).toHaveBeenLastCalledWith({ ui_readback_retries: null }));
    await waitFor(() => expect(screen.queryByRole('spinbutton')).toBeNull());
    fireEvent.click(screen.getByRole('checkbox', { name: chinese ? /仅看自定义/ : /Customized only/ }));
    const depth = await screen.findByRole('spinbutton', { name: chinese ? '向上查找的最大层数' : 'Maximum ancestor depth' });
    fireEvent.change(depth, { target: { value: '0' } });
    fireEvent.keyDown(depth, { key: 'Enter' });
    await waitFor(() => expect(api.updateHostFlags).toHaveBeenLastCalledWith({ max_ancestor_depth: 0 }));
});

it.each(['en-US', 'zh-CN'])('validates, saves, and resets agent_session_upload_dir as text in %s', async lng => {
    vi.clearAllMocks();
    const i18n = createInstance();
    await i18n.init({ lng, keySeparator: false, fallbackLng: false, resources: {
        'en-US': { translation: en }, 'zh-CN': { translation: zh },
    } });
    const chinese = lng === 'zh-CN';
    const flags: Record<string, { default: string | null; override: string | null; invalid: boolean }> = {
        agent_session_upload_dir: { default: null, override: null, invalid: false },
    };
    api.queryHostFlags.mockImplementation(async () => ({ data: flags }));
    api.updateHostFlags.mockImplementation(async patch => {
        Object.assign(flags.agent_session_upload_dir, { override: patch.agent_session_upload_dir });
    });
    const load = async () => ({
        data: { entries: [{
            key: 'agent_session_upload_dir',
            group: 'ai-policy',
            scope: 'local',
            applicable_roles: ['default'],
            access: 'editable' as const,
            origin: flags.agent_session_upload_dir.override == null ? 'default' as const : 'overridden' as const,
        }] },
    });
    render(<MemoryRouter><QueryClientProvider client={new QueryClient()}>
        <I18nextProvider i18n={i18n}>
            <SettingsExplorer identity="local" scope="local" resolve={resolveHost} load={load} />
        </I18nextProvider>
    </QueryClientProvider></MemoryRouter>);

    const input = await screen.findByRole('textbox', {
        name: chinese ? '智能体会话上传根目录' : 'Agent session upload directory',
    });
    expect(input).toHaveAttribute('placeholder', chinese
        ? '默认（<Downloads>/lcxbox-agent-sessions）'
        : 'Default (<Downloads>/lcxbox-agent-sessions)');

    fireEvent.change(input, { target: { value: 'relative/path' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(screen.getByRole('alert')).toBeVisible();
    expect(api.updateHostFlags).not.toHaveBeenCalled();

    fireEvent.change(input, { target: { value: '/data/agent-uploads' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(api.updateHostFlags).toHaveBeenCalledWith({
        agent_session_upload_dir: '/data/agent-uploads',
    }));

    const reset = await screen.findByRole('button', { name: chinese ? '恢复默认' : 'Reset to default' });
    fireEvent.click(reset);
    await waitFor(() => expect(api.updateHostFlags).toHaveBeenLastCalledWith({
        agent_session_upload_dir: null,
    }));
});
