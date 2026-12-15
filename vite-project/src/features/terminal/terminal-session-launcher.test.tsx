import { selectOption } from '@/test-utils/select-option';
import { fireEvent, render, screen } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';

vi.mock('react-i18next', () => ({
    useTranslation: () => ({
        t: (key: string) => key,
    }),
}));

vi.mock('@/features/desk/device-target-context', async (importOriginal) => ({
    ...(await importOriginal<typeof import('@/features/desk/device-target-context')>()),
    useDeviceTarget: () => ({ connectionId: 'connection-1', basePath: '/desk/device/device-1', connection: {
        device_id: 'device-1',
        version_info: null, peer: { remote_desk_type:'server', operation_system:'Mac', display_name:null }, exec_capabilities: { available_exec_shells: [], exec_pty:false, exec_pty_elevation:false, max_ai_command_runtime_ms:null }, ai_agent_settings: null,
    } }),
}));

vi.mock('@/services/hooks/terminalController/useListTerminal', () => ({
    useListTerminal: () => ({
        data: {
            commands: [['pwsh', '-NoLogo'], ['bash']], current: 1,
        },
        isLoading: false,
    }),
}));

vi.mock('./terminal-session', () => ({
    TerminalView: ({ command, operationSystem }: { command: string; operationSystem?: string }) => (
        <div data-testid="terminal-runtime">{command}:{operationSystem}</div>
    ),
}));

import TerminalSessionLauncher from './terminal-session-launcher';

describe('TerminalSessionLauncher', () => {
    it('loads the terminal runtime only after confirming a preselected or changed shell', async () => {
        render(
            <MemoryRouter initialEntries={['/desk/device/device-1/terminal']}>
                <Routes>
                    <Route
                        path="/desk/device/:deviceId/terminal"
                        element={<TerminalSessionLauncher />}
                    />
                </Routes>
            </MemoryRouter>,
        );

        expect(screen.queryByTestId('terminal-runtime')).not.toBeInTheDocument();

        expect(screen.getByRole('combobox')).toHaveTextContent('bash');
        await selectOption(screen.getByRole('combobox'), 'pwsh');

        expect(screen.queryByTestId('terminal-runtime')).not.toBeInTheDocument();
        fireEvent.click(screen.getByRole('button', {name: 'pages.deskTerminal.connect'}));
        expect(await screen.findByTestId('terminal-runtime')).toHaveTextContent(
            'pwsh,-NoLogo:Mac',
        );
    });
});
