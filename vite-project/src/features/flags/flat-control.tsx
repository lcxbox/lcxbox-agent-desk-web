import { useId, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ChevronDown, ChevronUp, Plus, RotateCcw, Trash2, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Textarea } from '@/components/ui/textarea';
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select';
import type { Choice, Column, FlatField, Item, Scalar, Value } from './flat-types';

type PickProps = {
    label: string; value: Scalar; choices?: Choice[]; disabled?: boolean; placeholder?: string;
    onChange: (value: Scalar) => void;
};

// Radix reserves the empty string. Indexes also distinguish 0, false, null and "".
export function FlatSelect({ label, value, choices, disabled, placeholder, onChange }: PickProps) {
    const { t } = useTranslation();
    const options = choices ?? [
        { value: true, label: t('settings.choice.on') },
        { value: false, label: t('settings.choice.off') },
    ];
    const selected = options.findIndex(item => item.value === value);
    return <Select value={selected < 0 ? '' : String(selected)} disabled={disabled || !options.length}
        onValueChange={id => { if (id !== '' && options[Number(id)]) onChange(options[Number(id)].value); }}>
        <SelectTrigger className="h-9 w-48 max-w-full gap-2 text-left" aria-label={label}>
            <SelectValue placeholder={placeholder ?? (value == null ? t('flags.selectValue') : String(value))} />
        </SelectTrigger>
        <SelectContent>{options.map((item, i) =>
            <SelectItem key={i} value={String(i)} disabled={item.disabled}>{item.label}</SelectItem>)}</SelectContent>
    </Select>;
}

function numberValid(value: Scalar, range: Pick<Column, 'min' | 'max' | 'step'>) {
    if (value == null || value === '') return false;
    const n = Number(value);
    const step = range.step ?? 1;
    const units = (n - (range.min ?? 0)) / step;
    return Number.isFinite(n) && Math.abs(n) <= Number.MAX_SAFE_INTEGER &&
        n >= (range.min ?? -Infinity) && n <= (range.max ?? Infinity) &&
        Math.abs(units - Math.round(units)) < 1e-7;
}

type NumberProps = Pick<Column, 'label' | 'min' | 'max' | 'step' | 'required' | 'placeholder'> & {
    value: string;
    disabled?: boolean;
    invalid?: boolean;
    inList?: boolean;
    change: (value: number | '') => void;
};

function NumberInput({ label, min, max, step, required, placeholder, value, disabled, invalid, inList, change }: NumberProps) {
    const { t } = useTranslation();
    const input = useRef<HTMLInputElement>(null);
    const id = useId();
    const adjust = (up: boolean) => {
        const el = input.current!;
        el.focus({ preventScroll: true });
        // Use the browser's numeric stepping rules, including fractional steps and bounds.
        const before = el.value;
        if (up) el.stepUp();
        else el.stepDown();
        if (el.value !== before) change(el.valueAsNumber);
    };
    return <div className={inList ? 'grid min-w-0 flex-[1_1_12rem] gap-1 text-xs text-muted-foreground' : 'w-48 max-w-full'}>
        {inList && <label htmlFor={id}>{label}</label>}
        <div className="relative">
            <Input ref={input} id={id} type="number" aria-label={label} aria-invalid={invalid}
                className="pr-9 text-foreground [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none"
                min={min} max={max} step={step} required={required} placeholder={placeholder}
                disabled={disabled} value={value}
                onChange={e => change(e.target.value === '' ? '' : e.target.valueAsNumber)} />
            <div className="absolute inset-y-px right-px grid w-7 grid-rows-2 overflow-hidden rounded-r-[calc(var(--radius)-1px)] border-l border-input text-muted-foreground">
                {[true, false].map(up => {
                    const Icon = up ? ChevronUp : ChevronDown;
                    const atLimit = up ? max != null && Number(value) >= max : min != null && Number(value) <= min;
                    return <Button key={up ? 'up' : 'down'} type="button" variant="ghost" size="icon" tabIndex={-1}
                        aria-label={t(up ? 'flags.increase' : 'flags.decrease', { label })}
                        className="h-full w-full rounded-none active:bg-primary/15 active:text-primary [&_svg]:size-3.5"
                        disabled={disabled || (value !== '' && atLimit)} onClick={() => adjust(up)}>
                        <Icon aria-hidden="true" />
                    </Button>;
                })}
            </div>
        </div>
    </div>;
}

