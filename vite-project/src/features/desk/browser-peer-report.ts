import { SIGNALING_API_VERSION } from './constants';
import { CLIENT_OS_WIRE_NAME, getClientBuildInfo } from '@/lib/client-version';

/** Shared by browser desktop, file and terminal handshakes. */
export function appendBrowserPeerReport(url: URL) {
    const build = getClientBuildInfo();
    url.searchParams.set('api_version', String(SIGNALING_API_VERSION));
    url.searchParams.set('build_number', String(build.number));
    url.searchParams.set('commit_hash', build.commit);
    url.searchParams.set('debug_build', String(import.meta.env.DEV));
    url.searchParams.set('operation_system', CLIENT_OS_WIRE_NAME);
    url.searchParams.set('remote_desk_type', 'browser');
}
