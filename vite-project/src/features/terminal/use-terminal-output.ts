import { useCallback, useRef, useState } from 'react';
import type { ObjectRef } from '@/services/types';

// Keep the latest immutable reference synchronously, without rerendering the
// conversation for each PTY chunk. Read the clock again on submit.
export function useTerminalOutput() {
    const [available, setAvailable] = useState(false);
    const latest = useRef<ObjectRef | undefined>(undefined);
    const timeout = useRef<number | undefined>(undefined);
    const update = useCallback((ref?: ObjectRef) => {
        window.clearTimeout(timeout.current);
        const remaining = ref?.object_kind === 'terminal_output' && ref.snapshot_id && ref.token
            ? Date.parse(ref.expires_at) - Date.now() : 0;
        latest.current = ref && remaining > 0 ? {
            object_kind: ref.object_kind,
            token: ref.token,
            snapshot_id: ref.snapshot_id,
            expires_at: ref.expires_at,
        } : undefined;
        setAvailable(!!latest.current);
        if (latest.current) {
            timeout.current = window.setTimeout(() => {
                latest.current = undefined;
                setAvailable(false);
            }, remaining);
        }
    }, []);
    const output = useCallback(() => {
        const ref = latest.current;
        return ref && Date.parse(ref.expires_at) > Date.now() ? ref : undefined;
    }, []);
    return { available, update, output };
}
