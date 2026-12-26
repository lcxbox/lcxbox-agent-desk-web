import { Button } from '@/components/ui/button';
import { useTranslation } from 'react-i18next';
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover';
import type { ContextUsageDto } from '@/services/types';

export type AgentContextUsage = ContextUsageDto;

export function contextRequestBudget(usage: AgentContextUsage | null) {
    const reported = usage?.requestBudget;
    if (!reported || !usage) return null;
    if (![
        reported.systemPromptTokens,
        reported.toolDefinitionsTokens,
        reported.skillTokens,
        reported.otherOverheadTokens,
        usage.historyLimitTokens,
        usage.triggerLimitTokens,
        usage.maxContextTokens,
    ].every(value => Number.isSafeInteger(value) && value >= 0)) return null;
    if (usage.historyLimitTokens <= 0
        || usage.historyLimitTokens > usage.triggerLimitTokens
        || usage.triggerLimitTokens > usage.maxContextTokens) return null;
    const overhead = reported.systemPromptTokens
        + reported.toolDefinitionsTokens
        + reported.skillTokens
        + reported.otherOverheadTokens;
    return Number.isSafeInteger(overhead)
        && overhead + usage.historyLimitTokens === usage.triggerLimitTokens
        ? reported
        : null;
}

export function contextBudgetShare(tokens: number, total: number) {
    if (!Number.isSafeInteger(tokens) || !Number.isSafeInteger(total) || tokens < 0 || total <= 0 || tokens > total) return null;
    const percent = tokens / total * 100;
    return percent > 0 && percent < 0.1 ? 'small' : Math.min(tokens < total ? 99.9 : 100, Math.round(percent * 10) / 10);
}

export function estimateDraftTokens(draft: string, calibrationPermille?: number | null) {
    const text = draft.trim();
    if (!text) return 0;
    const encoded = new TextEncoder().encode(text);
    let ascii = 0;
    let nonAscii = 0;
    for (const byte of encoded) {
        if (byte < 0x80) ascii += 1;
        else nonAscii += 1;
    }
    const raw = Math.ceil(ascii / 4) + Math.ceil(nonAscii / 2) + 4;
    const rawPermille = calibrationPermille != null && Number.isFinite(calibrationPermille)
        ? calibrationPermille
        : 1000;
    const permille = Math.min(2000, Math.max(500, Math.round(rawPermille)));
    return Math.ceil(raw * permille / 1000);
}

export function contextMeterValues(usage: AgentContextUsage | null, draft: string) {
    if (!usage
        || !Number.isSafeInteger(usage.usedTokens)
        || !Number.isSafeInteger(usage.maxContextTokens)
        || !Number.isSafeInteger(usage.triggerLimitTokens)
        || usage.usedTokens < 0
        || usage.maxContextTokens <= 0
        || usage.triggerLimitTokens <= 0
        || usage.triggerLimitTokens > usage.maxContextTokens) return null;
    const percent = Math.min(100, Math.floor(usage.usedTokens / usage.maxContextTokens * 100));
    const triggerPercent = Number.isFinite(usage.triggerPercent) ? usage.triggerPercent : 80;
    const remaining = Math.max(0, usage.triggerLimitTokens - usage.usedTokens);
    const draftTokens = estimateDraftTokens(draft, usage.calibrationPermille);
    return {
        percent,
        triggerPercent,
        isWarning: percent >= triggerPercent,
        remaining,
        draftTokens,
    };
}

