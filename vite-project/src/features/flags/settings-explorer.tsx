import { SettingsSaved } from './settings-drafts';
import { localSettingTitle } from './local-labels';
import { Suspense, useCallback, useEffect, useRef, useState, type ComponentType } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ChevronRight, Loader2, Search, SlidersHorizontal } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { useLocation } from 'react-router-dom';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Switch } from '@/components/ui/switch';
import { ShellHeaderProvider } from '@/features/layout/shell-header';

import type { CatalogEntry } from '@/services/types';
import { CustomizedSettings } from './settings-filter';

export type Entry = CatalogEntry;
export type GroupProps = { group: string; keys: string[] };
export type Editors = Record<string, ComponentType<GroupProps>>;
type Props = {
    identity: string; scope: string; editors: Editors;
    labelFor?: (key: string) => string | undefined;
    load: (custom: boolean, signal: AbortSignal) => Promise<{ data?: { entries: Entry[] } | null }>;
};

export function filterGroups(entries: Entry[], search: string, includeInactive: boolean,
    customKeys: Set<string> | undefined, title: (key: string) => string) {
    const groups = new Map<string, Entry[]>();
    const words = search.trim().toLocaleLowerCase().split(/\s+/);
    for (const entry of entries) {
        const inactive = entry.access === 'inapplicable';
        if (inactive && (!includeInactive || customKeys)) continue;
        if (customKeys && !customKeys.has(entry.key)) continue;
        const text = [entry.key, entry.group, title(entry.group), title(entry.key), title(entry.group + '.hint')]
            .join(' ').replaceAll('_', ' ').toLocaleLowerCase();
        if (!words.every(word => text.includes(word.replaceAll('_', ' ')))) continue;
        const list = groups.get(entry.group) ?? [];
        list.push(entry);
        groups.set(entry.group, list);
    }
    return groups;
}

// Some policy editors load their fields asynchronously inside nested disclosures.
function focusField(root: HTMLElement, key: string) {
    const field = key.split('.').pop()!;
    const id = 'ai-data-policy-' + key.replace('agent_data_policy.', '').replaceAll('.', '-');
    const target = Array.from(root.querySelectorAll<HTMLElement>('[data-setting-key], [name], [id]'))
        .find(e => e.dataset.settingKey === key || e.id === id || e.getAttribute('name') === field || e.id === field);
    if (!target) return false;
    target.closest('[data-slot="disclosure"]')?.querySelector<HTMLElement>('button[aria-expanded="false"]')?.click();
    const input = target.querySelector<HTMLElement>('input,button') ?? target;
    input.focus({ preventScroll: true });
    target.scrollIntoView?.({ block: 'center' });
    return true;
}

