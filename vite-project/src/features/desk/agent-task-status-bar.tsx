import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import {
    AlertCircle,
    CheckCircle2,
    ChevronDown,
    ChevronUp,
    Circle,
    LoaderCircle,
    MinusCircle,
} from 'lucide-react';
import { Badge } from '@/components/ui/badge';
import type { AiAgentTaskStatusProjection } from './use-ai-agent-chat';

type TaskItemStatus = AiAgentTaskStatusProjection['items'][number]['status'];

function StatusIcon({ status }: { status: TaskItemStatus }) {
    switch (status) {
        case 'done':
            return <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-emerald-600 dark:text-emerald-400" aria-hidden="true" />;
        case 'in_progress':
            return <LoaderCircle className="h-3.5 w-3.5 shrink-0 animate-spin text-primary" aria-hidden="true" />;
        case 'blocked':
            return <AlertCircle className="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" aria-hidden="true" />;
        case 'skipped':
            return <MinusCircle className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />;
        case 'todo':
        default:
            return <Circle className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />;
    }
}

/**
 * Compact collapsible task progress bar rendered directly above the composer
 * for both main and subagent conversations.
 */
export function AgentTaskStatusBar({ projection }: {
    projection: AiAgentTaskStatusProjection | null | undefined;
}) {
    const { t } = useTranslation();
    const [expanded, setExpanded] = useState(false);

    if (!projection || projection.items.length === 0) return null;

    const items = projection.items;
    const total = items.length;
    const done = items.filter(item => item.status === 'done' || item.status === 'skipped').length;
    const blockedCount = items.filter(item => item.status === 'blocked').length;
    const activeItem = items.find(item => item.status === 'in_progress')
        ?? items.find(item => item.status === 'blocked')
        ?? items.find(item => item.status === 'todo');
    const summaryStatus: TaskItemStatus = activeItem?.status ?? 'done';
    const summaryText = activeItem?.description ?? t('pages.aiAgent.taskStatusBar.allDone');

    return (
        <div
            data-testid="ai-agent-task-status"
            className="mx-auto w-full max-w-[840px] shrink-0 rounded-md border bg-background text-xs"
        >
            <button
                type="button"
                aria-expanded={expanded}
                aria-label={t(expanded ? 'pages.aiAgent.taskStatusBar.collapse' : 'pages.aiAgent.taskStatusBar.expand')}
                onClick={() => setExpanded(current => !current)}
                className="flex w-full min-w-0 items-center gap-2 rounded-md px-2.5 py-1.5 text-left transition-colors hover:bg-muted/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
                <StatusIcon status={summaryStatus} />
                <span className="min-w-0 flex-1 truncate font-medium">{summaryText}</span>
                {blockedCount > 0 && (
                    <Badge variant="outline" className="shrink-0 border-amber-500/50 text-amber-700 dark:text-amber-400">
                        {t('pages.aiAgent.taskStatusBar.hasBlocked', { count: blockedCount })}
                    </Badge>
                )}
                <Badge variant="outline" className="shrink-0 tabular-nums">
                    {t('pages.aiAgent.taskStatusBar.progress', { done, total })}
                </Badge>
                {expanded
                    ? <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
                    : <ChevronUp className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />}
            </button>
            {expanded && (
                <ul
                    data-testid="ai-agent-task-status-list"
                    className="max-h-[40vh] space-y-1.5 overflow-y-auto border-t px-2.5 py-2"
                >
                    {items.map(item => (
                        <li key={item.itemId} className="flex items-start justify-between gap-2 rounded bg-muted/40 px-2 py-1.5">
                            <div className="flex min-w-0 flex-1 items-start gap-2">
                                <span className="mt-0.5 shrink-0"><StatusIcon status={item.status} /></span>
                                <div className="min-w-0 flex-1">
                                    <p className="break-words text-xs font-medium">{item.description}</p>
                                    {item.note && (
                                        <p className="mt-0.5 whitespace-pre-wrap break-words text-xs text-muted-foreground">{item.note}</p>
                                    )}
                                </div>
                            </div>
                            <Badge variant="outline" className="shrink-0">
                                {t(`pages.aiAgent.taskStatus.${item.status}`)}
                            </Badge>
                        </li>
                    ))}
                </ul>
            )}
        </div>
    );
}
