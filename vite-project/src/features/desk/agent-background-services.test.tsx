import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { BackgroundServiceDto } from '@/services/types';
import { AgentBackgroundServices, backgroundServicePath } from './agent-background-services';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(module => module.reactI18nextMock()));

const service: BackgroundServiceDto = { taskId: 'exec-1', executionGeneration: 'generation-1', sessionId: 'child-session',
    navigationSessionId: 'main-session', navigationConversationId: 'chat-main', navigationDeviceId: 'device-1',
    workbenchId: null, deviceId: 'device-1', deviceName: 'build box', command: 'npm run dev',
    dispatchedAt: new Date(Date.now() - 65_000).toISOString(), stopRequested: false };
const ok = (data: unknown) => ({ ok: true, json: async () => ({ success: true, code: 0, data }) });
afterEach(() => vi.unstubAllGlobals());

describe('running background services', () => {
    it('opens the main conversation, a personal conversation or the workbench', () => {
        expect(backgroundServicePath(service)).toBe('/desk/device/device-1/agent?conversation=chat-main');
        expect(backgroundServicePath({ ...service, navigationDeviceId: null })).toBe('/ai-agent/conversation?conversation=chat-main');
        expect(backgroundServicePath({ ...service, workbenchId: 'bench', navigationConversationId: null, navigationDeviceId: null }))
            .toBe('/ai-agent/workbench?workbench=bench');
        expect(backgroundServicePath({ ...service, navigationConversationId: null })).toBeUndefined();
    });

    it('renders nothing without running services', async () => {
        const fetchMock = vi.fn().mockResolvedValue(ok([]));
        vi.stubGlobal('fetch', fetchMock);
        const { container } = render(<MemoryRouter><AgentBackgroundServices /></MemoryRouter>);
        await waitFor(() => expect(fetchMock).toHaveBeenCalledWith('/api/my/ai-agent-session/background-services', expect.anything()));
        expect(container).toBeEmptyDOMElement();
    });

    it('lists a service with its run time and stops it through its executing conversation', async () => {
        const offline = { ...service, taskId: 'exec-2', executionGeneration: 'generation-2', deviceName: null,
            deviceId: 'device-2', command: 'python3 server.py', workbenchId: 'bench' };
        const fetchMock = vi.fn(async (url: string) => url.endsWith('/command/cancel') ? ok(true) : ok([service, offline]));
        vi.stubGlobal('fetch', fetchMock);
        render(<MemoryRouter><AgentBackgroundServices /></MemoryRouter>);
        expect(await screen.findByText('npm run dev')).toBeInTheDocument();
        expect(screen.getByText(/build box · Running for 1:0\d/)).toBeInTheDocument();
        // Without a connected name the device id identifies it.
        expect(screen.getByText(/device-2 · Running for/)).toBeInTheDocument();
        const links = screen.getAllByRole('link', { name: 'Open conversation' });
        expect(links.map(link => link.getAttribute('href'))).toEqual([
            '/desk/device/device-1/agent?conversation=chat-main', '/ai-agent/workbench?workbench=bench']);

        fetchMock.mockImplementation(async (url: string) => url.endsWith('/command/cancel') ? ok(true) : ok([offline]));
        fireEvent.click(screen.getAllByRole('button', { name: 'Stop' })[0]);
        await waitFor(() => expect(screen.queryByText('npm run dev')).toBeNull());
        const stop = fetchMock.mock.calls.find(([url]) => url.endsWith('/command/cancel'))!;
        expect(JSON.parse((stop[1] as RequestInit).body as string)).toEqual({ connection: '', session: 'child-session',
            exec_request_id: 'exec-1', execution_generation: 'generation-1' });
        expect(screen.getByText('python3 server.py')).toBeInTheDocument();
    });

    it('keeps a service whose stop its offline device has not confirmed, marked as stopping', async () => {
        let stopped = false;
        const fetchMock = vi.fn(async (url: string) => {
            if (url.endsWith('/command/cancel')) { stopped = true; return ok(true); }
            return ok([{ ...service, stopRequested: stopped }]);
        });
        vi.stubGlobal('fetch', fetchMock);
        render(<MemoryRouter><AgentBackgroundServices /></MemoryRouter>);
        fireEvent.click(await screen.findByRole('button', { name: 'Stop' }));
        expect(await screen.findByText('Cancelling')).toBeInTheDocument();
        await waitFor(() => expect(fetchMock.mock.calls.filter(([url]) => url.endsWith('/background-services'))).toHaveLength(2));
        expect(screen.getByText('npm run dev')).toBeInTheDocument();
        expect(screen.getByText('Cancelling')).toBeInTheDocument();
        expect(screen.queryByRole('button', { name: 'Stop' })).toBeNull();
        expect(fetchMock.mock.calls.filter(([url]) => url.endsWith('/command/cancel'))).toHaveLength(1);
    });

    it('keeps the service and reports a refused stop', async () => {
        const fetchMock = vi.fn(async (url: string) => url.endsWith('/command/cancel')
            ? { ok: true, json: async () => ({ success: false, code: 8, data: null }) } : ok([service]));
        vi.stubGlobal('fetch', fetchMock);
        render(<MemoryRouter><AgentBackgroundServices /></MemoryRouter>);
        fireEvent.click(await screen.findByRole('button', { name: 'Stop' }));
        expect(await screen.findByRole('alert')).toHaveTextContent('The stop request did not succeed');
        expect(screen.getByText('npm run dev')).toBeInTheDocument();
    });
});
