import { AgentCodeBlock } from './agent-code-block';
import { Disclosure } from '@/components/ui/disclosure';
import { useTranslation } from 'react-i18next';
import { AgentUiTreeView } from './agent-ui-tree-view';
import { record } from './agent-ui-tree';

export function AgentObservationResult({ data }: { data: unknown }) {
    const { t } = useTranslation();
    const label = (name: string, options?: Record<string, unknown>) => t(`pages.aiAgent.observation.${name}`, options);
    const context = record(record(data).ReadContext);
    const session = record(context.DesktopSessionInspect);
    const screenshot = record(context.ScreenCaptureCurrent);
    const frame = record(screenshot.frame_observation);
    const ui = record(context.DesktopUiInspect);
    return <div className="space-y-3 text-sm">
        {context.ScreenCaptureCurrent != null && <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-2 rounded-md bg-muted p-3">
            <dt>{label('frameFreshness')}</dt><dd>{frame.freshness === 'latest_observed' ? label('latestObserved') : frame.freshness === 'fresh' ? label('freshFrame') : frame.freshness === 'unchanged_verified' ? label('unchangedFrame') : label('unavailable')}</dd>
            {typeof frame.receipt_age_ms === 'number' && <><dt>{label('frameAge')}</dt><dd>{label('frameAgeValue', { age: frame.receipt_age_ms })}</dd></>}
            {frame.source_timestamp_ns == null && <><dt>{label('sourceTime')}</dt><dd>{label('unavailable')}</dd></>}
        </dl>}
        {context.DesktopSessionInspect != null ? <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-2 rounded-md bg-muted p-3">
            <dt>{label('status')}</dt><dd>{label('accessible')}</dd>
            <dt>{label('os')}</dt><dd>{typeof session.os === 'string' ? ({ macos: 'macOS', windows: 'Windows', linux: 'Linux' }[session.os] ?? session.os) : label('unavailable')}</dd>
            <dt>{label('foreground')}</dt><dd className="break-words">{typeof session.active_application_name === 'string' && session.active_application_name.trim() ? session.active_application_name : label('unavailable')}</dd>
        </dl> : Array.isArray(ui.nodes) ? <AgentUiTreeView ui={ui} /> : context.ScreenCaptureCurrent == null ? <p>{label('unrecognized')}</p> : null}
        <Disclosure className="rounded-md border p-3" title={<>{t('pages.aiAgent.workspace.technicalDetails')}</>} summaryClassName="cursor-pointer text-muted-foreground">

            <AgentCodeBlock testId="observation-output" text={JSON.stringify(data)} />
        </Disclosure>
    </div>;
}