function Group({ group, entries, visible, Editor, expanded, onToggle, anchor, onLocate, search, customized }: {
    group: string; entries: Entry[]; visible?: Entry[]; Editor: ComponentType<GroupProps>;
    expanded: boolean; onToggle: () => void; anchor: string; onLocate: (key: string) => void; search: boolean; customized: boolean;
}) {
    const { t } = useTranslation();
    const slot = useRef<HTMLDivElement>(null);
    const [visited, setVisited] = useState(false);
    const available = entries.filter(e => e.access !== 'inapplicable');
    const match = visible?.find(e => e.key === anchor && e.access !== 'inapplicable');
    useEffect(() => {
        if (expanded) setVisited(true);
        const root = slot.current;
        if (!root || !expanded || !match) return;
        root.scrollIntoView?.({ block: 'nearest' });
        if (focusField(root, match.key)) return;
        const observer = new MutationObserver(() => {
            if (focusField(root, match.key)) observer.disconnect();
        });
        observer.observe(root, { childList: true, subtree: true });
        return () => observer.disconnect();
    }, [expanded, match]);
    if (!visible && !visited) return null;
    const accessible = visible?.some(e => e.access !== 'inapplicable');
    const overrides = available.filter(e => e.origin === 'overridden').length;
    return <section hidden={!visible} className="min-w-0 overflow-hidden rounded-xl border bg-card">
        <button className="flex w-full min-w-0 items-center gap-3 px-4 py-4 text-left hover:bg-muted/40 disabled:text-muted-foreground"
            type="button" disabled={!accessible} aria-expanded={expanded} onClick={onToggle}>
            <ChevronRight className={'h-4 w-4 shrink-0 transition-transform ' + (expanded ? 'rotate-90' : '')} />
            <span className="min-w-0 grow font-medium">{t('flags.group.' + group)}</span>
            {(entries[0].scope === 'signal' || entries[0].scope === 'local') &&
                <span className="text-xs text-muted-foreground">{t(entries[0].scope === 'signal' ? 'flags.scope.signal' : 'flags.scope.host')}</span>}
            {available.length > 0 && available.every(e => e.access === 'read_only') &&
                <span className="text-xs text-muted-foreground">{t('flags.readOnly')}</span>}
            {overrides > 0 && <span className="text-xs font-medium text-primary">{t('flags.customCount', { count: overrides })}</span>}
        </button>
        {visible && <div className="flex flex-wrap gap-x-3 gap-y-1 px-4 pb-3 pl-11 text-xs text-muted-foreground">
            {visible.filter(e => search || expanded || e.access === 'inapplicable' || e.origin === 'invalid').map(e =>
                e.access === 'inapplicable'
                    ? <span key={e.key} className="break-all">{e.key} · {t('flags.availableIn', { roles: e.applicable_roles.join(', ') })}</span>
                    : <button type="button" key={e.key} className="max-w-full break-all text-left hover:text-primary hover:underline" onClick={() => onLocate(e.key)}>
                        {e.key}{e.origin === 'invalid' && <span className="ml-2 text-destructive">{t('flags.invalid')}</span>}
                    </button>)}
            {!search && !expanded && accessible && <span className="truncate font-mono">{visible.filter(e => e.access !== 'inapplicable').map(e => e.key).join(' · ')}</span>}
        </div>}
        <div ref={slot} hidden={!expanded || !accessible} className="min-w-0 border-t p-3 sm:p-5">
            {(expanded || visited) && available.length > 0 && <Suspense fallback={<Loader2 className="animate-spin" />}>
                <ShellHeaderProvider showsPageTitle statusTarget={null}>
                    <CustomizedSettings.Provider value={customized ? visible?.map(e => e.key) : undefined}>
                        <Editor group={group} keys={available.map(e => e.key)} />
                    </CustomizedSettings.Provider>
                </ShellHeaderProvider>
            </Suspense>}
        </div>
    </section>;
}

export default function SettingsExplorer(props: Props) {
    return <ScopedExplorer key={props.identity} {...props} />;
}

