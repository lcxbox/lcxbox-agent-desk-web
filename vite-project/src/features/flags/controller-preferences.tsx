import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Switch } from '@/components/ui/switch';
import { DeskPreferenceStore, userPreferenceStorageKey } from '@/features/desk/desk-preferences';

export function ControllerPreferences({ owner }: { owner: string }) {
    const { t } = useTranslation();
    const [storage] = useState(() => {
        try { return window.localStorage; } catch { return null; }
    });
    const [settings, setSettings] = useState(() => new DeskPreferenceStore(storage).loadUser(owner));
    const [failed, setFailed] = useState(false);
    const storageKey = userPreferenceStorageKey(owner);
    if (!storage || !storageKey) return <p>{t('flags.storageFailed')}</p>;
    return <div className="space-y-3">
        <p className="text-sm text-muted-foreground">{t('flags.browserHint')}</p>
        {(['adaptiveQualityEnabled', 'adaptiveBitrateEnabled'] as const).map(field =>
            <label key={field} data-setting-key={'preferences.' + field} className="flex items-center justify-between gap-3">
                {t('flags.' + field)}
                <Switch checked={settings[field]} onCheckedChange={checked => {
                    const next = { ...new DeskPreferenceStore(storage).loadUser(owner), [field]: checked };
                    try {
                        storage.setItem(storageKey, JSON.stringify(next));
                        setSettings(next);
                        setFailed(false);
                    } catch { setFailed(true); }
                }} />
            </label>)}
        {failed && <p role="alert">{t('flags.storageFailed')}</p>}
    </div>;
}
