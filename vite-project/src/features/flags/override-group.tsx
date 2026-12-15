import { useSettingsDraft } from './settings-drafts';
import { useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select';
import { DefaultSwitch } from '@/features/settings/default-switch';
import { useConfirm } from '@/components/confirm-dialog';

type Value = boolean | string | number;
export type Setting = { default?: Value | null; override?: Value | null; invalid: boolean };
export type Field = {
    key: string; name?: string; min?: number; max?: number; choices?: readonly string[];
    decimal?: { format: (value: string) => string; parse: (value: string) => string | undefined };
};
type View = Record<string, Setting | null | undefined>;
type Props = {
    scope: string; group: string; fields: Field[];
    load: (signal: AbortSignal) => Promise<View>;
    save: (values: Record<string, Value | null>) => Promise<View>;
    confirm?: boolean;
};
type Draft = Record<string, Value | null>;

export function changedValues(view: View, fields: Field[], draft: Draft) {
    const values: Draft = {};
    const errors = new Set<string>();
    for (const { key, name = key, min, max, decimal, choices } of fields) {
        const setting = view[name];
        if (!setting || !(name in draft)) continue;
        const input = draft[name];
        let next = input;
        if (typeof input === 'string' && !choices) {
            if (decimal) {
                const parsed = decimal.parse(input);
                if (parsed == null) errors.add(name);
                else next = parsed;
            } else {
                const n = Number(input);
                if (!/^\d+$/.test(input) || !Number.isSafeInteger(n) || n < (min ?? 0) || n > (max ?? Number.MAX_SAFE_INTEGER)) errors.add(name);
                next = n;
            }
        }
        if (setting.invalid || next !== (setting.override ?? null)) values[name] = next;
    }
    return { values, errors };
}

export function OverrideGroup({ group, scope, fields, load, save, confirm: needsConfirm }: Props) {
    const { t } = useTranslation();
    const client = useQueryClient();
    const { confirm, dialog } = useConfirm();
    const [draft, setDraft] = useState<Draft>({});
    const [pending, setPending] = useState(false);
    const [status, setStatus] = useState('');
    const queryKey = ['settings-group', scope, group];
    const query = useQuery({ queryKey, queryFn: ({ signal }) => load(signal) });
    const view = query.data ?? {};
    const { values, errors } = changedValues(view, fields, draft);
    const dirty = Object.keys(values).length;
    useSettingsDraft(dirty > 0 || errors.size > 0);
    const update = (name: string, value: Value | null) => {
        setStatus('');
        setDraft(prev => ({ ...prev, [name]: value }));
    };
    const reset = async () => {
        const affected = fields.filter(({ key, name = key }) => view[name] && (view[name]?.override != null || view[name]?.invalid || draft[name] != null));
        if (affected.length === 0 || !await confirm({
            title: t('flags.resetGroup'), description: affected.map(f => f.key).join(', '),
        })) return;
        setDraft(Object.fromEntries(affected.map(({ key, name = key }) => [name, null])));
        setStatus('');
    };
    const submit = async () => {
        if (!dirty || errors.size || pending || query.isError) return;
        const source = client.getQueryCache().find({ queryKey });
        const current = () => !!source && client.getQueryCache().find({ queryKey }) === source;
        if (needsConfirm && !await confirm({
            title: t('flags.confirm'), description: t('flags.hint.' + group), confirmLabel: t('flags.save'),
        })) return;
        setPending(true);
        setStatus('');
        try {
            await client.cancelQueries({ queryKey });
            if (!current()) return;
            const result = await save(values);
            if (!current()) return;
            client.setQueryData(queryKey, result);
            setDraft(prev => Object.fromEntries(Object.entries(prev).filter(([key, value]) => draft[key] !== value)));
            setStatus('flags.saved');
            void client.invalidateQueries({ queryKey: ['settings-catalog'] });
        } catch {
            if (current()) setStatus('flags.saveFailed');
        } finally {
            setPending(false);
        }
    };
    if (query.isPending) return <p>{t('flags.loading')}</p>;
    if (query.isError) return <div role="alert">{t('flags.loadFailed')} <Button variant="outline" onClick={() => void query.refetch()}>{t('flags.retry')}</Button></div>;
    return <div className="space-y-3">
        {dialog}
        <p className="text-sm text-muted-foreground">{t('flags.hint.' + group)}</p>
        <div className="divide-y">{fields.map(({ key, name = key, choices, min, max, decimal }) => {
            const setting = view[name];
            if (!setting) return null;
            const { default: fallback } = setting;
            const label = t('flags.key.' + key);
            const value = name in draft ? draft[name] : setting.override ?? null;
            const format = (v: Value | null | undefined) => v == null ? t('flags.auto') : decimal ? decimal.format(String(v)) : String(v);
            const off = name === 'av1_encoder_target_bps' && (draft.av1_encoder_rtc ?? (('av1_encoder_rtc' in draft ? null : view.av1_encoder_rtc?.override) ?? view.av1_encoder_rtc?.default)) === false;
            return <div data-setting-key={key} key={name} className="flex flex-wrap items-center justify-between gap-3 py-4">
                <div className="min-w-0">
                    <p className="text-sm font-medium">{label}</p>
                    <code className="block break-all text-xs text-muted-foreground">{key}</code>
                    {setting.invalid && <div role="alert" className="text-sm text-destructive">
                        {t('flags.invalid')}
                        <Button size="sm" variant="outline" className="ml-2" disabled={pending || draft[name] === null}
                            onClick={() => update(name, null)}>{t('flags.reset')}</Button>
                    </div>}
                </div>
                {typeof fallback === 'boolean' ?
                    <DefaultSwitch label={label} defaultValue={fallback} value={typeof value === 'boolean' ? value : null} onChange={v => update(name, v)} />
                    : <div className="flex flex-wrap items-center gap-2">
                        <Select value={value == null ? 'default' : choices ? String(value) : 'custom'}
                            onValueChange={v => update(name, v === 'default' ? null : choices ? v : fallback == null ? '' : format(fallback))}>
                            <SelectTrigger aria-label={label} className="w-auto min-w-36"><SelectValue /></SelectTrigger>
                            <SelectContent>
                                <SelectItem value="default">{t('flags.default')} ({format(fallback)})</SelectItem>
                                {choices ? choices.map(item => <SelectItem key={item} value={item}>{item}</SelectItem>)
                                    : <SelectItem value="custom" disabled={off}>{t('flags.custom')}</SelectItem>}
                            </SelectContent>
                        </Select>
                        {!choices && value != null && <Input className="w-40" type={decimal ? 'text' : 'number'}
                            aria-label={label} min={min} max={max} step={1} inputMode={decimal ? 'decimal' : 'numeric'}
                            value={name in draft ? String(value) : format(value)} disabled={off} aria-invalid={errors.has(name)}
                            onChange={event => update(name, event.target.value)} />}
                        {errors.has(name) && <span className="text-sm text-destructive">{t('flags.outOfRange', { min: min ?? 0, max: max ?? '…' })}</span>}
                    </div>}
            </div>;
        })}</div>
        <footer className="flex flex-wrap items-center gap-2">
            {!needsConfirm && <Button variant="outline" onClick={() => void reset()} disabled={pending}>{t('flags.resetGroup')}</Button>}
            <div className="grow text-sm" aria-live="polite">
                {status ? t(status) : dirty > 0 && t('flags.changes', { count: dirty })}
            </div>
            <Button variant="ghost" disabled={!Object.keys(draft).length || pending} onClick={() => { setDraft({}); setStatus(''); }}>{t('flags.discard')}</Button>
            <Button disabled={!dirty || errors.size > 0 || pending} onClick={() => void submit()}>{t('flags.save')}</Button>
        </footer>
    </div>;
}
