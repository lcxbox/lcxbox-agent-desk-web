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
import { useControllerPreferences } from './controller-preferences';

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

type Batch = { source?: FlatSource; lines: Line[] };
type Module = { label: string; visible: boolean; batches: Map<string, Batch> };

// The catalog group selects an editor. Namespaces can span several of those groups.
function moduleName({ key, group }: Entry) {
    const path = key.replace(/^config\./, '');
    const name = path.includes('.') || path !== key ? path.split('.')[0] : group;
    // These fields share one provider/model selection and its draft guard.
    if (name === 'model_provider' || name === 'request_options' || key === 'ai.providers'
        || key === 'model_providers' || key === 'ai_platform_access_mode' || key === 'ai_platform_fallback') return 'model';
    return name;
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
    const [saving, setSaving] = useState<Record<string, string>>({});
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
    const controller = useControllerPreferences(identity, scope, user,
        entries.some(e => e.group === 'controller' && e.access === 'editable'));
    const lookup = (key: string) => {
        const label = localSettingTitle(key, t);
        if (label) return label;
        const platformLabel = labelFor?.(key);
        if (platformLabel) return t(platformLabel, { defaultValue: '' });
        if (key === 'model_metrics.enabled') return t('modelMetrics.enabled');
        if (key === 'agent_data_policy.limits.memory.summary_bytes') return t('pages.aiAgentDataPolicy.fields.memorySummaryBytes');
        if (key === 'agent_data_policy.limits.memory.current_summaries') return t('pages.aiAgentDataPolicy.fields.currentSummariesLimit');
        if (key === 'agent_data_policy.limits.memory.current_summary_bytes') return t('pages.aiAgentDataPolicy.fields.currentSummaryBytes');
        if (key === 'agent_data_policy.limits.memory.read_batch') return t('pages.aiAgentDataPolicy.fields.memoryReadBatch');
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
    const modules = new Map<string, Module>();
    const ctx = { scope, identity, user, org, t, selected };
    const anchor = hash.slice(1);
    let permitted = false;
    let count = 0;
    // Preserve catalog order within each access level, keeping editable settings first.
    const names = new Set(entries.map(moduleName));
    const ordered = [...entries].sort((a, b) => Number(a.access !== 'editable') - Number(b.access !== 'editable'));
    for (const entry of ordered) {
        const { key, group, access } = entry;
        const title = lookup(key) || key.split('.').pop()!.replaceAll('_', ' ');
        const name = moduleName(entry);
        let section = modules.get(name);
        if (!section) {
            const label = t('flags.module.' + name, { defaultValue: '' });
            section = {
                label: label && label !== 'flags.module.' + name ? label : lookup(name) || lookup(group),
                visible: false, batches: new Map(),
            };
            modules.set(name, section);
        }
        const topic = names.has(group) ? '' : group + ' ' + lookup(group);
        const text = normalize([key, title, name, section.label, topic,
            key === 'config.registry_timing' ? 'heartbeat_interval_secs liveness_window_secs ' + t('flags.heartbeat') + ' ' + t('flags.window') : '',
        ].join(' '));
        const customized = access === 'editable' && (group === 'controller'
            ? controller.customized.has(key) : keys ? keys.has(key) : entry.origin === 'overridden');
        const visible = !pending && !failed && (custom ? customized : access !== 'inapplicable' || inactive)
            && words.every(w => text.includes(w));
        if (visible) {
            count++;
            section.visible = true;
        }
        if (visible && key === anchor && access !== 'inapplicable') permitted = true;
        const source = access === 'editable' ? group === 'controller' ? controller.source : resolve(entry, ctx)
            : access === 'read_only' ? readOnly?.(entry, ctx) : undefined;
        const id = source?.id ?? 'info:' + key;
        const { batches } = section;
        const batch = batches.get(id) ?? { source, lines: [] };
        batch.lines.push({ entry: customized ? { ...entry, origin: 'overridden' } : entry, title, visible });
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
    return <div ref={root} className="mx-auto w-full max-w-5xl px-6 pt-6 pb-12">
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
        {[...modules].sort(([a], [b]) => Number(a === 'deployment') - Number(b === 'deployment')).map(([name, section]) =>
            <section key={name} hidden={!section.visible} data-settings-module={name}>
                {section.visible && <h2 className="flex flex-wrap items-baseline gap-x-2 border-b pb-2 pt-6 text-base font-semibold">
                    {section.label}{' '}
                    <code className="break-all text-sm font-normal text-muted-foreground">{name}</code>
                </h2>}
                <div className="divide-y">
                    {[...section.batches].map(([id, { source, lines }]) => source ?
                        <SourceRows key={id} {...{ source, lines, identity, run, selected, anchor }}
                            saving={saving[id]} setSaving={key => setSaving(prev => ({ ...prev, [id]: key }))}
                            select={(name, value) => setSelected(prev => ({ ...prev, [name]: value }))} />
                        : lines[0].visible && <InfoLine key={id} line={lines[0]} />)}
                </div>
            </section>)}
    </div>;
}
