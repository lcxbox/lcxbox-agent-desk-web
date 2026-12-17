import { afterEach, describe, expect, it, vi } from 'vitest';
import {
    CLIENT_API_VERSION_HEADER,
    CLIENT_BUILD_NUMBER_HEADER,
    CLIENT_OS_HEADER,
    getClientBuildInfo,
    getClientVersionHeaders,
    installClientVersionFetch,
    withClientVersionHeaders,
} from './client-version';

describe('client-version', () => {
    const originalFetch = window.fetch;

    afterEach(() => {
        window.fetch = originalFetch;
    });

    it('exposes main api_version 1, build number, and Web OS header', () => {
        const headers = getClientVersionHeaders();
        expect(headers[CLIENT_API_VERSION_HEADER]).toBe('1');
        expect(headers[CLIENT_BUILD_NUMBER_HEADER]).toBe(String(getClientBuildInfo().number));
        expect(headers[CLIENT_OS_HEADER]).toBe('Web');
    });

    it('merges version headers without clobbering explicit headers', () => {
        const headers = withClientVersionHeaders({ Accept: 'text/event-stream' });
        expect(headers.get('Accept')).toBe('text/event-stream');
        expect(headers.get(CLIENT_API_VERSION_HEADER)).toBe('1');
        expect(headers.get(CLIENT_OS_HEADER)).toBe('Web');
    });

    it('injects X-Lcxbox-* headers for same-origin /api/ fetch calls only', async () => {
        const spy = vi.fn(async () => new Response('ok'));
        window.fetch = spy as typeof window.fetch;

        installClientVersionFetch();
        installClientVersionFetch();

        await window.fetch('/api/my/support/status', { headers: { Accept: 'application/json' } });
        expect(spy).toHaveBeenCalledTimes(1);
        const [, apiInit] = spy.mock.calls[0] as unknown as [string, RequestInit];
        const apiHeaders = new Headers(apiInit.headers);
        expect(apiHeaders.get(CLIENT_API_VERSION_HEADER)).toBe('1');
        expect(apiHeaders.get(CLIENT_BUILD_NUMBER_HEADER)).toBe(String(getClientBuildInfo().number));
        expect(apiHeaders.get(CLIENT_OS_HEADER)).toBe('Web');
        expect(apiHeaders.get('Accept')).toBe('application/json');

        await window.fetch('https://example.com/api/external');
        expect(spy).toHaveBeenCalledTimes(2);
        const [, extInit] = spy.mock.calls[1] as unknown as [string, RequestInit | undefined];
        expect(extInit).toBeUndefined();
    });
});
