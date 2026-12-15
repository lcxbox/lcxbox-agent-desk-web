import { useEffect, useRef, useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { useConfirm } from '@/components/confirm-dialog';
import { Button } from '@/components/ui/button';
import { useToast } from '@/hooks/use-toast';
import type { CatalogEntry } from '@/services/types';
import { useSettingsDraft } from './settings-drafts';
import { FlatControl, FlatSelect, type RowDraft } from './flat-control';
import { FlatInputError, flatSettingsKey, type Fields, type FlatSource, type FlatField, type Value } from './flat-types';

// Limit distinct group reads during a fast scroll. TanStack Query deduplicates equal keys.
export function readQueue(limit: number) {
    const waiting: (() => void)[] = [];
    let active = 0;
    return async (source: FlatSource, signal: AbortSignal): Promise<Fields> => {
        if (active >= limit) await new Promise<void>(resolve => waiting.push(resolve));
        else active++;
        try {
            signal.throwIfAborted();
            return await source.load(signal);
        } finally {
            const next = waiting.shift();
            if (next) next();
            else active--;
        }
    };
}

export type Line = { entry: CatalogEntry; title: string; visible: boolean };
type Props = {
    source: FlatSource; identity: string; lines: Line[]; anchor: string; run: ReturnType<typeof readQueue>;
    saving?: string; setSaving: (key: string) => void;
    selected: Record<string, string>; select: (group: string, id: string) => void;
};

function LineName({ line, label, hint }: { line: Line; label?: string; hint?: string }) {
    const { t } = useTranslation();
    const custom = line.entry.origin === 'overridden';
    return <div className="min-w-0 flex-1 space-y-1">
        <div className="break-words text-sm font-medium">{label || line.title}</div>
        <code className={'block break-all text-xs ' + (custom ? 'text-primary' : 'text-muted-foreground')}>
            {line.entry.key}{custom && <span className="sr-only"> · {t('flags.valueChanged')}</span>}
        </code>
        {hint && <p className="max-w-prose text-xs text-muted-foreground">{hint}</p>}
    </div>;
}

const lineClass = 'flex min-w-0 flex-col gap-3 py-4 sm:flex-row sm:items-center sm:justify-between sm:gap-6';

export function InfoLine({ line }: { line: Line }) {
    const { t } = useTranslation();
    const { entry } = line;
    const inactive = entry.access === 'inapplicable';
    const hint = entry.group !== 'deployment' || entry.key.startsWith('desk.') ? undefined :
        t(entry.key === 'LADM_*' ? 'flags.deployment.cluster' : 'flags.deployment.local');
    return <div data-setting-key={entry.key} className={lineClass}>
        <LineName line={line} hint={inactive ? undefined : hint} />
        <span className="text-sm text-muted-foreground">{inactive
            ? t('flags.availableIn', { roles: entry.applicable_roles.join(', ') }) : t('flags.readOnly')}</span>
    </div>;
}

export function SourceRows({ source, identity, lines, anchor, run, selected, select, saving, setSaving }: Props) {
    const { t, i18n } = useTranslation();
    const { toast } = useToast();
    const client = useQueryClient();
    const { confirm, dialog } = useConfirm();
    const root = useRef<HTMLDivElement>(null);
    const [seen, setSeen] = useState(false);
    const [manual, setManual] = useState(false);
    const pending = useRef(false);
    const [failure, setFailure] = useState<{ key: string; message: string }>();
    const [drafts, setDrafts] = useState<Record<string, RowDraft>>({});
    const dirty = Object.keys(drafts).length > 0;
    useSettingsDraft(dirty || lines.some(line => line.entry.key === saving));
    const visible = lines.some(line => line.visible);
    const direct = lines.some(line => line.visible && line.entry.key === anchor);
    useEffect(() => {
        if (seen || !visible || !root.current || source.manual) return;
        if (!globalThis.IntersectionObserver || direct) { setSeen(true); return; }
        const observer = new IntersectionObserver(entries => {
            if (entries.some(e => e.isIntersecting)) { setSeen(true); observer.disconnect(); }
        }, { rootMargin: '160px' });
        observer.observe(root.current);
        return () => observer.disconnect();
    }, [visible, direct, seen, source.manual]);
    const queryKey = flatSettingsKey(identity, source.id, i18n.language, lines[0].entry.access);
    const query = useQuery({
        queryKey, queryFn: ({ signal }) => run(source, signal), retry: false,
        enabled: source.manual ? manual : seen || direct, staleTime: Infinity, gcTime: 0,
    });
    const edit = (key: string, draft?: RowDraft) => {
        setFailure(undefined);
        setDrafts(prev => {
            const next = { ...prev };
            if (draft) next[key] = draft;
            else delete next[key];
            return next;
        });
    };
    async function apply(key: string, field: FlatField, value: Value) {
        if (saving || pending.current || !field.save || field.disabled || query.isFetching || query.isError) return false;
        const snapshot = query.data;
        const current = () => !!root.current && client.getQueryData(queryKey) === snapshot;
        const requestConfirm = async (description: string) => current() && await confirm({
            title: t('flags.confirm'), description, confirmLabel: t('flags.save'),
        }) && current();
        const validation = field.validate?.(value);
        if (validation) { setFailure({ key, message: validation }); return false; }
        pending.current = true;
        setSaving(key);
        setFailure(undefined);
        try {
            const warning = typeof field.confirm === 'function' ? field.confirm(value) : field.confirm;
            if (warning && !await requestConfirm(warning)) return false;
            if (!warning && field.kind === 'password' && field.configured &&
                !await requestConfirm(t(value == null ? 'flags.clearSecret' : 'flags.replaceSecret'))) return false;
            if (!current()) return false;
            const result = await field.save(value, requestConfirm);
            if (result === false) return false;
            if (result && typeof result === 'object' && 'success' in result && result.success === false) throw Error();
            if (!current()) return false;
            edit(key);
            // A dedicated form can initialize its draft from a stale response before a background refetch completes.
            client.removeQueries({ type: 'inactive', predicate: q => {
                const route = q.queryKey[0];
                if (typeof route === 'string') return route !== 'settings-catalog' && route !== 'flat-settings'
                    && /settings|policy|provider|quota|preferences/.test(route);
                const url = (route as { url?: string } | undefined)?.url;
                return !!url && /settings|policy|provider|quota|preferences|telemetry|agent-data|ai-gateway/.test(url);
            } });
            for (const related of source.refresh ?? []) {
                void client.invalidateQueries({ queryKey: ['flat-settings', identity, related] });
            }
            void client.invalidateQueries({ queryKey: ['settings-catalog', identity] });
            const refreshed = await query.refetch();
            if (root.current) toast({ title: t(refreshed.isError ? 'flags.refreshFailed' : 'flags.saved') });
            return true;
        } catch (error) {
            if (root.current) setFailure({ key, message: error instanceof FlatInputError ? error.message : t('flags.reloadAfterFailure') });
            return false;
        } finally {
            pending.current = false;
            setSaving('');
        }
    }
    if (!visible && !seen && !manual && !dirty && !saving) return null;
    const busy = !!saving || query.isFetching || query.isError;
    return <div ref={root} className="divide-y" hidden={!visible}>
        {dialog}
        {lines.map(line => {
            const key = line.entry.key;
            const base = query.isError ? undefined : query.data?.[key];
            const objectGroup = base?.objectGroup ?? key;
            const owner = base?.objects?.find(o => o.id === selected[objectGroup]);
            const field = base?.objects ? owner?.field : base;
            const label = field?.label || base?.label || line.title;
            const objectPick = (group: string, options: {id: string; label: string}[], name: string) =>
                <FlatSelect label={name} placeholder={options.length ? name : t('flags.notAvailable')}
                    value={selected[group] ?? null} disabled={busy || dirty}
                    choices={options.map(o => ({ value: o.id, label: o.label }))}
                    onChange={id => select(group, String(id))} />;
            if (!line.visible) return null;
            return <div key={key} data-setting-key={key} className="scroll-mt-24">
                <div className={lineClass}>
                    <LineName line={line} label={label} hint={base?.objects && drafts[key] ? t('flags.editPending') : field?.hint ?? base?.hint} />
                    <div className="flex min-w-0 max-w-full flex-wrap items-center justify-start gap-2 sm:max-w-[58%] sm:justify-end">
                        {source.manual && !manual ? <Button size="sm" variant="outline" onClick={() => setManual(true)}>{t('flags.loadValue')}</Button>
                            : query.isError ? <>
                                {drafts[key] && <Button size="sm" variant="ghost" onClick={() => edit(key)}>{t('flags.discard')}</Button>}
                                <Button variant="outline" size="sm" onClick={() => void query.refetch()}>{t('flags.retry')}</Button>
                            </>
                            : !query.data ? <span className="h-9 w-48 animate-pulse rounded-md bg-muted" aria-label={t('flags.loading')} />
                            : !base ? <span className="text-sm text-muted-foreground">{t('flags.notAvailable')}</span>
                            : <>
                                {base.parent && objectPick(base.parent.group, base.parent.choices, t('flags.chooseParent'))}
                                {base.objects && (!base.parent || selected[base.parent.group]) &&
                                    objectPick(objectGroup, base.objects, t('flags.chooseObject'))}
                                {field && line.entry.access === 'read_only' && <span className="text-xs text-muted-foreground">{t('flags.readOnly')}</span>}
                                {field && <FlatControl key={owner?.id ?? key} field={field} label={label} busy={busy || line.entry.access !== 'editable'}
                                    draft={drafts[key]} edit={draft => edit(key, draft)} apply={value => apply(key, field, value)} />}
                            </>}
                    </div>
                </div>
                {(field?.invalid || line.entry.origin === 'invalid') && <p role="alert" className="pb-2 text-sm text-destructive">{t('flags.invalid')}</p>}
                {failure?.key === key && <div role="alert" className="flex items-center justify-end gap-3 pb-2 text-sm text-destructive">
                    {failure.message}
                    <Button size="sm" variant="outline" onClick={() => { setFailure(undefined); void query.refetch(); }}>{t('flags.retryValue')}</Button>
                </div>}
            </div>;
        })}
    </div>;
}
