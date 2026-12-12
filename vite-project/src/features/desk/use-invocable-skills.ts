import { useCallback, useEffect, useRef, useState } from 'react';
import { listMyInvocableSkills } from '@/services/clients';
import type { InvocableSkillDto } from '@/services/types';

const STALE_MS = 60_000;

export function useInvocableSkills(enabled = true) {
    const [skills, setSkills] = useState<InvocableSkillDto[]>([]);
    const loadedAt = useRef(0);
    const inFlight = useRef(false);

    const refresh = useCallback(async () => {
        if (!enabled || inFlight.current) return;
        inFlight.current = true;
        try {
            const response = await listMyInvocableSkills();
            if (response.success && response.data?.skills) {
                setSkills(response.data.skills);
                loadedAt.current = Date.now();
            }
        } catch {
            // Keep previously loaded skills when refresh fails transiently.
        } finally {
            inFlight.current = false;
        }
    }, [enabled]);

    const refreshIfStale = useCallback(() => {
        if (!enabled) return;
        if (loadedAt.current === 0 || Date.now() - loadedAt.current >= STALE_MS) {
            void refresh();
        }
    }, [enabled, refresh]);

    useEffect(() => {
        if (!enabled) return;
        void refresh();
    }, [enabled, refresh]);

    useEffect(() => {
        if (!enabled || typeof window === 'undefined') return;
        const onFocus = () => refreshIfStale();
        window.addEventListener('focus', onFocus);
        return () => window.removeEventListener('focus', onFocus);
    }, [enabled, refreshIfStale]);

    return { skills, refreshIfStale };
}