export function AgentContextMeter({ usage, draft }: { usage: AgentContextUsage | null; draft: string }) {
    const { t, i18n } = useTranslation();
    const values = contextMeterValues(usage, draft);
    const budget = contextRequestBudget(usage);
    const modelCall = usage?.latestModelCall;
    const formatNum = (n: number) => new Intl.NumberFormat(i18n.language).format(n);
    const number = (value: number | null | undefined) => value == null ? '—' : formatNum(value);
    const tokens = (n: number) => t('pages.aiAgent.contextMeter.tokens', { value: formatNum(n) });
    const bytes = (n: number) => t('pages.aiAgent.contextMeter.bytes', { value: formatNum(n) });
    const share = (cost: number, total: number) => {
        const value = contextBudgetShare(cost, total);
        return value === 'small' ? t('pages.aiAgent.contextMeter.shareSmall')
            : value == null ? '—' : t('pages.aiAgent.contextMeter.share', { value: new Intl.NumberFormat(i18n.language, { maximumFractionDigits: 1 }).format(value) });
    };
    const label = t(values ? 'pages.aiAgent.contextMeter.percent' : 'pages.aiAgent.contextMeter.unknown', { percent: values?.percent });
    return <Popover><PopoverTrigger asChild>
        <Button variant="unstyled" type="button" aria-label={label} className="agent-context-meter flex h-11 w-11 shrink-0 items-center justify-center rounded-full focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">
            <svg viewBox="0 0 40 40" className="h-10 w-10" aria-hidden="true">
                <circle cx="20" cy="20" r="17" fill="none" stroke="currentColor" strokeWidth="3" className="text-muted" />
                {values && <circle cx="20" cy="20" r="17" fill="none" stroke="currentColor" strokeWidth="3"
                    pathLength="100" strokeDasharray={`${values.percent} 100`} transform="rotate(-90 20 20)"
                    className={values.isWarning ? 'text-amber-500' : 'text-primary'} />}
                <text x="20" y="20" dy=".35em" textAnchor="middle" fill="currentColor" fontSize="10">{values ? `${values.percent}%` : '—'}</text>
            </svg>
        </Button>
    </PopoverTrigger><PopoverContent side="top" collisionPadding={16} aria-label={t('pages.aiAgent.contextMeter.title')} className="w-96 max-w-[calc(100vw-2rem)] max-h-[var(--radix-popover-content-available-height)] overflow-y-auto overscroll-contain space-y-3 p-3">
        <p className="font-medium">{t('pages.aiAgent.contextMeter.title')}</p>
        <section className="space-y-2 border-b pb-3">
            <p className="text-sm font-medium">{t('pages.aiAgent.contextMeter.modelTitle')}</p>
            <dl className="grid grid-cols-[minmax(0,1fr)_auto] gap-x-3 gap-y-1 text-sm [&_dd]:text-right [&_dd]:tabular-nums">
                {(['inputTokens', 'reasoningTokens', 'clearedThinkingTurns', 'clearedInputTokens'] as const).map((key, index) => <div key={key} className="contents">
                    <dt>{t(`pages.aiAgent.contextMeter.${['inputTokens', 'reasoningTokens', 'clearedTurns', 'clearedTokens'][index]}`)}</dt><dd>{number(modelCall?.[key])}</dd>
                </div>)}
                <dt>{t('pages.aiAgent.contextMeter.wireBytes')}</dt><dd>{modelCall?.requestBytes == null ? '—' : bytes(modelCall.requestBytes)}</dd>
                <dt>{t('pages.aiAgent.contextMeter.observedAt')}</dt><dd>{modelCall ? new Date(modelCall.observedAtUnixMs).toLocaleTimeString(i18n.language) : '—'}</dd>
            </dl>
            {modelCall?.stale && <p className="text-xs text-amber-600">{t('pages.aiAgent.contextMeter.stale')}</p>}
            {!modelCall || modelCall.inputTokens == null ? <p className="text-xs text-muted-foreground">{t('pages.aiAgent.contextMeter.observationUnknown')}</p> : null}
            <p className="text-xs text-muted-foreground">{t('pages.aiAgent.contextMeter.modelHint')}</p>
        </section>
        {values && usage ? <>
            <section aria-label={t('pages.aiAgent.contextMeter.requestTitle')} className="space-y-2">
                <p className="text-sm font-medium">{t('pages.aiAgent.contextMeter.requestTitle')}</p>
                <dl className="grid grid-cols-[minmax(0,1fr)_auto] gap-x-3 gap-y-2 text-sm">
                    <dt>{t('pages.aiAgent.contextMeter.total')}</dt><dd className="text-right tabular-nums">{tokens(usage.maxContextTokens)}</dd>
                    <dt>{t('pages.aiAgent.contextMeter.triggerLimit', { percent: values.triggerPercent })}</dt><dd className="text-right tabular-nums">{tokens(usage.triggerLimitTokens)}</dd>
                    {(['systemPromptTokens', 'toolDefinitionsTokens', 'skillTokens', 'otherOverheadTokens'] as const).map(key => <div key={key} className="contents">
                        <dt>{t(`pages.aiAgent.contextMeter.request.${key}`)}</dt>
                        <dd className="text-right tabular-nums">{budget ? <>{tokens(budget[key])}<span className="block text-xs text-muted-foreground">{share(budget[key], usage.maxContextTokens)}</span></> : '—'}</dd>
                    </div>)}
                </dl>
                {!budget && <p className="text-xs text-muted-foreground">{t('pages.aiAgent.contextMeter.requestUnknown')}</p>}
            </section>
            <p className="border-t pt-2 text-sm font-medium">{t('pages.aiAgent.contextMeter.historyTitle')}</p>
            <dl className="grid grid-cols-[minmax(0,1fr)_auto] gap-x-3 gap-y-1 text-sm [&_dd]:text-right [&_dd]:tabular-nums">
                <dt>{t('pages.aiAgent.contextMeter.source')}</dt>
                <dd>{t(usage.usageSource === 'provider_anchored' ? 'pages.aiAgent.contextMeter.sourceAnchored' : 'pages.aiAgent.contextMeter.sourceEstimated')}</dd>
                <dt>{t('pages.aiAgent.contextMeter.used')}</dt><dd>{tokens(usage.usedTokens)}</dd>
                <dt>{t('pages.aiAgent.contextMeter.limit')}</dt><dd>{tokens(usage.historyLimitTokens)}</dd>
                <dt>{t('pages.aiAgent.contextMeter.historyUsed')}</dt><dd>{tokens(usage.historyUsedTokens)}</dd>
                {usage.breakdown && (['messagesTokens', 'toolsTokens', 'replayTokens', 'projectedTokens'] as const).map(key => <div key={key} className="contents">
                    <dt className="pl-2 text-xs text-muted-foreground">{t(`pages.aiAgent.contextMeter.breakdown.${key}`)}</dt><dd className="text-xs">{tokens(usage.breakdown[key])}</dd>
                </div>)}
                {usage.breakdown?.calibrationDeltaTokens != null && <><dt className="pl-2 text-xs text-muted-foreground">{t('pages.aiAgent.contextMeter.breakdown.calibrationDeltaTokens')}</dt><dd className="text-xs">{tokens(usage.breakdown.calibrationDeltaTokens)}</dd></>}
                <dt>{t('pages.aiAgent.contextMeter.remaining')}</dt><dd>{tokens(values.remaining)}</dd>
                <dt>{t('pages.aiAgent.contextMeter.draft')}</dt><dd>{tokens(values.draftTokens)}</dd>
                {usage.preparedRequestBytes != null && <><dt className="text-xs text-muted-foreground">{t('pages.aiAgent.contextMeter.preparedBytes')}</dt><dd className="text-xs text-muted-foreground">{bytes(usage.preparedRequestBytes)}</dd></>}
            </dl>
            {values.draftTokens > values.remaining && <p>{t('pages.aiAgent.contextMeter.exceeds')}</p>}
            <p className="text-xs text-muted-foreground">{t(usage.historyIsEstimated !== false ? 'pages.aiAgent.contextMeter.estimated' : 'pages.aiAgent.contextMeter.prepared')}</p>
            <p className="text-xs leading-relaxed text-muted-foreground">{t('pages.aiAgent.contextMeter.hint')}</p>
        </> : <p>{t('pages.aiAgent.contextMeter.unknownHint')}</p>}
    </PopoverContent></Popover>;
}