function ListInput({ field, items, change, disabled }: {
    field: FlatField; items: Item[]; change: (values: Item[]) => void; disabled: boolean;
}) {
    const { t } = useTranslation();
    return <div className="w-full space-y-3">
        {items.map((item, index) => <fieldset disabled={disabled} key={index}
            className="flex min-w-0 flex-wrap items-end gap-3 border-t border-dashed pt-3">
            <legend className="sr-only">{t('flags.listIndex', { number: index + 1 })}</legend>
            {field.columns?.map(col => {
                const value = item[col.name];
                const update = (next: Scalar) => change(items.map((row, n) => n === index ? { ...row, [col.name]: next } : row));
                const props = {
                    disabled: disabled || col.readOnly, 'aria-label': col.label, value: String(value ?? ''),
                    placeholder: col.placeholder, required: col.required,
                };
                if (col.kind === 'number') return <NumberInput key={col.name} inList {...col}
                    value={props.value} disabled={props.disabled} change={next => update(next === '' ? null : next)} />;
                return <label key={col.name} className="grid min-w-0 flex-[1_1_12rem] gap-1 text-xs text-muted-foreground">
                    {col.label}
                    {col.kind === 'select'
                        ? <FlatSelect {...props} label={col.label} value={value} choices={col.choices} onChange={update} />
                        : col.kind === 'textarea'
                            ? <Textarea {...props} className="text-foreground" onChange={e => update(e.target.value)} />
                            : <Input {...props} className="h-9 text-foreground" type={col.kind}
                                autoComplete={col.kind === 'password' ? 'new-password' : 'off'}
                                onChange={e => update(e.target.value)} />}
                </label>;
            })}
            {!field.fixed && <Button variant="ghost" size="icon" type="button" aria-label={t('flags.removeValue')}
                onClick={() => change(items.filter((_, i) => i !== index))}><Trash2 className="size-4" /></Button>}
        </fieldset>)}
        {!field.fixed && field.newItem && <Button type="button" variant="outline" size="sm" disabled={disabled}
            onClick={() => change([...items, { ...field.newItem }])}><Plus className="size-4" />{t('flags.addValue')}</Button>}
    </div>;
}

