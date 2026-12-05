import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { LoaderCircle } from 'lucide-react';
import type { CommandTaskDto } from '@/services/types';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import type { AiAgentToolActivity } from './use-ai-agent-chat';
import { AgentRunDuration } from './agent-run-duration';

/** The command line a task was started with, from its tool call. */
export function commandText(task: CommandTaskDto, tools: AiAgentToolActivity[]): string | null {
    const call = tools.find(tool => tool.callId === task.callId);
    if (!call) return null;
    try {
        const command = (JSON.parse(call.argumentsJson) as { command?: unknown }).command;
        return typeof command === 'string' && command.trim() ? command : null;
    } catch {
        return null;
    }
}

/**
 * The conversation's commands that are still running, background services and
 * commands still running past their wait alike, each stoppable on its own.
 * Renders nothing without any.
 */
export function AgentRunningCommands({ commands, tools, connected, cancelling, onCancel }: {
    commands: CommandTaskDto[];
    tools: AiAgentToolActivity[];
    connected: boolean;
    cancelling: string | null;
    onCancel: (kind: 'command', id: string) => Promise<void>;
}) {
    const { t } = useTranslation();
    const [failed, setFailed] = useState(false);
    const [expanded, setExpanded] = useState<string | null>(null);
    const running = commands.filter(task => task.state === 'running' || task.state === 'cancel_requested');
    if (running.length === 0) return null;
    const stop = async (id: string) => {
        setFailed(false);
        try { await onCancel('command', id); } catch { setFailed(true); }
    };
    return <div className="mx-auto max-h-32 w-full max-w-[840px] shrink-0 space-y-1 overflow-y-auto" data-testid="agent-running-commands">
        {failed && <p role="alert" className="px-1 text-xs text-destructive">{t('pages.aiAgent.tasks.cancelFailed')}</p>}
        {running.map(task => {
            const command = commandText(task, tools)
                ?? t(task.runInBackground ? 'pages.aiAgent.tasks.service' : 'pages.aiAgent.tasks.command');
            const open = expanded === task.executionGeneration;
            return <div key={task.executionGeneration} className={`flex min-w-0 gap-2 rounded-md border bg-background px-2 py-1 text-xs ${open ? 'items-start' : 'items-center'}`}>
                <button type="button" aria-expanded={open} onClick={() => setExpanded(open ? null : task.executionGeneration)}
                    className={`min-w-0 flex-1 text-left font-mono ${open ? 'whitespace-pre-wrap break-all' : 'truncate'}`}>{command}</button>
                {task.dispatchedAt && <span className="shrink-0 text-muted-foreground"><AgentRunDuration since={task.dispatchedAt} /></span>}
                {task.state === 'cancel_requested'
                    ? <Badge variant="outline" className="shrink-0">{t('pages.aiAgent.backgroundState.cancel_requested')}</Badge>
                    : connected && <Button type="button" size="sm" variant="outline" className="h-6 shrink-0 px-2 text-xs"
                        aria-label={t('pages.aiAgent.tasks.stopCommand', { command })}
                        disabled={cancelling !== null} onClick={() => void stop(task.taskId)}>
                        {cancelling === `command:${task.taskId}` && <LoaderCircle className="mr-1 h-3 w-3 animate-spin" aria-hidden="true" />}
                        {t('pages.aiAgent.stop')}
                    </Button>}
            </div>;
        })}
    </div>;
}
