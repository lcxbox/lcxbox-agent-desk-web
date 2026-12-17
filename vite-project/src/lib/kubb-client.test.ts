import { describe, expect, it, vi } from 'vitest';
import { axiosInstance } from './kubb-client';
import {
    CLIENT_API_VERSION_HEADER,
    CLIENT_BUILD_NUMBER_HEADER,
    CLIENT_OS_HEADER,
    getClientBuildInfo,
} from './client-version';

describe('web kubb-client version headers', () => {
    it('attaches X-Lcxbox-Api-Version, X-Lcxbox-Build-Number, and X-Lcxbox-Os on requests', async () => {
        const adapter = vi.fn(async (config: any) => ({
            data: { success: true, code: 0, message: '', data: null },
            status: 200,
            statusText: 'OK',
            headers: {},
            config,
        }));

        await axiosInstance.request({ url: '/api/server_info', method: 'GET', adapter });

        expect(adapter).toHaveBeenCalledTimes(1);
        const sentHeaders = adapter.mock.calls[0][0].headers;
        expect(sentHeaders.get(CLIENT_API_VERSION_HEADER)).toBe('1');
        expect(sentHeaders.get(CLIENT_BUILD_NUMBER_HEADER)).toBe(String(getClientBuildInfo().number));
        expect(sentHeaders.get(CLIENT_OS_HEADER)).toBe('Web');
    });

    it('omits X-Lcxbox-* headers for cross-origin or non-/api/ requests', async () => {
        const adapter = vi.fn(async (config: any) => ({
            data: { success: true, code: 0, message: '', data: null },
            status: 200,
            statusText: 'OK',
            headers: {},
            config,
        }));

        await axiosInstance.request({ url: 'https://example.com/api/external', method: 'GET', adapter });
        await axiosInstance.request({ url: '/docs/guide', method: 'GET', adapter });

        expect(adapter).toHaveBeenCalledTimes(2);
        for (const call of adapter.mock.calls) {
            const sentHeaders = call[0].headers;
            expect(sentHeaders.get(CLIENT_API_VERSION_HEADER)).toBeUndefined();
            expect(sentHeaders.get(CLIENT_BUILD_NUMBER_HEADER)).toBeUndefined();
            expect(sentHeaders.get(CLIENT_OS_HEADER)).toBeUndefined();
        }
    });
});
