import { useEffect } from 'react';
import { useQuery } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { DEFAULT_DESK_USER_PREFERENCES, DeskPreferenceStore, userPreferenceStorageKey } from '@/features/desk/desk-preferences';
import { flatSettingsKey, type FlatSource } from './flat-types';

const preferences = ['adaptiveQualityEnabled', 'adaptiveBitrateEnabled'] as const;

// The server authorizes these keys but cannot compare browser-local values.
// Observe the same snapshot as the row controls, even when the filter hides both rows.
export function useControllerPreferences(identity: string, scope: string, user: number | undefined, enabled: boolean) {
    const { t, i18n } = useTranslation();
    const owner = scope === 'local' ? 'standalone-owner' : scope === 'personal' && user != null ? 'u:' + user : null;
    const key = userPreferenceStorageKey(owner);
    const source: FlatSource = { id: 'controller', async load() {
        if (!key) throw Error(t('flags.storageFailed'));
        const storage = window.localStorage;
        const store = new DeskPreferenceStore(storage);
        const settings = store.loadUser(owner);
        return Object.fromEntries(preferences.map(field =>
            ['preferences.' + field, {
                kind: 'select' as const, value: settings[field], hint: t('flags.browserHint'),
                save: async (value: unknown) => storage.setItem(key, JSON.stringify({ ...store.loadUser(owner), [field]: value })),
            }]));
    } };
    const { data, refetch } = useQuery({
        queryKey: flatSettingsKey(identity, source.id, i18n.language, 'editable'),
        queryFn: ({ signal }) => source.load(signal), enabled: enabled && !!key,
        staleTime: Infinity, gcTime: 0, retry: false,
    });
    useEffect(() => {
        if (!enabled || !key) return;
        const update = (event: StorageEvent) => {
            if (event.key === key || event.key === null) void refetch();
        };
        window.addEventListener('storage', update);
        return () => window.removeEventListener('storage', update);
    }, [enabled, key, refetch]);
    const customized = new Set<string>();
    for (const field of preferences) {
        const name = 'preferences.' + field;
        if (data?.[name] && data[name].value !== DEFAULT_DESK_USER_PREFERENCES[field]) customized.add(name);
    }
    return { source, customized };
}
