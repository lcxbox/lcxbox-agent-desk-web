import { agentSourceHref } from '@/components/markdown-source-links';
import { SecretText } from '@/components/secret-placeholder';
import { Link } from 'react-router-dom';
import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { RefreshCw, Trash2 } from 'lucide-react';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card';
import { Progress } from '@/components/ui/progress';
import { SelectItem } from '@/components/ui/select';
import { SelectField } from '@/components/ui/select-field';
import { AlertDialog, AlertDialogCancel, AlertDialogContent, AlertDialogDescription,
    AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from '@/components/ui/alert-dialog';
import { formatBytes } from '@/lib/utils';
import type { AgentSourceResolution, MemoryListResult, MemoryQuotaUsage, MemoryRecord } from '@/services/types';
import { AiAgentHubLayout } from './ai-agent-hub-layout';
import { agentDataControlId } from './agent-native-ids';
import { agentDataErrorKey, clearAgentMemories, deleteAgentMemory,
    listAgentMemories, readAgentSource } from './agent-data-api';

import { PageTitle } from '@/features/layout/shell-header';
type Intent = { kind: 'delete'; operationId: string; memory: MemoryRecord }
    | { kind: 'clear'; operationId: string; generation: number };

function quotaPercent(used: number, max: number): number {
    if (max <= 0) return used > 0 ? 100 : 0;
    return Math.min(100, Math.max(0, Math.round((used / max) * 100)));
}

function MemoryQuotaCard({ quota }: { quota: MemoryQuotaUsage }) {
    const { t } = useTranslation();
    const recordPct = quotaPercent(quota.used_records, quota.max_records);
    const bytesPct = quotaPercent(quota.used_body_bytes, quota.max_body_bytes);

    return (
        <Card data-testid="memory-quota-card">
            <CardHeader className="flex-row flex-wrap items-center justify-between gap-2 space-y-0 pb-3">
                <CardTitle className="text-base font-medium">{t('pages.aiAgent.memory.quota.title')}</CardTitle>
                <div className="flex flex-wrap gap-1.5">
                    <Badge variant="secondary">
                        {quota.idle_ttl_days === 0
                            ? t('pages.aiAgent.memory.quota.idleTtlDisabled')
                            : t('pages.aiAgent.memory.quota.idleTtlDays', { days: quota.idle_ttl_days })}
                    </Badge>
                    <Badge variant="outline">
                        {t('pages.aiAgent.memory.quota.oldRevisionDays', { days: quota.old_revision_days })}
                    </Badge>
                    <Badge variant="outline">
                        {t('pages.aiAgent.memory.quota.maxRevisionsPerFact', { count: quota.max_revisions_per_fact })}
                    </Badge>
                    <Badge variant="outline">
                        {t('pages.aiAgent.memory.quota.currentSummariesLimit', { count: quota.current_summaries_limit })}
                    </Badge>
                </div>
            </CardHeader>
            <CardContent className="space-y-3">
                <div className="grid gap-4 sm:grid-cols-2">
                    <div className="space-y-1.5">
                        <div className="flex items-center justify-between text-sm">
                            <span>{t('pages.aiAgent.memory.quota.records')}</span>
                            <span className="font-mono text-xs text-muted-foreground">
                                {quota.used_records} / {quota.max_records}
                            </span>
                        </div>
                        <Progress value={recordPct} className="h-2" />
                        <div className="flex flex-wrap gap-2 text-xs text-muted-foreground">
                            <span>{t('pages.aiAgent.memory.quota.activeCount', { count: quota.active_records })}</span>
                            {quota.pending_cleanup_records > 0 && (
                                <Badge variant="outline" className="text-xs font-normal">
                                    {t('pages.aiAgent.memory.quota.pendingCleanup', { count: quota.pending_cleanup_records })}
                                </Badge>
                            )}
                        </div>
                    </div>
                    <div className="space-y-1.5">
                        <div className="flex items-center justify-between text-sm">
                            <span>{t('pages.aiAgent.memory.quota.bodyBytes')}</span>
                            <span className="font-mono text-xs text-muted-foreground">
                                {formatBytes(quota.used_body_bytes)} / {formatBytes(quota.max_body_bytes)}
                            </span>
                        </div>
                        <Progress value={bytesPct} className="h-2" />
                    </div>
                </div>
                <p className="text-xs text-muted-foreground">{t('pages.aiAgent.memory.quota.evictionHint')}</p>
            </CardContent>
        </Card>
    );
}

function date(value: number | null | undefined, locale: string, timezone?: string | null): string {
    if (value == null || !Number.isFinite(value)) return '';
    const parsed = new Date(value);
    if (Number.isNaN(parsed.getTime())) return '';
    try { return parsed.toLocaleString(locale, timezone ? { timeZone: timezone } : undefined); }
    catch { return ''; }
}

export default function AiAgentMemories() {
    const { t, i18n } = useTranslation();
    const [page, setPage] = useState<MemoryListResult | null>(null);
    const [scope, setScope] = useState<'all' | 'personal' | 'device'>('all');
    const [loading, setLoading] = useState(true);
    const [error, setError] = useState('');
    const [notice, setNotice] = useState('');
    const [intent, setIntent] = useState<Intent | null>(null);
    const [saving, setSaving] = useState(false);
    const [sourceId, setSourceId] = useState<string | null>(null);
    const [source, setSource] = useState<AgentSourceResolution | null>(null);
    const [sourceError, setSourceError] = useState('');
    const epoch = useRef(0);
    const mutation = useRef(false);
    const load = useCallback(async (previous?: MemoryListResult) => {
        const own = ++epoch.current;
        setLoading(true); setError('');
        try {
            const result = await listAgentMemories({ scope: scope === 'all' ? undefined : scope,
                ...(previous?.next_cursor ? { cursor: previous.next_cursor,
                    generation: previous.memory_state_generation, controlGeneration: previous.control_generation } : {}) });
            if (epoch.current !== own) return;
            setPage(previous ? {
                ...result,
                quota: result.quota ?? previous.quota,
                memories: [...previous.memories,
                    ...result.memories.filter(value => !previous.memories.some(old => old.memory_id === value.memory_id))],
            } : result);
        } catch (cause) {
            if (epoch.current !== own) return;
            setPage(null); setError(agentDataErrorKey(cause));
        } finally { if (epoch.current === own) setLoading(false); }
    }, [scope]);

    useEffect(() => {
        setPage(null); setNotice(''); setIntent(null); setSourceId(null); setSource(null);
        void load();
        return () => { epoch.current += 1; };
    }, [load]);

    useEffect(() => {
        if (!sourceId) { setSource(null); setSourceError(''); return; }
        let active = true;
        setSource(null); setSourceError('');
        readAgentSource(sourceId).then(value => { if (active) setSource(value); })
            .catch(cause => { if (active) setSourceError(agentDataErrorKey(cause)); });
        return () => { active = false; };
    }, [sourceId]);

    const confirm = async () => {
        if (!intent || mutation.current) return;
        mutation.current = true; setSaving(true); setError(''); setNotice('');
        setSourceId(null); setSource(null);
        try {
            const receipt = intent.kind === 'delete'
                ? await deleteAgentMemory({ memory_id: intent.memory.memory_id,
                    expected_revision: intent.memory.revision, operation_id: intent.operationId })
                : await clearAgentMemories({ operation_id: intent.operationId, expected_memory_state_generation: intent.generation });
            setIntent(null);
            setNotice(receipt.outcome === 'stale_target' ? 'pages.aiAgent.memory.changed'
                : intent.kind === 'delete' ? 'pages.aiAgent.memory.deleted' : 'pages.aiAgent.memory.cleared');
            await load();
        } catch (cause) { setError(agentDataErrorKey(cause)); }
        finally { mutation.current = false; setSaving(false); }
    };

    return <AiAgentHubLayout>
        <div className="flex flex-wrap items-start justify-between gap-3">
            <PageTitle className="text-2xl font-semibold">{t('pages.aiAgent.memory.title')}</PageTitle>
            <div className="flex flex-wrap gap-2">
                <Button variant="outline" disabled={loading || saving} onClick={() => { setIntent(null); setSourceId(null); void load(); }}>
                    <RefreshCw className="mr-2 size-4" aria-hidden="true" />{t('pages.aiAgent.memory.refresh')}
                </Button>
                <Button variant="destructive" disabled={!page || loading || saving}
                    onClick={() => page && setIntent({ kind: 'clear', operationId: agentDataControlId(), generation: page.memory_state_generation })}>
                    {t('pages.aiAgent.memory.clear')}
                </Button>
            </div>
        </div>
        {page?.quota && <MemoryQuotaCard quota={page.quota} />}
        <label className="flex flex-wrap items-center gap-3 text-sm">
            {t('pages.aiAgent.memory.scope')}
            <SelectField aria-label={t('pages.aiAgent.memory.scope')} className="h-9 w-40" value={scope} disabled={saving}
                onValueChange={value => setScope(value as typeof scope)}>
                <SelectItem value="all">{t('pages.aiAgent.memory.scopeAll')}</SelectItem>
                <SelectItem value="personal">{t('pages.aiAgent.memory.scopePersonal')}</SelectItem>
                <SelectItem value="device">{t('pages.aiAgent.memory.scopeDevice')}</SelectItem>
            </SelectField>
        </label>
        {error && !intent && <p role="alert" className="text-sm text-destructive">{t(error)}</p>}
        {notice && <p role="status" className="text-sm">{t(notice)}</p>}
        {loading && <p role="status" className="text-sm text-muted-foreground">{t('pages.aiAgent.memory.loading')}</p>}
        {!loading && page?.memories.length === 0 && <p>{t('pages.aiAgent.memory.empty')}</p>}
        <div className="space-y-3">
            {page?.memories.map(memory => <Card key={`${memory.memory_id}:${memory.revision}`}>
                <CardHeader className="flex-row flex-wrap items-start justify-between gap-3 space-y-0 pb-3">
                    <div className="min-w-0 flex-1 space-y-2">
                        <CardTitle className="whitespace-pre-wrap break-words text-base font-medium"><SecretText text={memory.summary} /></CardTitle>
                        <p className="whitespace-pre-wrap break-words text-sm"><SecretText text={memory.content} /></p>
                        {memory.context && <p className="whitespace-pre-wrap break-words text-sm text-muted-foreground"><SecretText text={memory.context} /></p>}
                    </div>
                    <Button variant="ghost" size="sm" disabled={loading || saving}
                        onClick={() => setIntent({ kind: 'delete', operationId: agentDataControlId(), memory })}>
                        <Trash2 className="mr-2 size-4" aria-hidden="true" />{t('pages.aiAgent.memory.delete')}
                    </Button>
                </CardHeader>
                <CardContent className="space-y-3">
                    <dl className="flex flex-wrap gap-x-6 gap-y-2 text-xs text-muted-foreground">
                        <div><dt className="inline">{t('pages.aiAgent.memory.scope')}{': '}</dt><dd className="inline">{memory.scope === 'personal'
                            ? t('pages.aiAgent.memory.scopePersonal') : memory.source_device?.current_name
                                ?? memory.source_device?.recorded_name ?? t('pages.aiAgent.memory.scopeDevice')}</dd></div>
                        <div><dt className="inline">{t('pages.aiAgent.memory.version')}{': '}</dt><dd className="inline">{memory.revision}</dd></div>
                        <div><dt className="inline">{t('pages.aiAgent.memory.updated')}{': '}</dt><dd className="inline">{date(memory.updated_at_unix_ms, i18n.language)}</dd></div>
                        <div><dt className="inline">{t('pages.aiAgent.memory.lastAccessed')}{': '}</dt><dd className="inline">{date(memory.last_accessed_at_unix_ms, i18n.language)}</dd></div>
                        <div><dt className="inline">{t('pages.aiAgent.memory.observed')}{': '}</dt><dd className="inline">{date(memory.observed_at_unix_ms, i18n.language)}</dd></div>
                    </dl>
                    {memory.status !== 'active' && <p className="text-sm text-muted-foreground">{t(`pages.aiAgent.memory.status.${memory.status}`)}</p>}
                    <div className="flex flex-wrap gap-2">
                        {memory.source_ids.map((id, index) => <Button key={id} size="sm" variant="outline" disabled={saving}
                            onClick={() => setSourceId(id)}>{t('pages.aiAgent.memory.source', { index: index + 1 })}</Button>)}
                    </div>
                </CardContent>
            </Card>)}
        </div>
        {page?.next_cursor && <Button variant="outline" disabled={loading || saving} onClick={() => void load(page)}>
            {t('pages.aiAgent.memory.more')}
        </Button>}
        <AlertDialog open={intent !== null} onOpenChange={open => { if (!open && !saving) setIntent(null); }}>
            <AlertDialogContent>
                <AlertDialogHeader>
                    <AlertDialogTitle>{t(intent?.kind === 'clear' ? 'pages.aiAgent.memory.clearConfirm' : 'pages.aiAgent.memory.deleteConfirm')}</AlertDialogTitle>
                    <AlertDialogDescription>{t('pages.aiAgent.memory.historyKept')}</AlertDialogDescription>
                </AlertDialogHeader>
                {intent?.kind === 'delete' && <p className="max-h-48 overflow-y-auto whitespace-pre-wrap break-words text-sm"><SecretText text={intent.memory.content} /></p>}
                {intent?.kind === 'clear' && <p className="text-sm">{t('pages.aiAgent.memory.clearExplanation')}</p>}
                {error && <p role="alert" className="text-sm text-destructive">{t(error)}</p>}
                <AlertDialogFooter>
                    <AlertDialogCancel disabled={saving}>{t('pages.aiAgent.memory.cancel')}</AlertDialogCancel>
                    <Button variant="destructive" disabled={saving} onClick={() => void confirm()}>
                        {t(saving ? 'pages.aiAgent.memory.deleting' : intent?.kind === 'clear' ? 'pages.aiAgent.memory.clear' : 'pages.aiAgent.memory.delete')}
                    </Button>
                </AlertDialogFooter>
            </AlertDialogContent>
        </AlertDialog>
        <AlertDialog open={sourceId !== null} onOpenChange={open => { if (!open) { setSourceId(null); setSource(null); } }}>
            <AlertDialogContent aria-describedby={source?.availability === 'evidence_only' ? 'agent-memory-evidence' : undefined}>
                <AlertDialogHeader>
                    <AlertDialogTitle>{t('pages.aiAgent.memory.sourceTitle')}</AlertDialogTitle>
                    {source?.availability === 'evidence_only' && <AlertDialogDescription id="agent-memory-evidence">
                        {t('pages.aiAgent.memory.evidenceOnly')}
                    </AlertDialogDescription>}
                </AlertDialogHeader>
                {sourceError && <p role="alert" className="text-sm text-destructive">{t(sourceError)}</p>}
                {!source && !sourceError && <p role="status">{t('pages.aiAgent.memory.loading')}</p>}
                {source?.availability === 'unavailable' && <p>{t('pages.aiAgent.memory.sourceUnavailable')}</p>}
                {source?.recorded_at_unix_ms != null && <p className="text-sm text-muted-foreground">
                    {t('pages.aiAgent.memory.observed')} {date(source.recorded_at_unix_ms, i18n.language, source.statement_timezone)}
                </p>}
                {source?.statement_timezone && <p className="text-sm text-muted-foreground">
                    {t('pages.aiAgent.memory.statementTimezone', { timezone: source.statement_timezone })}
                </p>}
                {source?.content && <pre className="max-h-[50vh] overflow-y-auto whitespace-pre-wrap break-words font-sans text-sm"><SecretText text={source.content} /></pre>}
                {source?.availability === 'partial' && <p className="text-sm text-muted-foreground">{t('pages.aiAgent.memory.sourcePartial')}</p>}
                {source?.availability === 'redacted' && <p className="text-sm text-muted-foreground">{t('pages.aiAgent.memory.sourceRedacted')}</p>}
                <AlertDialogFooter>
                    {source?.locator && ['available', 'partial', 'redacted'].includes(source.availability) && <Button asChild variant="outline">
                        <Link to={agentSourceHref(source.source_id, source.revision)} target="_blank" rel="noopener noreferrer">{t('pages.aiAgent.memory.openOriginal')}</Link>
                    </Button>}
                    <AlertDialogCancel>{t('pages.aiAgent.memory.close')}</AlertDialogCancel>
                </AlertDialogFooter>
            </AlertDialogContent>
        </AlertDialog>
    </AiAgentHubLayout>;
}
