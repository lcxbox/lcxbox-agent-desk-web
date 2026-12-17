import { SIGNALING_API_VERSION } from '@/features/desk/constants';

declare global {
    const __LCXBOX_CLIENT_BUILD__: { readonly number: number; readonly commit: string };
}

export const CLIENT_API_VERSION_HEADER = 'X-Lcxbox-Api-Version';
export const CLIENT_BUILD_NUMBER_HEADER = 'X-Lcxbox-Build-Number';
export const CLIENT_OS_HEADER = 'X-Lcxbox-Os';
export const CLIENT_OS_WIRE_NAME = 'Web';

export function getClientBuildInfo(): { readonly number: number; readonly commit: string } {
    return typeof __LCXBOX_CLIENT_BUILD__ === 'undefined'
        ? { number: 0, commit: '' }
        : __LCXBOX_CLIENT_BUILD__;
}

export function getClientVersionHeaders(): Record<string, string> {
    const build = getClientBuildInfo();
    return {
        [CLIENT_API_VERSION_HEADER]: String(SIGNALING_API_VERSION),
        [CLIENT_BUILD_NUMBER_HEADER]: String(build.number),
        [CLIENT_OS_HEADER]: CLIENT_OS_WIRE_NAME,
    };
}

export function withClientVersionHeaders(headers?: HeadersInit): Headers {
    const merged = new Headers(headers);
    for (const [name, value] of Object.entries(getClientVersionHeaders())) {
        if (!merged.has(name)) {
            merged.set(name, value);
        }
    }
    return merged;
}

export function shouldAttachClientVersionHeaders(
    rawUrl: string | undefined,
    baseUrl?: string,
): boolean {
    if (!rawUrl) return false;
    try {
        const currentOriginUrl =
            typeof window !== 'undefined' && window.location?.href
                ? window.location.href
                : 'http://localhost/';
        const currentOrigin = new URL(currentOriginUrl).origin;
        const base = baseUrl ? new URL(baseUrl, currentOriginUrl) : new URL(currentOriginUrl);
        const resolved = new URL(rawUrl, base);
        return resolved.origin === currentOrigin && resolved.pathname.startsWith('/api/');
    } catch {
        return false;
    }
}

function isSameOriginApiRequest(input: RequestInfo | URL): boolean {
    if (typeof window === 'undefined') return false;
    const raw = typeof input === 'string'
        ? input
        : input instanceof URL
            ? input.toString()
            : input.url;
    return shouldAttachClientVersionHeaders(raw);
}

type WrappedFetch = typeof window.fetch & { __lcxboxVersionWrapped?: boolean };

/**
 * Attach `X-Lcxbox-*` version headers to every same-origin `/api/` `fetch`
 * call, including direct `fetch` calls outside the generated Axios/Kubb client.
 */
export function installClientVersionFetch(): void {
    if (typeof window === 'undefined' || typeof window.fetch !== 'function') return;
    const currentFetch = window.fetch as WrappedFetch;
    if (currentFetch.__lcxboxVersionWrapped) return;

    const wrapped: WrappedFetch = (input: RequestInfo | URL, init?: RequestInit) => {
        if (!isSameOriginApiRequest(input)) {
            return currentFetch(input, init);
        }
        if (input instanceof Request) {
            const headers = withClientVersionHeaders(init?.headers ?? input.headers);
            return currentFetch(new Request(input, { ...init, headers }));
        }
        const headers = withClientVersionHeaders(init?.headers);
        return currentFetch(input, { ...init, headers });
    };
    wrapped.__lcxboxVersionWrapped = true;
    window.fetch = wrapped;
}
