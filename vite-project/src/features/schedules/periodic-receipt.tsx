import { useEffect, useRef, useState } from 'react';
import { Link, type LinkProps } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import type { TFunction } from 'i18next';
import type { AiAgentToolActivity } from '@/features/desk/use-ai-agent-chat';
import type { ScheduleUntil } from '@/services/types';
import { Button } from '@/components/ui/button';
import { formatTime, intervalParts } from './time';
import { periodicReceipt, type PeriodicReceipt } from './periodic';

const intervalKeys = { days: 'schedules.everyDays', hours: 'schedules.everyHours', minutes: 'schedules.everyMinutes', seconds: 'schedules.everySeconds' } as const;
export function intervalText(t: TFunction, seconds: number): string {
    const { count, unit } = intervalParts(seconds);
    return t(intervalKeys[unit], { count });
}

export function UntilLines({ until, zone }: { until: ScheduleUntil; zone: string }) {
    const { t, i18n } = useTranslation();
    return <>
        {until.end_at && <p className="text-sm">{t('schedules.periodic.endAt', { time: formatTime(until.end_at, zone, i18n.language) })}</p>}
        {until.max_runs != null && <p className="text-sm">{t('schedules.periodic.maxRuns', { count: until.max_runs })}</p>}
    </>;
}

/** Enabled periodic conversation resumes created in this conversation, as their receipts reported them. */
export function PeriodicResumeReceipts({ tools, linkProps }: {
    tools: AiAgentToolActivity[];
    linkProps?: Pick<LinkProps, 'target' | 'rel' | 'onClick'>;
}) {
    const { t, i18n } = useTranslation();
    const [receipts, setReceipts] = useState<PeriodicReceipt[]>([]);
    const seen = useRef(new Set<string>());
    useEffect(() => {
        const added: PeriodicReceipt[] = [];
        for (const tool of tools) {
            const receipt = periodicReceipt(tool);
            if (receipt && !seen.current.has(receipt.scheduleId)) { seen.current.add(receipt.scheduleId); added.push(receipt); }
        }
        if (added.length) setReceipts(previous => [...previous, ...added]);
    }, [tools]);
    const zone = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
    return <>
        {receipts.map(receipt => <article key={receipt.scheduleId} className="space-y-1 rounded-md border p-3">
            <h3 className="text-sm font-medium">{t('schedules.periodic.receipt')}</h3>
            <p className="text-sm">{intervalText(t, receipt.everySeconds)}</p>
            <UntilLines until={receipt.until} zone={zone} />
            {receipt.firstRunAt && <p className="text-sm">{t('schedules.periodic.firstRun', { time: formatTime(receipt.firstRunAt, zone, i18n.language) })}</p>}
            <Button asChild variant="link" size="sm" className="px-0"><Link to="/schedules?kind=conversation_resume" {...linkProps}>{t('schedules.periodic.openTask')}</Link></Button>
        </article>)}
    </>;
}
