import { createContext, useContext, useEffect } from 'react';

export const SettingsDrafts = createContext<((delta: number) => void) | undefined>(undefined);

// Reused editors can also be mounted outside the advanced settings page.
export function useSettingsDraft(dirty: boolean) {
    const update = useContext(SettingsDrafts);
    useEffect(() => {
        if (!update || !dirty) return;
        update(1);
        return () => update(-1);
    }, [update, dirty]);
}

// Direct API clients do not publish React Query mutation events.
export const SettingsSaved = createContext<(() => void) | undefined>(undefined);

export function useSettingsSaved() {
    return useContext(SettingsSaved);
}
