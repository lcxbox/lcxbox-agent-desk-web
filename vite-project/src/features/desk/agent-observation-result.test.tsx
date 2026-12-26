import { render, screen, fireEvent } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { AgentObservationResult } from './agent-observation-result';
import zh from '@/locales/zh-CN/pages';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string, options?: Record<string, unknown>) => {
    let text = (zh as Record<string, string>)[key] ?? key;
    for (const [name, value] of Object.entries(options ?? {})) text = text.replace(`{{${name}}}`, String(value));
    return text;
} }) }));

describe('observation summaries', () => {
    it('separates item selection from focus and excludes protected editing details', () => {
        const { container } = render(<AgentObservationResult data={{ ReadContext: { DesktopUiInspect: { nodes: [
            { role: 'listitem', selected: true, focused: false },
            { role: 'text_field', is_protected: false, focused: true, editable: false, text_selection: 'range' },
            { role: 'text_field', is_protected: true, focused: true, editable: true, text_selection: 'caret' },
        ] } } }} />);
        const rows = container.querySelectorAll('li');
        expect(rows[0].textContent).toContain('项目已选中');
        expect(rows[0].textContent).toContain('无焦点');
        expect(rows[1].textContent).toContain('只读');
        expect(rows[1].textContent).toContain('已选中文字');
        expect(rows[2].textContent).not.toMatch(/可编辑|插入点/);
    });
    it('shows semantic scrolling only when advertised by the observed control', () => {
        const { rerender } = render(<AgentObservationResult data={{ ReadContext: { DesktopUiInspect: { nodes: [{ role: 'list', enabled: 'enabled', is_protected: false, name: '列表', supported_actions: ['scroll'] }] } } }} />);
        expect(screen.getByText('支持操作：滚动内容')).toBeTruthy();
        rerender(<AgentObservationResult data={{ ReadContext: { DesktopUiInspect: { nodes: [{ role: 'list', enabled: 'enabled', is_protected: false, name: '列表', supported_actions: [] }] } } }} />);
        expect(screen.queryByText('支持操作：滚动内容')).toBeNull();
    });
    it('only shows actions with an eligible state and adapter even with compact defaults', () => {
        const observation = (kind: string, state: unknown, protectedControl = false) =>
            <AgentObservationResult data={{ ReadContext: { DesktopUiInspect: {
                adapter: { kind },
                nodes: [{ role: 'list', name: '列表', enabled: state, is_protected: protectedControl, supported_actions: ['scroll'] }],
            } } }} />;
        const { rerender } = render(observation('linux_atspi', 'enabled'));
        const action = () => screen.queryByText('支持操作：滚动内容');
        expect(action()).toBeTruthy();
        for (const kind of ['macos_accessibility', 'windows_uia', 'linux_atspi']) {
            rerender(observation(kind, 'unsupported'));
            expect(Boolean(action())).toBe(kind !== 'linux_atspi');
            for (const state of ['disabled', 'unknown', true, null, undefined]) {
                rerender(observation(kind, state));
                expect(action()).toBeNull();
                if (state === 'unknown') expect(screen.getByText('启用状态未知')).toBeTruthy();
            }
            rerender(observation(kind, 'enabled', true));
            expect(action()).toBeNull();
        }
    });
    it('displays numeric and expansion facts only on unprotected controls', () => {
        const node = { name: '数量', role: 'spinner', enabled: 'enabled', expansion: 'collapsed',
            range: { value: 4.5, minimum: 0, maximum: 10 }, supported_actions: ['set_range_value', 'set_expanded'] };
        const view = (protectedControl: boolean) => <AgentObservationResult data={{ ReadContext: { DesktopUiInspect: {
            nodes: [{ ...node, is_protected: protectedControl }],
        } } }} />;
        const { rerender } = render(view(false));
        expect(screen.getByText('数值 4.5（范围 0–10）')).toBeVisible();
        expect(screen.getByText('已收起')).toBeVisible();
        expect(screen.getByText('支持操作：设置数值 / 展开或收起')).toBeVisible();
        rerender(view(true));
        expect(screen.queryByText('已收起')).toBeNull();
        expect(screen.queryByText('数值 4.5（范围 0–10）')).toBeNull();
    });
    it('shows desktop facts with native references confined to collapsed details', () => {
        const { container } = render(<AgentObservationResult data={{ ReadContext: { DesktopSessionInspect: { os: 'macos', active_application_name: 'Calculator', session: { token: 'internal-token' } } } }} />);
        expect(screen.getByText('桌面可访问')).toBeTruthy();
        expect(screen.getByText('macOS')).toBeTruthy();
        expect(screen.getByText('Calculator')).toBeTruthy();
        const details = container.querySelector('[data-slot="disclosure"]')!;
        expect(details.getAttribute('data-state') === 'open').toBe(false);
        expect(details.textContent).toContain('internal-token');
        fireEvent.click(details.querySelector('button[aria-expanded]')!);
        expect(details.getAttribute('data-state') === 'open').toBe(true);
    });
    it('shows native control labels, values and incomplete results without exposing protected values in the summary', () => {
        const { container } = render(<AgentObservationResult data={{ ReadContext: { DesktopUiInspect: { truncated: true, nodes: [
            { role: 'AXButton', name: '计算', enabled: 'enabled', is_protected: false, supported_actions: ['invoke'] },
            { role: 'text_field', name: '结果', value: '42', enabled: 'disabled', is_protected: false },
            { role: 'text_field', name: '密码', value: 'must-not-render', is_protected: true },
        ] } } }} />);
        expect(screen.getByText('按钮')).toBeTruthy();
        expect(screen.getByText('内容：42')).toBeTruthy();
        expect(screen.getByText('支持操作：激活')).toBeTruthy();
        expect(screen.getByText('不可操作')).toBeTruthy();
        expect(screen.getByText('结果达到读取上限，仅展示部分内容。')).toBeTruthy();
        expect(container.querySelector('ul')!.textContent).not.toContain('must-not-render');
    });
    it.each([null, {}, { ReadContext: { DesktopUiInspect: { nodes: [] } } }])('handles empty or unrecognized results', data => {
        const { container } = render(<AgentObservationResult data={data} />);
        expect(container.querySelector('[data-slot="disclosure"]')!.getAttribute('data-state') === 'open').toBe(false);
        expect(container.querySelector('pre')!.textContent).toBe(JSON.stringify(data, null, 2));
    });
});

