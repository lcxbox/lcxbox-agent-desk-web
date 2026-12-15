import { useSettingsDraft, useSettingsSaved } from '../flags/settings-drafts';
import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Plus, Trash2 } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { SelectItem } from '@/components/ui/select';
import { SelectField } from '@/components/ui/select-field';
import { errorCodeOf } from '@/lib/desk-error-i18n';
import { deskErrorCodeEnum } from '@/services/types';
import type {
    InvalidRedactionRuleDto,
    RedactionMatchType,
    RedactionRuleDto,
    RedactionRuleErrorReason,
    RedactionRulesDto,
    RedactionRulesUpdateDto,
    UpdateRedactionRulesRequest,
} from '@/services/types';

/** Client-side affordances only; the server validates every rule. */
const MAX_RULES = 64;
const MAX_KIND_CHARS = 32;
const MAX_PATTERN_CHARS = 512;

const REASON_KEYS: Record<RedactionRuleErrorReason, string> = {
    too_many_rules: 'pages.redactionRules.reason.too_many_rules',
    invalid_kind: 'pages.redactionRules.reason.invalid_kind',
    kind_matches_builtin: 'pages.redactionRules.reason.kind_matches_builtin',
    pattern_too_long: 'pages.redactionRules.reason.pattern_too_long',
    invalid_pattern: 'pages.redactionRules.reason.invalid_pattern',
    pattern_too_large: 'pages.redactionRules.reason.pattern_too_large',
    pattern_too_short: 'pages.redactionRules.reason.pattern_too_short',
    invalid_field: 'pages.redactionRules.reason.invalid_field',
    duplicate_field: 'pages.redactionRules.reason.duplicate_field',
    reserved_field: 'pages.redactionRules.reason.reserved_field',
};

/** Host-specific transport: each host passes its own generated client. */
export interface RedactionRulesApi {
    load(): Promise<RedactionRulesDto>;
    save(request: UpdateRedactionRulesRequest): Promise<RedactionRulesDto>;
}

type Row = RedactionRuleDto & { id: number };
type Status = '' | 'loadFailed' | 'saved' | 'saveFailed' | 'conflict';

const sameRules = (rows: Row[], rules: RedactionRuleDto[]) =>
    rows.length === rules.length && rows.every((row, index) =>
        row.kind === rules[index].kind && row.matchType === rules[index].matchType && row.value === rules[index].value);