function ScopedExplorer({ scope, identity, editors, load, labelFor }: Props) {
    const { t } = useTranslation();
    const { hash } = useLocation();
    const client = useQueryClient();
    const refresh = useCallback(() => {
        void client.invalidateQueries({ queryKey: ['settings-catalog', identity] });
    }, [client, identity]);
    useEffect(() => client.getMutationCache().subscribe(event => {
        if (event.type === 'updated' && event.action.type === 'success') {
            refresh();
        }
    }), [client, refresh]);
    const [search, setSearch] = useState('');
    const [custom, setCustom] = useState(false);
    const [inactive, setInactive] = useState(false);
    const [anchor, setAnchor] = useState('');
    const [open, setOpen] = useState<Set<string>>(new Set());
    const catalog = useQuery({
        queryKey: ['settings-catalog', identity, 'all'],
        queryFn: async ({ signal }) => (await load(false, signal)).data!.entries,
    });
    const overrides = useQuery({
        queryKey: ['settings-catalog', identity, 'overrides'],
        queryFn: async ({ signal }) => (await load(true, signal)).data!.entries,
        enabled: custom,
    });
    const entries = catalog.data ?? [];
    const lookup = (key: string) => {
        const label = localSettingTitle(key, t);
        if (label) return label;
        const platformLabel = labelFor?.(key);
        if (platformLabel) return t(platformLabel);
        if (key === 'model_metrics.enabled') return t('modelMetrics.enabled');
        if (key === 'agent_data_policy.limits.memory.current_facts') return t('pages.aiAgentDataPolicy.fields.currentFactsLimit');
        if (key.startsWith('agent_data_policy.')) {
            const field = key.slice('agent_data_policy.'.length);
            if (!field.includes('.')) return t('pages.aiAgentDataPolicy.fields.' + field.replace(/_([a-z])/g, (_, letter: string) => letter.toUpperCase()), { defaultValue: '' });
        }
        if (key === 'config.registry_timing') return ['heartbeat_interval_secs', 'liveness_window_secs', t('flags.heartbeat'), t('flags.window')].join(' ');
        if (key === 'config.security.allow_device_code_connect') return t('flags.deviceCode');
        if (key.startsWith('preferences.')) return t('flags.' + key.slice('preferences.'.length), { defaultValue: '' });
        if (key.endsWith('.hint')) return t('flags.hint.' + key.slice(0, -5), { defaultValue: '' });
        if (key.startsWith('model_metrics.')) return t('modelMetrics.setting.' + key.slice(14), { defaultValue: '' });
        if (key.startsWith('desk.')) return t('settings.choice.' + key.slice(5), { defaultValue: '' });
        return t('flags.group.' + key, { defaultValue: t('flags.key.' + key, { defaultValue: '' }) });
    };
    const displayEntries = custom && overrides.data
        ? entries.map(e => e.origin === 'deferred' && overrides.data.some(o => o.key === e.key)
            ? { ...e, origin: 'overridden' as const } : e)
        : entries;
    const groups = filterGroups(displayEntries, '', true, undefined, lookup);
    const visible = filterGroups(displayEntries, search, inactive, custom ? new Set(overrides.data?.map(e => e.key)) : undefined, lookup);
    const locate = (key: string) => {
        const entry = entries.find(e => e.key === key && e.access !== 'inapplicable');
        if (!entry) return;
        setAnchor(key);
        setOpen(prev => new Set(prev).add(entry.group));
    };
    useEffect(() => {
        if (!catalog.data) return;
        if (hash) locate(hash.slice(1));
        else if (groups.size === 1) setOpen(new Set(groups.keys()));
    }, [hash, catalog.data]);
    const failed = catalog.isError || (custom && overrides.isError);
    const pending = catalog.isPending || (custom && overrides.isPending);
    return <div className="mx-auto w-full max-w-5xl space-y-4 pb-12">
        <header className="flex items-center gap-3">
            <SlidersHorizontal aria-hidden className="h-5 w-5 text-primary" />
            <h1 className="grow text-xl font-semibold">{t('flags.title')}</h1>
            <span className="text-sm text-muted-foreground">{t('flags.scope.' + scope)}</span>
        </header>
        <div className="sticky top-0 z-10 flex flex-wrap items-center gap-4 bg-background py-2">
            <div className="relative min-w-48 flex-1">
                <Search className="pointer-events-none absolute top-2.5 left-3 h-4 w-4 text-muted-foreground" />
                <Input className="pl-9" type="search" value={search} placeholder={t('flags.search')} aria-label={t('flags.search')}
                    onChange={event => setSearch(event.target.value)} />
            </div>
            <label className="flex items-center gap-2 text-sm"><Switch checked={custom} onCheckedChange={setCustom} />{t('flags.customOnly')}</label>
            {entries.some(e => e.access === 'inapplicable') && <label className="flex items-center gap-2 text-sm">
                <Switch checked={inactive} onCheckedChange={setInactive} disabled={custom} />{t('flags.inactive')}</label>}
        </div>
        {failed ? <div role="alert">{t('flags.loadFailed')} <Button variant="outline" onClick={() => void (catalog.isError ? catalog : overrides).refetch()}>{t('flags.retry')}</Button></div>
            : pending ? <Loader2 className="animate-spin" /> : visible.size === 0 && <p className="p-6 text-center text-muted-foreground">{t('flags.noResults')}</p>}
        <SettingsSaved.Provider value={refresh}>
        {[...groups].map(([group, all]) => <Group key={group} group={group} entries={all} visible={failed || pending ? undefined : visible.get(group)}
            Editor={editors[group]} customized={custom} expanded={open.has(group)} anchor={anchor} onLocate={locate} search={!!search.trim() || custom} onToggle={() => {
                setOpen(prev => {
                    const next = new Set(prev);
                    if (next.has(group)) next.delete(group);
                    else next.add(group);
                    return next;
                });
            }} />)}
        </SettingsSaved.Provider>
    </div>;
}
