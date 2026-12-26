import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { createMemoryRouter, RouterProvider, useLocation } from 'react-router-dom';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { useState } from 'react';
import { useSettingsDraft } from '@/features/flags/settings-drafts';
import { startupModeEnum, type CurrentUserDto, type ServerInfo } from '@/services/types';
import { SettingsLayout } from './settings-layout';

vi.mock('react-i18next', () =>
    import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()),
);

const mockState = vi.hoisted(() => ({
    serverInfo: undefined as ServerInfo | undefined,
    user: undefined as CurrentUserDto | undefined,
}));

vi.mock('@/services/hooks/systemController/useQueryServerInfo', () => ({
    useQueryServerInfo: () => ({ data: { data: mockState.serverInfo } }),
}));
vi.mock('@/services/hooks/userController/useGetCurrentUser', () => ({
    useGetCurrentUser: () => ({ data: { data: mockState.user } }),
}));

function DirtyPage({ label }: { label: string }) {
    const [dirty, setDirty] = useState(false);
    useSettingsDraft(dirty);
    return (
        <div>
            <span>{label}</span>
            <button type="button" onClick={() => setDirty(true)}>Make dirty</button>
        </div>
    );
}

function LocationText({ label }: { label: string }) {
    return <div>{label}:{useLocation().pathname}</div>;
}

function renderLayout(initialEntries: string[]) {
    const router = createMemoryRouter(
        [
            { path: '/', element: <LocationText label="home" /> },
            { path: '/desk/session/:connectionId', element: <LocationText label="session" /> },
            {
                path: '/system',
                element: <SettingsLayout />,
                children: [
                    { index: true, element: <div>index</div> },
                    { path: 'settings', element: <DirtyPage label="settings-page" /> },
                    { path: 'log', element: <DirtyPage label="log-page" /> },
                    { path: 'turn', element: <DirtyPage label="turn-page" /> },
                    { path: 'signal-token', element: <DirtyPage label="signal-token-page" /> },
                    { path: 'flags', element: <DirtyPage label="flags-page" /> },
                ],
            },
        ],
        { initialEntries },
    );
    return render(<RouterProvider router={router} />);
}

beforeEach(() => {
    mockState.serverInfo = { startup_mode: startupModeEnum.default, platform: 'windows' } as ServerInfo;
    mockState.user = { name: 'admin', access: 'admin' };
});

describe('SettingsLayout', () => {
    it('renders grouped sidebar navigation with separate signal-token and turn links', () => {
        renderLayout(['/system/settings']);
        const aside = screen.getByRole('complementary');
        expect(within(aside).getByRole('link', { name: 'Setup Wizard' })).toHaveAttribute('href', '/system/setup-wizard');
        expect(within(aside).getByRole('link', { name: 'Signal Access Token' })).toHaveAttribute('href', '/system/signal-token');
        expect(within(aside).getByRole('link', { name: 'Turn Settings' })).toHaveAttribute('href', '/system/turn');
        expect(within(aside).getByRole('link', { name: 'Advanced settings' })).toHaveAttribute('href', '/system/flags');
        expect(within(aside).queryByRole('link', { name: 'Turn Client Settings' })).toBeNull();
    });

    it('redirects device_user to their target session and session-worker to home without looping', async () => {
        mockState.user = { name: 'guest', access: 'device_user', target_connection_id: 'conn-42' };
        const view = renderLayout(['/system/settings']);
        expect(await screen.findByText('session:/desk/session/conn-42')).toBeInTheDocument();
        view.unmount();

        mockState.user = { name: 'admin', access: 'admin' };
        mockState.serverInfo = { startup_mode: startupModeEnum['session-worker'], platform: 'linux' } as ServerInfo;
        renderLayout(['/system/settings']);
        expect(await screen.findByText('home:/')).toBeInTheDocument();
    });

    it('redirects disallowed pages in desk-server mode back to /system/settings', async () => {
        mockState.serverInfo = { startup_mode: startupModeEnum['desk-server'], platform: 'linux' } as ServerInfo;
        renderLayout(['/system/turn']);
        expect(await screen.findByText('settings-page')).toBeInTheDocument();
    });

    it('guards unsaved edits with a single confirmation dialog across settings and flags', async () => {
        renderLayout(['/system/flags']);
        fireEvent.click(screen.getByRole('button', { name: 'Make dirty' }));
        const aside = screen.getByRole('complementary');
        fireEvent.click(within(aside).getByRole('link', { name: 'Log Settings' }));
        expect(await screen.findAllByRole('alertdialog')).toHaveLength(1);
        fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
        await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull());
        expect(screen.getByText('flags-page')).toBeInTheDocument();

        fireEvent.click(within(aside).getByRole('link', { name: 'Log Settings' }));
        fireEvent.click(await screen.findByRole('button', { name: 'Discard' }));
        expect(await screen.findByText('log-page')).toBeInTheDocument();
    });
});
