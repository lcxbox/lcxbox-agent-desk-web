import { DeskPreferenceStore, userPreferenceStorageKey } from '@/features/desk/desk-preferences';
import type { Resolver } from './flat-types';

export const controllerSource: Resolver = ({ group }, { scope, t, user }) => {
    if (group !== 'controller') return;
    const owner = scope === 'local' ? 'standalone-owner' : 'u:' + user;
    return { id: group, async load() {
        const storage = window.localStorage;
        const key = userPreferenceStorageKey(owner);
        if (!key) throw Error(t('flags.storageFailed'));
        const store = new DeskPreferenceStore(storage);
        const settings = store.loadUser(owner);
        return Object.fromEntries((['adaptiveQualityEnabled', 'adaptiveBitrateEnabled'] as const).map(field =>
            ['preferences.' + field, {
                kind: 'select' as const, value: settings[field], hint: t('flags.browserHint'),
                save: async (value: unknown) => storage.setItem(key, JSON.stringify({ ...store.loadUser(owner), [field]: value })),
            }]));
    }};
};
