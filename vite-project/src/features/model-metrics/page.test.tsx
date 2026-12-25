import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen } from '@testing-library/react';
import { startupModeEnum, type CurrentUserDto, type StartupMode } from '@/services/types';
import ModelMetricsPage from './page';

const state = vi.hoisted(() => ({ user: undefined as CurrentUserDto | undefined, mode: undefined as StartupMode | undefined }));
vi.mock('@/services/hooks/userController/useGetCurrentUser', () => ({ useGetCurrentUser: () => ({ data: { data: state.user } }) }));
vi.mock('@/services/hooks/systemController/useQueryServerInfo', () => ({ useQueryServerInfo: () => ({ data: { data: { startup_mode: state.mode } } }) }));
vi.mock('./api', () => ({ createMetricsApi: () => ({}) }));
vi.mock('./local-usage', () => ({ LocalModelUsage: () => null }));
vi.mock('./dashboard', () => ({ MetricsDashboard: ({ allowed, identity, settingsPath }: { allowed: boolean; identity: string; settingsPath: string }) =>
    <div data-testid="metrics-entry" data-allowed={String(allowed)} data-settings-path={settingsPath}>{identity}</div> }));
afterEach(() => { cleanup(); state.user = undefined; state.mode = undefined; });

describe('OSS model metrics entry', () => {
    it('links settings straight to the advanced settings anchor', () => {
        state.user = { name: 'owner', access: 'admin' };
        state.mode = startupModeEnum.default;
        render(<ModelMetricsPage/>);
        expect(screen.getByTestId('metrics-entry')).toHaveAttribute('data-settings-path', '/system/flags#model_metrics.enabled');
    });

    it('keeps access closed until both owner identity and a supported startup mode are resolved', () => {
        const view = render(<ModelMetricsPage/>);
        expect(screen.getByTestId('metrics-entry').getAttribute('data-allowed')).toBe('false');
        state.user = { name: 'owner', access: 'admin' };
        view.rerender(<ModelMetricsPage/>);
        expect(screen.getByTestId('metrics-entry').getAttribute('data-allowed')).toBe('false');
        state.mode = startupModeEnum.signaling;
        view.rerender(<ModelMetricsPage/>);
        expect(screen.getByTestId('metrics-entry').getAttribute('data-allowed')).toBe('true');
    });

    it('closes the page and changes cache identity when the owner becomes target-scoped', () => {
        state.user = { name: 'owner', user_id: 1, access: 'admin' };
        state.mode = startupModeEnum.default;
        const view = render(<ModelMetricsPage/>);
        const original = screen.getByTestId('metrics-entry').textContent;
        state.user = { ...state.user, target_connection_id: 'one-device' };
        view.rerender(<ModelMetricsPage/>);
        expect(screen.getByTestId('metrics-entry').getAttribute('data-allowed')).toBe('false');
        expect(screen.getByTestId('metrics-entry').textContent).not.toBe(original);
        state.mode = startupModeEnum['desk-server'];
        state.user = { name: 'owner', access: 'admin' };
        view.rerender(<ModelMetricsPage/>);
        expect(screen.getByTestId('metrics-entry').getAttribute('data-allowed')).toBe('false');
    });
});