export type RowDraft = { scope?: string; original: Value; value: Value };
export function FlatControl({ field, label, busy, draft, edit, apply }: {
    field: FlatField; label: string; busy: boolean;
    draft?: RowDraft; edit: (next?: RowDraft) => void; apply: (value: Value) => Promise<boolean>;
}) {
    const { t } = useTranslation();
    const [expanded, setExpanded] = useState(false);
    const current = field.value;
    const value = draft ? draft.value : current;
    const blocked = busy || !!field.disabled || !field.save;
    const secret = field.kind === 'password';
    const list = field.kind === 'list';
    const changed = (next: Value) => {
        if ((secret && next === '') || (!field.invalid && JSON.stringify(next) === JSON.stringify(current))) edit();
        else edit({ scope: draft ? draft.scope : field.draftScope, original: draft ? draft.original : current, value: next });
    };
    const stale = draft && (draft.scope !== field.draftScope || JSON.stringify(draft.original) !== JSON.stringify(current));
    const resettable = field.defaultLabel != null && (field.invalid || current != null || field.configured);
    const items = Array.isArray(value) ? value : [];
    const invalidItem = list && items.some(item => field.columns?.some(col => {
        const v = item[col.name];
        if (v == null || typeof v === 'string' && !v.trim()) return col.required;
        return col.kind === 'number' && !numberValid(v, col);
    }));
    const invalidNumber = field.kind === 'number' && !numberValid(value as Scalar, field);
    const error = !draft ? undefined : stale ? t('flags.stale')
        : invalidNumber && field.min != null && field.max != null ? t('flags.outOfRange', { min: field.min, max: field.max })
        : invalidNumber || invalidItem || (field.required && typeof value === 'string' && !value.trim())
            ? t('flags.enterValue') : field.validate?.(value);
    const discard = () => { edit(); setExpanded(false); };
    const submit = async (v: Value) => {
        if (!blocked && !stale && await apply(v)) setExpanded(false);
    };
    const buttons = draft && <>
        <Button type="button" size="sm" variant="ghost" aria-label={t('flags.discard')} disabled={busy} onClick={discard}>
            <X className="size-4" />
        </Button>
        <Button type="button" size="sm" disabled={blocked || !!error} onClick={() => void submit(value)}>{t('flags.save')}</Button>
    </>;
    const placeholder = secret ? t(field.configured ? 'flags.configured' : 'flags.none') : field.defaultLabel;
    return <div className={'flex min-w-0 max-w-full flex-wrap items-center justify-start gap-2 sm:justify-end' +
        (expanded || field.kind === 'textarea' ? ' w-full' : '')}
        onKeyDown={e => {
            if (busy) return;
            if (e.key === 'Escape') discard();
            if (e.key === 'Enter' && !e.nativeEvent.isComposing && !list && draft && !error &&
                (e.target instanceof HTMLInputElement || (e.target instanceof HTMLTextAreaElement && (e.ctrlKey || e.metaKey)))) {
                e.preventDefault();
                void submit(value);
            }
        }}>
        {field.kind === 'select' ? <FlatSelect label={label} disabled={blocked} value={current as Scalar}
            choices={[
                ...(field.defaultLabel == null ? [] : [{ value: null, label: field.defaultLabel }]),
                ...(field.choices ?? [
                    { value: true, label: t('settings.choice.on') },
                    { value: false, label: t('settings.choice.off') },
                ]),
            ]} onChange={next => void submit(next)} />
            : <>
                {resettable && !draft && <Button type="button" className="order-last sm:order-none" variant="ghost" size="sm" disabled={blocked}
                    aria-label={t(secret ? 'flags.clearValue' : 'flags.reset')} onClick={() => void submit(null)}>
                    {secret ? t('flags.clearValue') : <><RotateCcw className="size-3.5" />{t('flags.default')}</>}
                </Button>}
                {field.kind === 'number' ? <>
                    {draft && <div className="order-last flex items-center gap-2 sm:order-none">{buttons}</div>}
                    <NumberInput label={label} value={String(value ?? '')} placeholder={placeholder}
                        min={field.min} max={field.max} step={field.step} invalid={!!error} disabled={blocked} change={changed} />
                </> : list ? <>
                    <Button type="button" size="sm" variant="outline" className="h-9 w-48 max-w-full whitespace-normal" disabled={busy} onClick={() => {
                        if (!expanded && !items.length && field.fixed && field.newItem && !blocked) changed([{ ...field.newItem }]);
                        setExpanded(!expanded);
                    }}>{expanded ? t('flags.close') : value == null && field.defaultLabel ? field.defaultLabel :
                        field.fixed && items.length === 1 ? t('flags.editValue') : t('flags.editValue') + ' · ' + t('flags.items', { count: items.length })}</Button>
                    {expanded && <ListInput field={field} items={items} disabled={blocked} change={changed} />}
                </> : field.kind === 'textarea' ?
                    <Textarea className="min-w-48" aria-label={label} disabled={blocked} rows={3} value={String(value ?? '')}
                        placeholder={placeholder} onChange={e => changed(e.target.value)} /> :
                    <Input type={field.kind} className="h-9 w-48 max-w-full" aria-label={label}
                        autoComplete={secret ? 'new-password' : 'off'} placeholder={placeholder}
                        aria-invalid={!!error}
                        disabled={blocked} value={String(value ?? '')}
                        onChange={e => changed(e.target.value)} />}
                {field.kind !== 'number' && buttons}
            </>}
        {error && <div role="alert" className="w-full text-sm text-destructive">{error}</div>}
    </div>;
}