export function RedactionRulesEditor({ api }: { api: RedactionRulesApi }) {
    const settingsSaved = useSettingsSaved();
    const { t } = useTranslation();
    const [loaded, setLoaded] = useState<RedactionRulesDto | null>(null);
    const [rows, setRows] = useState<Row[]>([]);
    const [busy, setBusy] = useState(false);
    const [status, setStatus] = useState<Status>('');
    const [invalid, setInvalid] = useState<InvalidRedactionRuleDto | null>(null);
    const nextId = useRef(0);
    const apply = useCallback((value: RedactionRulesDto) => {
        setLoaded(value);
        setRows(value.rules.map(rule => ({ ...rule, id: nextId.current++ })));
        setInvalid(null);
    }, []);
    const load = useCallback(async () => {
        setBusy(true); setStatus(''); setInvalid(null);
        try {
            apply(await api.load());
        } catch {
            setLoaded(null); setStatus('loadFailed');
        } finally {
            setBusy(false);
        }
    }, [api, apply]);
    useEffect(() => { void load(); }, [load]);

    const edit = (next: Row[]) => { setRows(next); setInvalid(null); if (status === 'saved' || status === 'saveFailed') setStatus(''); };
    const update = (id: number, patch: Partial<RedactionRuleDto>) => edit(rows.map(row => (row.id === id ? { ...row, ...patch } : row)));
    const add = () => edit([...rows, { id: nextId.current++, kind: '', matchType: 'pattern', value: '' }]);
    const remove = (id: number) => edit(rows.filter(row => row.id !== id));

    const save = async () => {
        if (!loaded) return;
        setBusy(true); setStatus(''); setInvalid(null);
        try {
            const saved = await api.save({
                expectedRevision: loaded.revision,
                rules: rows.map(({ kind, matchType, value }) => ({ kind, matchType, value })),
            });
            apply(saved); settingsSaved?.();
            setStatus('saved');
        } catch (error) {
            if (errorCodeOf(error) === deskErrorCodeEnum.REVISION_CONFLICT) { setStatus('conflict'); return; }
            const refused = ((error as { data?: RedactionRulesUpdateDto | null }).data)?.invalidRule;
            if (refused) setInvalid(refused); else setStatus('saveFailed');
        } finally {
            setBusy(false);
        }
    };

    const invalidIndex = invalid?.ruleIndex ?? null;
    const rowError = invalidIndex !== null && invalidIndex < rows.length ? invalidIndex : null;
    const setError = invalid && rowError === null ? invalid.reason : null;
    const dirty = loaded !== null && !sameRules(rows, loaded.rules);
    useSettingsDraft(dirty);
    const reason = (value: RedactionRuleErrorReason) => t(REASON_KEYS[value]);

    return <div className="p-4 max-w-4xl space-y-4">
        <Card data-setting-key="redaction.rules">
            <CardHeader>
                <CardTitle>{t('pages.redactionRules.title')}</CardTitle>
                <CardDescription>{t('pages.redactionRules.description')}</CardDescription>
            </CardHeader>
            <CardContent className="space-y-4">
                {status === 'loadFailed' && <div className="flex flex-wrap items-center gap-2">
                    <p role="alert" className="text-sm text-destructive">{t('pages.redactionRules.loadFailed')}</p>
                    <Button variant="outline" size="sm" disabled={busy} onClick={() => void load()}>{t('pages.redactionRules.reload')}</Button>
                </div>}
                {loaded && <>
                    {setError && <p role="alert" className="text-sm text-destructive">{reason(setError)}</p>}
                    {rows.length === 0
                        ? <p className="text-sm text-muted-foreground">{t('pages.redactionRules.empty')}</p>
                        : <ul className="space-y-2">
                            {rows.map((row, index) => <li key={row.id} className="space-y-1" data-testid="redaction-rule">
                                <div className="grid items-center gap-2 sm:grid-cols-[minmax(0,1fr)_10rem_minmax(0,2fr)_auto]">
                                    <Input value={row.kind} maxLength={MAX_KIND_CHARS} disabled={busy} aria-invalid={rowError === index || undefined}
                                        placeholder={t('pages.redactionRules.kind')} aria-label={t('pages.redactionRules.kind')}
                                        onChange={event => update(row.id, { kind: event.target.value })} />
                                    <SelectField value={row.matchType} disabled={busy} aria-label={t('pages.redactionRules.matchType')}
                                        onValueChange={value => update(row.id, { matchType: value as RedactionMatchType })}>
                                        <SelectItem value="pattern">{t('pages.redactionRules.matchPattern')}</SelectItem>
                                        <SelectItem value="field">{t('pages.redactionRules.matchField')}</SelectItem>
                                    </SelectField>
                                    <Input value={row.value} className="font-mono" disabled={busy} aria-invalid={rowError === index || undefined}
                                        maxLength={row.matchType === 'pattern' ? MAX_PATTERN_CHARS : undefined}
                                        placeholder={t(row.matchType === 'pattern' ? 'pages.redactionRules.patternPlaceholder' : 'pages.redactionRules.fieldPlaceholder')}
                                        aria-label={t('pages.redactionRules.value')}
                                        onChange={event => update(row.id, { value: event.target.value })} />
                                    <Button variant="ghost" size="icon" disabled={busy} aria-label={t('pages.redactionRules.delete')} onClick={() => remove(row.id)}>
                                        <Trash2 className="h-4 w-4" />
                                    </Button>
                                </div>
                                {rowError === index && invalid && <p role="alert" className="text-sm text-destructive">{reason(invalid.reason)}</p>}
                            </li>)}
                        </ul>}
                    <div className="flex flex-wrap gap-2">
                        <Button variant="outline" disabled={busy || rows.length >= MAX_RULES} onClick={add}>
                            <Plus className="mr-1 h-4 w-4" />{t('pages.redactionRules.add')}
                        </Button>
                        <Button disabled={busy || !dirty || status === 'conflict'} onClick={() => void save()}>{t('pages.redactionRules.save')}</Button>
                    </div>
                    {status === 'conflict' && <div className="flex flex-wrap items-center gap-2">
                        <p role="alert" className="text-sm text-destructive">{t('pages.redactionRules.conflict')}</p>
                        <Button variant="outline" size="sm" disabled={busy} onClick={() => void load()}>{t('pages.redactionRules.reload')}</Button>
                    </div>}
                    {status === 'saveFailed' && <p role="alert" className="text-sm text-destructive">{t('pages.redactionRules.saveFailed')}</p>}
                    <div role="status" aria-live="polite">
                        {status === 'saved' && <p className="text-sm">{t('pages.redactionRules.saved')}</p>}
                    </div>
                </>}
            </CardContent>
        </Card>
    </div>;
}
