import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import type { AxiosResponse } from 'axios';
import { axiosInstance } from '@/lib/kubb-client';
import { deskErrorCodeEnum } from '@/services/types';
import { RemoteSignalingLinkBanner } from './remote-signaling-link-banner';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then((m) => m.reactI18nextMock()));
const h = vi.hoisted(() => ({ toast: vi.fn() }));
vi.mock('@/hooks/use-toast', () => ({ useToast: () => ({ toast: h.toast }) }));

describe('RemoteSignalingLinkBanner', () => {
    let client: QueryClient;
    let requestSpy: ReturnType<typeof vi.spyOn>;

    beforeEach(() => {
        client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
        h.toast.mockClear();
    });

    afterEach(() => {
        client.clear();
        requestSpy?.mockRestore();
    });

    it('renders 126 version-unsupported banner and invokes independent retry endpoint', async () => {
        let blocked = true;
        const calls: string[] = [];
        requestSpy = vi.spyOn(axiosInstance, 'request').mockImplementation(async (config) => {
            calls.push(`${config.method?.toUpperCase()} ${config.url}`);
            if (config.url === '/api/desk/remote-signaling-link/retry') {
                blocked = false;
                return { data: { success: true, data: null } } as AxiosResponse;
            }
            if (config.url === '/api/desk/remote-signaling-link/status') {
                return {
                    data: {
                        success: true,
                        data: blocked
                            ? {
                                blocked: true,
                                error_code: deskErrorCodeEnum.CLIENT_VERSION_UNSUPPORTED,
                                message: 'Client API version 0 is below minimum supported version 1',
                            }
                            : { blocked: false },
                    },
                } as AxiosResponse;
            }
            throw new Error(`Unexpected URL: ${config.url}`);
        });

        render(
            <QueryClientProvider client={client}>
                <RemoteSignalingLinkBanner />
            </QueryClientProvider>,
        );

        await waitFor(() => {
            expect(screen.getByTestId('remote-signaling-link-banner')).toBeInTheDocument();
        });
        expect(screen.getByText('Remote signaling registration rejected')).toBeInTheDocument();
        expect(
            screen.getByText(
                'This host version is no longer supported by the remote signaling server. Upgrade the host and retry.',
            ),
        ).toBeInTheDocument();
        expect(
            screen.getByText('Client API version 0 is below minimum supported version 1'),
        ).toBeInTheDocument();

        fireEvent.click(screen.getByRole('button', { name: 'Retry remote signaling' }));

        await waitFor(() => {
            expect(screen.queryByTestId('remote-signaling-link-banner')).toBeNull();
        });
        expect(calls).toContain('POST /api/desk/remote-signaling-link/retry');
        expect(calls.some((call) => call.includes('/api/desk/manager-link/'))).toBe(false);
        expect(h.toast).toHaveBeenCalledWith({ title: 'Remote signaling re-registration requested' });
    });

    it('renders nothing when remote signaling link is not blocked', async () => {
        requestSpy = vi.spyOn(axiosInstance, 'request').mockResolvedValue({
            data: { success: true, data: { blocked: false } },
        } as AxiosResponse);

        const { container } = render(
            <QueryClientProvider client={client}>
                <RemoteSignalingLinkBanner />
            </QueryClientProvider>,
        );

        await waitFor(() => expect(requestSpy).toHaveBeenCalledTimes(1));
        expect(container).toBeEmptyDOMElement();
    });
});
