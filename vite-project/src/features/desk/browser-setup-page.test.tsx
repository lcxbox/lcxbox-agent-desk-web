vi.mock('./device-target-context', async (importOriginal) => ({
    ...(await importOriginal<typeof import('./device-target-context')>()),
    useDeviceTarget: () => ({ basePath: '/desk/device/device-a', path: (page: string) => `/desk/device/device-a/${page}` }),
}));
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { afterEach, describe, expect, it, vi } from 'vitest';
import BrowserSetupPage from './browser-setup-page';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));

function renderGuide(returnTo?: string) {
    return render(<MemoryRouter initialEntries={[{ pathname: '/desk/device/device-a/browser-setup', state: { returnTo } }]}>
        <Routes><Route path="/desk/device/:deviceId/browser-setup" element={<BrowserSetupPage />} /></Routes>
    </MemoryRouter>);
}

afterEach(() => {
    vi.restoreAllMocks();
});

describe('browser setup guide navigation', () => {
    it('returns to the original conversation and targets the same device for remote control', () => {
        renderGuide('/desk/device/device-a/agent?conversation=run-1');
        expect(screen.getAllByRole('link', { name: /browserSetup.back/ })[0])
            .toHaveAttribute('href', '/desk/device/device-a/agent?conversation=run-1');
        expect(screen.getByRole('link', { name: /browserTakeoverAction/ }))
            .toHaveAttribute('href', '/desk/device/device-a/control');
        expect(screen.getAllByRole('listitem')).toHaveLength(3);
    });

    it.each(['https://example.com', '/desk/other-device/agent', undefined])(
        'falls back to this AI agent for an invalid or missing origin: %s', (origin) => {
            renderGuide(origin);
            expect(screen.getAllByRole('link', { name: /browserSetup.back/ })[0])
                .toHaveAttribute('href', '/desk/device/device-a/agent');
        },
    );

    it('displays platform extension directories and copies via clipboard API', async () => {
        const writeText = vi.fn().mockResolvedValue(undefined);
        Object.defineProperty(navigator, 'clipboard', {
            configurable: true,
            value: { writeText },
        });
        renderGuide();

        expect(screen.getByText('%LOCALAPPDATA%\\LCXBOX\\AgentDesk\\browser-extension')).toBeInTheDocument();
        expect(screen.getByText('~/Library/Application Support/LCXBOX/AgentDesk/browser-extension')).toBeInTheDocument();
        expect(screen.getByText('~/.local/share/lcxbox-agent-desk/browser-extension')).toBeInTheDocument();
        expect(screen.getAllByRole('listitem')).toHaveLength(3);

        fireEvent.click(screen.getByRole('button', { name: /macOS/ }));
        await waitFor(() => {
            expect(writeText).toHaveBeenCalledWith(
                '~/Library/Application Support/LCXBOX/AgentDesk/browser-extension',
            );
            expect(screen.getByText('pages.aiAgent.browserSetup.copiedPath')).toBeInTheDocument();
        });
    });

    it('falls back to execCommand when Clipboard API is unavailable and reports failures', async () => {
        Object.defineProperty(navigator, 'clipboard', {
            configurable: true,
            value: undefined,
        });
        const execCommand = vi.fn().mockReturnValue(true);
        Object.defineProperty(document, 'execCommand', {
            configurable: true,
            value: execCommand,
        });

        renderGuide();
        fireEvent.click(screen.getByRole('button', { name: /Linux/ }));
        await waitFor(() => {
            expect(execCommand).toHaveBeenCalledWith('copy');
            expect(screen.getByText('pages.aiAgent.browserSetup.copiedPath')).toBeInTheDocument();
        });

        execCommand.mockReturnValue(false);
        fireEvent.click(screen.getByRole('button', { name: /Windows/ }));
        await waitFor(() => {
            expect(screen.getByRole('alert')).toHaveTextContent('pages.aiAgent.browserSetup.copyFailed');
        });
    });
});
