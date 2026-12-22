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
                adapter: { kind }, node_defaults: { enabled: 'enabled', is_protected: false },
                nodes: [{ role: 'list', name: '列表', enabled: state, is_protected: protectedControl || undefined, supported_actions: ['scroll'] }],
            } } }} />;
        const { rerender } = render(observation('linux_atspi', undefined));
        const action = () => screen.queryByText('支持操作：滚动内容');
        expect(action()).toBeTruthy();
        for (const kind of ['macos_accessibility', 'windows_uia', 'linux_atspi']) {
            rerender(observation(kind, 'unsupported'));
            expect(Boolean(action())).toBe(kind !== 'linux_atspi');
            for (const state of ['disabled', 'unknown', true, null]) {
                rerender(observation(kind, state));
                expect(action()).toBeNull();
                if (state === 'unknown') expect(screen.getByText('启用状态未知')).toBeTruthy();
            }
            rerender(observation(kind, 'enabled', true));
            expect(action()).toBeNull();
        }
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
