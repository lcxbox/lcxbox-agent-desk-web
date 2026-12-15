import { useEffect, useRef, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Search } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { useLocation } from 'react-router-dom';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Checkbox } from '@/components/ui/checkbox';
import type { CatalogEntry } from '@/services/types';
import { localSettingTitle } from './local-labels';
import { InfoLine, SourceRows, readQueue, type Line } from './flat-source';
import type { FlatSource, Resolver } from './flat-types';
import { controllerSource } from './controller-preferences';

export type Entry = CatalogEntry;
type Props = {
    identity: string; scope: string; user?: number; org?: number;
    resolve: Resolver;
    readOnly?: Resolver;
    labelFor?: (key: string) => string | undefined;
    load: (custom: boolean, signal: AbortSignal) => Promise<{ data?: { entries: Entry[] } | null }>;
};

export default function SettingsExplorer(props: Props) {
    return <ScopedExplorer key={props.identity} {...props} />;
}

const normalize = (s: string) => s.toLocaleLowerCase().replaceAll('_', ' ');

function ScopedExplorer({ scope, identity, resolve, readOnly, load, labelFor, user, org }: Props) {
    const { t } = useTranslation();
    const { hash } = useLocation();
    const [run] = useState(() => readQueue(4));
    const [search, setSearch] = useState('');
    const [custom, setCustom] = useState(false);
    const [inactive, setInactive] = useState(false);
    useEffect(() => {
        if (!hash) return;
        setSearch('');
        setCustom(false);
    }, [hash]);
    const [selected, setSelected] = useState<Record<string, string>>({});
    const catalog = useQuery({
        queryKey: ['settings-catalog', identity, 'all'],
        queryFn: async ({ signal }) => (await load(false, signal)).data!.entries,
        retry: false,
    });
    const overrides = useQuery({
        queryKey: ['settings-catalog', identity, 'overrides'],
        queryFn: async ({ signal }) => (await load(true, signal)).data!.entries,
        enabled: custom, retry: false,
    });
    const entries = catalog.data ?? [];
    const lookup = (key: string) => {
        const label = localSettingTitle(key, t);
        if (label) return label;
        const platformLabel = labelFor?.(key);
        if (platformLabel) return t(platformLabel, { defaultValue: '' });
        if (key === 'model_metrics.enabled') return t('modelMetrics.enabled');
        if (key === 'agent_data_policy.limits.memory.current_facts') return t('pages.aiAgentDataPolicy.fields.currentFactsLimit');
        if (key.startsWith('agent_data_policy.')) {
            const field = key.slice('agent_data_policy.'.length);
            if (!field.includes('.')) return t('pages.aiAgentDataPolicy.fields.' + field.replace(/_([a-z])/g, (_, letter: string) => letter.toUpperCase()), { defaultValue: '' });
        }
        if (key === 'config.registry_timing') return t('flags.group.registry');
        if (key === 'config.security.allow_device_code_connect') return t('flags.deviceCode');
        if (key.startsWith('preferences.')) return t('flags.' + key.slice('preferences.'.length), { defaultValue: '' });
        if (key.startsWith('model_metrics.')) return t('modelMetrics.setting.' + key.slice(14), { defaultValue: '' });
        if (key.startsWith('desk.')) return t('settings.choice.' + key.slice(5), { defaultValue: '' });
        const name = 'flags.key.' + key;
        const translated = t(name, { defaultValue: '' });
        if (translated && translated !== name) return translated;
        const group = 'flags.group.' + key;
        const title = t(group, { defaultValue: '' });
        return title === group ? '' : title;
    };

    const pending = catalog.isPending || (custom && overrides.isPending);
    const failed = catalog.isError || (custom && overrides.isError);
    const keys = custom ? new Set(overrides.data?.map(e => e.key)) : undefined;
    const words = normalize(search.trim()).split(/\s+/);
    const batches = new Map<string, { source?: FlatSource; lines: Line[] }>();
    const ctx = { scope, identity, user, org, t, selected };
    const anchor = hash.slice(1);
    let permitted = false;
    let count = 0;
    for (const entry of entries) {
        const { key, group, access } = entry;
        const title = lookup(key) || key.split('.').pop()!.replaceAll('_', ' ');
        const text = normalize([key, title, group, lookup(group),
            key === 'config.registry_timing' ? 'heartbeat_interval_secs liveness_window_secs ' + t('flags.heartbeat') + ' ' + t('flags.window') : '',
        ].join(' '));
        const visible = !pending && !failed && (access !== 'inapplicable' || (inactive && !custom))
            && (!keys || keys.has(key)) && words.every(w => text.includes(w));
        if (visible) count++;
        if (visible && key === anchor && access !== 'inapplicable') permitted = true;
        const source = access === 'editable' ? controllerSource(entry, ctx) ?? resolve(entry, ctx)
            : access === 'read_only' ? readOnly?.(entry, ctx) : undefined;
        const id = source?.id ?? 'info:' + key;
        const batch = batches.get(id) ?? { source, lines: [] };
        batch.lines.push({ entry: keys?.has(key) ? { ...entry, origin: 'overridden' } : entry, title, visible });
        batches.set(id, batch);
    }
    const root = useRef<HTMLDivElement>(null);

    useEffect(() => {
        if (!permitted || !root.current) return;
        const line = Array.from(root.current.querySelectorAll<HTMLElement>('[data-setting-key]'))
            .find(el => el.dataset.settingKey === anchor);
        if (!line) return;
        line.scrollIntoView?.({ block: 'center' });
        const focus = () => {
            const input = line.querySelector<HTMLElement>('input:enabled, textarea:enabled, button[role=combobox]:enabled')
                ?? line.querySelector<HTMLElement>('button:enabled:not([aria-label])');
            if (!input) return;
            observer.disconnect();
            if (document.activeElement === document.body || root.current?.contains(document.activeElement) === false)
                input.focus({ preventScroll: true });
        };
        const observer = new MutationObserver(focus);
        observer.observe(line, { childList: true, subtree: true, attributeFilter: ['disabled'] });
        focus();
        return () => observer.disconnect();
    }, [anchor, permitted]);
    return <div ref={root} className="mx-auto w-full max-w-5xl pb-12">
        <header className="mb-3 flex items-baseline justify-between gap-3">
            <h1 className="text-xl font-semibold">{t('flags.title')}</h1>
            <span className="text-sm text-muted-foreground">{t('flags.scope.' + scope)}</span>
        </header>
        <div className="sticky top-0 z-10 flex flex-wrap items-center gap-x-5 gap-y-3 border-b bg-background py-3">
            <div className="relative w-full sm:min-w-48 sm:flex-1">
                <Search className="pointer-events-none absolute top-3 left-3 size-4 text-muted-foreground" />
                <Input className="bg-muted/50 pl-9" type="search" value={search} placeholder={t('flags.search')} aria-label={t('flags.search')}
                    onChange={event => setSearch(event.target.value)} />
            </div>
            <label className="flex cursor-pointer items-center gap-2 text-sm">
                <Checkbox checked={custom} onCheckedChange={v => setCustom(v === true)} />{t('flags.customOnly')}
            </label>
            {entries.some(e => e.access === 'inapplicable') && <label className="flex items-center gap-2 text-sm">
                <Checkbox checked={inactive && !custom} onCheckedChange={v => setInactive(v === true)} disabled={custom} />{t('flags.inactive')}
            </label>}
        </div>
        {failed ? <div role="alert">{t('flags.loadFailed')} <Button variant="outline" onClick={() => void (catalog.isError ? catalog : overrides).refetch()}>{t('flags.retry')}</Button></div>
            : pending ? <p role="status" className="py-6 text-center">{t('flags.loading')}</p> : count === 0 &&
                <p role="status" className="py-6 text-center text-muted-foreground">{t('flags.noResults')}</p>}
        <div className="divide-y">
            {[...batches].sort(([, a], [, b]) => Number(!a.source) - Number(!b.source)).map(([id, { source, lines }]) => source ?
                <SourceRows key={id} {...{ source, lines, identity, run, selected, anchor }}
                    select={(name, value) => setSelected(prev => ({ ...prev, [name]: value }))} />
                : lines[0].visible && <InfoLine key={id} line={lines[0]} />)}
        </div>
    </div>;
}
