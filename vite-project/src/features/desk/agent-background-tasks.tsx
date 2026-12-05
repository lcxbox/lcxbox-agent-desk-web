import { AgentCodeBlock } from './agent-code-block';
import { Disclosure } from '@/components/ui/disclosure';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { LoaderCircle } from 'lucide-react';
import type { BackgroundTaskDto, CommandTaskDto } from '@/services/types';
import { Button } from '@/components/ui/button';
import { Badge } from '@/components/ui/badge';
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from '@/components/ui/sheet';
import type { AiAgentToolActivity } from './use-ai-agent-chat';
import { formatLocalTime } from '@/lib/local-time';
import { AgentRunDuration } from './agent-run-duration';
import { commandText } from './agent-running-commands';

export function AgentBackgroundTasks({ open, onOpenChange, commands, providers, tools,
    connected, canCancelProvider, cancelling, onCancel }: {
    open: boolean;
    onOpenChange: (open: boolean) => void;
    commands: CommandTaskDto[];
    providers: BackgroundTaskDto[];
    tools: AiAgentToolActivity[];
    connected: boolean;
    canCancelProvider: boolean;
    cancelling: string | null;
    onCancel: (kind: 'command' | 'provider', id: string) => Promise<void>;
}) {
    const { t } = useTranslation();
    const [notice, setNotice] = useState<string | null>(null);
    const [error, setError] = useState<string | null>(null);
    // The list is built only while the sheet shows it, not on every page render.
    const tasks = !open ? [] : [
        ...commands.map(task => ({ kind: 'command' as const, id: task.taskId,
            name: t(task.runInBackground ? 'pages.aiAgent.tasks.service' : 'pages.aiAgent.tasks.command'),
            deviceId: task.deviceId, state: task.state, updatedAt: task.updatedAt, command: commandText(task, tools),
            result: task.result, truncated: task.resultTruncated, supportsCancel: connected,
            runningSince: task.runInBackground && task.state === 'running' ? task.dispatchedAt ?? null : null })),
        ...providers.map(task => ({ kind: 'provider' as const, id: task.taskId, name: task.toolName,
            deviceId: task.deviceId, state: task.state, updatedAt: task.updatedAt, command: null,
            result: tools.find(tool => tool.callId === task.callId)?.output ?? null,
            truncated: false, supportsCancel: canCancelProvider && task.supportsCancel, runningSince: null })),
    ].sort((a, b) => {
        const active = (state: string) => ['running', 'cancel_requested', 'outcome_unknown'].includes(state) ? 1 : 0;
        return active(b.state) - active(a.state) || b.updatedAt.localeCompare(a.updatedAt);
    });
    const cancel = async (kind: 'command' | 'provider', id: string) => {
        setError(null); setNotice(null);
        try {
            await onCancel(kind, id);
            setNotice(t('pages.aiAgent.tasks.cancelSent'));
        } catch {
            setError(t('pages.aiAgent.tasks.cancelFailed'));
        }
    };
    return <Sheet open={open} onOpenChange={onOpenChange}>
        <SheetContent className="flex w-full flex-col overflow-hidden sm:max-w-xl">
            <SheetHeader>
                <SheetTitle>{t('pages.aiAgent.tasks.title')}</SheetTitle>
                <SheetDescription>{t('pages.aiAgent.tasks.description')}</SheetDescription>
            </SheetHeader>
            <div className="min-h-0 flex-1 space-y-3 overflow-y-auto py-4">
                {notice && <p role="status" className="text-sm text-muted-foreground">{notice}</p>}
                {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
                {!connected && <p className="text-sm text-muted-foreground">{t('pages.aiAgent.tasks.offline')}</p>}
                {tasks.length === 0 && <p className="text-sm text-muted-foreground">{t('pages.aiAgent.tasks.empty')}</p>}
                {tasks.map(task => <section key={`${task.kind}:${task.id}`} className="space-y-2 rounded-md border p-3">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                        <p className="text-sm font-medium">{task.name}</p>
                        <Badge variant="outline">{t(`pages.aiAgent.backgroundState.${task.state}`)}</Badge>
                    </div>
                    {task.deviceId && <p className="break-all text-xs text-muted-foreground">{task.deviceId}</p>}
                    {task.command && <p className="whitespace-pre-wrap break-all rounded bg-muted px-2 py-1 font-mono text-xs">{task.command}</p>}
                    <p className="text-xs text-muted-foreground">{task.runningSince
                        ? <AgentRunDuration since={task.runningSince} />
                        : t('pages.aiAgent.backgroundUpdated', { time: formatLocalTime(task.updatedAt) })}</p>
                    {task.result != null ? <Disclosure title={<>{t('pages.aiAgent.tasks.result')}</>} summaryClassName="cursor-pointer text-sm">

                        <AgentCodeBlock text={task.result} />
                        {task.truncated && <p className="text-xs text-muted-foreground">{t('pages.aiAgent.tasks.truncated')}</p>}
                    </Disclosure> : <p className="text-xs text-muted-foreground">{t('pages.aiAgent.tasks.noResult')}</p>}
                    {task.supportsCancel && ['running', 'outcome_unknown'].includes(task.state) && <Button type="button" size="sm" variant="outline"
                        disabled={cancelling !== null} onClick={() => void cancel(task.kind, task.id)}>
                        {cancelling === `${task.kind}:${task.id}` && <LoaderCircle className="mr-1 h-4 w-4 animate-spin" aria-hidden="true" />}
                        {t('pages.aiAgent.tasks.cancel')}
                    </Button>}
                </section>)}
            </div>
        </SheetContent>
    </Sheet>;
}
