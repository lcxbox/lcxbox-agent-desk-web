// @vitest-environment jsdom
import '@testing-library/jest-dom/vitest';
import { cleanup, render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { clearAllGrants, saveSessionGrant } from '@/features/desk/session-grant';
import TerminalSessionLauncher from './terminal-session-launcher';

const listTerminal = vi.fn();
const targetMock = vi.fn();

vi.mock('react-i18next', () => ({
    useTranslation: () => ({ t: (key: string) => key }),
}));

vi.mock('@/services/hooks/terminalController/useListTerminal', () => ({
    useListTerminal: (...args: unknown[]) => listTerminal(...args),
}));

vi.mock('@/features/desk/device-target-context', () => ({
    useDeviceTarget: () => targetMock(),
}));

describe('TerminalSessionLauncher', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        clearAllGrants();
    });

    afterEach(() => {
        cleanup();
    });

    it('forwards grant_session_id without device_id on finite sessions', () => {
        saveSessionGrant('conn-1', {
            principalKey: 'u:1',
            grantSessionId: 'grant-abc',
            accessCeiling: { allow_terminal: true } as never,
            source: 'device-code',
        });
        targetMock.mockReturnValue({
            kind: 'session',
            connectionId: 'conn-1',
            deviceId: undefined,
            connection: undefined,
            basePath: '/desk/session/conn-1',
            exitPath: '/connect',
            path: (page = '') => `/desk/session/conn-1${page ? `/${page}` : ''}`,
        });
        listTerminal.mockReturnValue({
            data: { commands: [['/bin/sh']], current: 0 },
            isLoading: false,
            isError: false,
            error: null,
        });

        render(
            <MemoryRouter>
                <TerminalSessionLauncher />
            </MemoryRouter>,
        );

        expect(listTerminal).toHaveBeenCalledWith('conn-1', {
            device_id: undefined,
            org_id: undefined,
            grant_session_id: 'grant-abc',
        });
        expect(screen.getByRole('button', { name: 'pages.deskTerminal.connect' })).toBeEnabled();
    });

    it('renders an alert when shell discovery fails with no fallback commands', () => {
        targetMock.mockReturnValue({
            kind: 'session',
            connectionId: 'conn-1',
            deviceId: undefined,
            connection: undefined,
            basePath: '/desk/session/conn-1',
            exitPath: '/connect',
            path: (page = '') => `/desk/session/conn-1${page ? `/${page}` : ''}`,
        });
        listTerminal.mockReturnValue({
            data: undefined,
            isLoading: false,
            isError: true,
            error: new Error('Terminal access denied'),
        });

        render(
            <MemoryRouter>
                <TerminalSessionLauncher />
            </MemoryRouter>,
        );

        expect(screen.getByRole('alert')).toHaveTextContent('Terminal access denied');
        expect(screen.getByRole('button', { name: 'pages.deskTerminal.connect' })).toBeDisabled();
    });
});
