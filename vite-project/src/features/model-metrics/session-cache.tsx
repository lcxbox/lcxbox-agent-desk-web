import { useEffect, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Checkbox } from '@/components/ui/checkbox';
import { Disclosure } from '@/components/ui/disclosure';
import type { GetModelMetricsSessionCacheQueryParams, ObservationRecord } from '@/services/types';
import type { MetricsApi } from './dashboard';
import { decimalText } from './format';
import { MetricTime } from './time';
import { ObservationDetails } from './record-detail';

const dimensions = ['provider_id', 'model_id', 'protocol', 'configuration_revision', 'loading_mode'] as const;
type Props = {
    api: MetricsApi;
    scope: readonly unknown[];
    anchor: ObservationRecord;
    from: string;
    to: string;
    select: (id: string) => void;
    revoke: () => void;
};

export function SessionCache({ api, scope, anchor, from, to, select, revoke }: Props) {
    const { t } = useTranslation();
    const [open, setOpen] = useState(false);
    const [filters, setFilters] = useState<Partial<GetModelMetricsSessionCacheQueryParams>>({});
    const [pages, setPages] = useState<string[]>([]);
    const query = { from, to, ...filters, limit: 25, cursor: pages.at(-1) };
    const result = useQuery({
        queryKey: [...scope, 'session-cache', anchor.id, query],
        queryFn: ({ signal }) => api.sessionCache(anchor.id, query, signal),
        enabled: open, gcTime: 0, retry: false, refetchOnWindowFocus: false,
    });
    const denied = api.accessError(result.error);
    useEffect(() => { if (denied) revoke(); }, [denied, revoke]);
    const data = result.isError ? undefined : result.data;
    const summary = data?.summary;
    const percentage = (value?: number | null) => value == null ? '—' : `${(value * 100).toFixed(2)}%`;
    return <Disclosure open={open} onOpenChange={setOpen} title={t('modelMetrics.cache.title')} className="rounded-lg border p-3">
        <div className="space-y-3 pt-3 text-sm">
            <p><MetricTime value={from}/> – <MetricTime value={to}/></p>
            <p className="text-muted-foreground">{t('modelMetrics.cache.filters')}</p>
            <div className="flex flex-wrap gap-3">
                {dimensions.map(field => anchor[field] && <label key={field} className="flex items-center gap-2 break-all">
                    <Checkbox checked={!!filters[field]} onCheckedChange={checked => {
                        setPages([]);
                        setFilters(current => ({ ...current, [field]: checked ? anchor[field] : undefined }));
                    }}/>
                    {t(`modelMetrics.field.${field}`)} · {field === 'protocol' || field === 'loading_mode' ? t(`modelMetrics.value.${field}.${anchor[field]}`) : anchor[field]}
                </label>)}
            </div>
            {result.isLoading && <p>{t('modelMetrics.loading')}</p>}
            {result.isError && <p role="alert">{t('modelMetrics.cache.unavailable')}</p>}
            {data && summary && <>
                <div className="flex flex-wrap items-baseline gap-x-3">
                    <strong className="text-xl tabular-nums">{percentage(summary.hit_rate)}</strong>
                    <span>{t('modelMetrics.field.paired_cache_read_tokens')} / {t('modelMetrics.field.paired_input_tokens')} · {summary.paired ? decimalText(summary.cache_read) : '—'} / {summary.paired ? decimalText(summary.total_input) : '—'}</span>
                </div>
                <p>{t('modelMetrics.cache.coverage', { ...summary })}</p>
                {summary.paired > 0 && <p>{t('modelMetrics.field.uncached_input_tokens')} · {decimalText(summary.uncached_input)} · {t('modelMetrics.field.paired_cache_write_tokens')} · {decimalText(summary.cache_write)}</p>}
                <p className="text-muted-foreground">{t('modelMetrics.cache.cutoff')} <MetricTime value={data.received_before}/></p>
                {data.partial && <p role="status">{t('modelMetrics.cache.partial')} <MetricTime value={data.available_from}/></p>}
                {data.records.map(row => <div key={row.id} className="space-y-1">
                    <p className="flex flex-wrap gap-x-3 tabular-nums">
                        <MetricTime value={row.started_at}/>
                        <strong>{percentage(row.cache_hit_rate)}</strong>
                        {row.cache_pair_status && t(`modelMetrics.value.cache_pair_status.${row.cache_pair_status}`)}
                        {row.usage_estimated && t('modelMetrics.field.usage_estimated')}
                        {row.prefix_change && t(`modelMetrics.value.prefix_change.${row.prefix_change}`)}
                    </p>
                    <ObservationDetails record={row} expanded={false} select={select}/>
                </div>)}
            </>}
            <div className="flex gap-2">
                <Button size="sm" variant="outline" onClick={() => pages.length ? setPages([]) : void result.refetch()}>{t('modelMetrics.cache.restart')}</Button>
                {pages.length > 0 && <Button size="sm" variant="outline" onClick={() => setPages(pages.slice(0, -1))}>{t('modelMetrics.cache.previous')}</Button>}
                {data?.next_cursor && <Button size="sm" variant="outline" onClick={() => setPages([...pages, data.next_cursor!])}>{t('modelMetrics.cache.next')}</Button>}
            </div>
        </div>
    </Disclosure>;
}