describe('UI observation branches', () => {
    it('keeps the focused path open on first display and respects collapses until the next observation', () => {
        const view = (observationKey: string) => <AgentObservationResult key={observationKey} data={{ ReadContext: { DesktopUiInspect: {
            application_state: 'foreground',
            nodes: [{ name: '弹层', role: 'AXPopover' }, { name: '表单', parent_index: 0 },
                { name: '日期', parent_index: 1, is_protected: false, enabled: 'enabled', focused: true, value: '10:00' },
                { name: '未加载', collapsed_children: 25, parent_index: 0 }],
        } } }} />;
        const { rerender } = render(view('one'));
        expect(screen.getByText('前台')).toBeVisible();
        expect(screen.getByText('内容：10:00')).toBeVisible();
        expect(screen.queryByRole('button', { name: /未加载/ })).toBeNull();
        expect(screen.getByText('另有 25 个子项已折叠')).toBeVisible();
        fireEvent.click(screen.getByRole('button', { name: '收起 表单' }));
        expect(screen.getByText('包含焦点控件')).toBeVisible();
        rerender(view('one'));
        expect(screen.getByText('内容：10:00')).not.toBeVisible();
        rerender(view('two'));
        expect(screen.getByText('内容：10:00')).toBeVisible();
    });

    it('keeps the exact target as a single non-focused match under its scope', () => {
        const { container } = render(<AgentObservationResult data={{ ReadContext: { DesktopUiInspect: {
            nodes: [{ name: '地点', focused: false, is_protected: false, value: '会议室 A' }],
            context_ancestors: [{ role: 'AXPopover', name: '编辑' }],
            context_edges: [{ child: { node: 0 }, parent: { ancestor: 0 } }],
        } } }} />);
        expect(screen.getByText('已读取 1 个应用或控件')).toBeVisible();
        expect(screen.getByText('无焦点')).toBeVisible();
        expect(screen.getByText('内容：会议室 A')).toBeVisible();
        expect(screen.queryByText('额外附带')).toBeNull();
        expect(container.querySelectorAll('li')).toHaveLength(2);
        expect(screen.getByText('地点').closest('li')?.parentElement?.closest('li')?.textContent).toContain('编辑');
    });

    it('opens every confirmed focused path without linking unrelated matching names', () => {
        render(<AgentObservationResult data={{ ReadContext: { DesktopUiInspect: {
            nodes: [{ name: '甲' }, { name: '乙' }, { name: '编辑', parent_index: 0 },
                { name: '编辑', parent_index: 1 }, { name: '输入一', parent_index: 2, focused: true },
                { name: '输入二', parent_index: 3, focused: true }],
        } } }} />);
        expect(screen.getAllByText('有焦点')).toHaveLength(2);
        expect(screen.getByText('输入一')).toBeVisible();
        expect(screen.getByText('输入二')).toBeVisible();
        fireEvent.click(screen.getByRole('button', { name: '收起 甲' }));
        expect(screen.getByText('输入一')).not.toBeVisible();
        expect(screen.getByText('输入二')).toBeVisible();
    });

    it('separates a supplementary focus from the count even without matches', () => {
        render(<AgentObservationResult data={{ ReadContext: { DesktopUiInspect: {
            nodes: [], focus_node: { name: '标题', focused: true, is_protected: false },
            context_ancestors: [{ role: 'AXPopover' }],
            context_edges: [{ child: 'focus', parent: { ancestor: 0 } }],
        } } }} />);
        expect(screen.getByText('已读取 0 个应用或控件')).toBeVisible();
        expect(screen.getByText('未找到匹配项，以下显示当前焦点。')).toBeVisible();
        expect(screen.getByText('额外附带')).toBeVisible();
        expect(screen.getByText('标题').closest('li')?.parentElement?.closest('li')?.textContent).toContain('弹层');
        expect(screen.getByText('查询范围')).toBeVisible();
        expect(screen.queryByText('敏感内容已隐藏')).toBeNull();
    });

    it('hides zero receipt age for fresh screenshots and omits missing source time', () => {
        const { rerender } = render(<AgentObservationResult data={{ ReadContext: { ScreenCaptureCurrent: {
            frame_observation: { freshness: 'fresh', receipt_age_ms: 0, source_timestamp_ns: null },
        } } }} />);
        expect(screen.getByText('新帧')).toBeVisible();
        expect(screen.queryByText('0 毫秒')).toBeNull();
        expect(screen.queryByText('源端绘制时间')).toBeNull();
        rerender(<AgentObservationResult data={{ ReadContext: { ScreenCaptureCurrent: {
            frame_observation: { freshness: 'latest_observed', receipt_age_ms: 42, source_timestamp_ns: null },
        } } }} />);
        expect(screen.getByText('最近观测帧（不代表当前画面）')).toBeVisible();
        expect(screen.getByText('42 毫秒')).toBeVisible();
        expect(screen.queryByText('源端绘制时间')).toBeNull();
    });
});
