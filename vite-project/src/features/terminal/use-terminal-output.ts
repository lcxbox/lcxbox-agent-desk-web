import { useCallback, useRef, useState } from 'react';
import type { ObjectRef } from '@/services/types';

// Keep the latest immutable reference synchronously, without rerendering the
// conversation for each PTY chunk.
export function useTerminalOutput() {
    const [available, setAvailable] = useState(false);
    const latest = useRef<ObjectRef | undefined>(undefined);
    const update = useCallback((ref?: ObjectRef) => {
        latest.current = ref?.object_kind === 'terminal_output' && ref.snapshot_id && ref.token
            ? {
                object_kind: ref.object_kind,
                token: ref.token,
                snapshot_id: ref.snapshot_id,
            }
            : undefined;
        setAvailable(!!latest.current);
    }, []);
    const output = useCallback(() => latest.current, []);
    return { available, update, output };
}
