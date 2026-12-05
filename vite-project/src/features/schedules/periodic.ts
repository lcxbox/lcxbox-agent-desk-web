import type { AiAgentToolActivity } from '@/features/desk/use-ai-agent-chat';
import type { ScheduleUntil, ScheduleView } from '@/services/types';

type TaskShape = Pick<ScheduleView, 'kind' | 'status' | 'spec' | 'active_run_id' | 'runs_started' | 'pause_reasons'>;

/** A periodic conversation resume is fixed after creation. */
export function isPeriodicResume(task: Pick<ScheduleView, 'kind' | 'spec'>): boolean {
    return task.kind === 'conversation_resume' && !!task.spec.until;
}

export function remainingRuns(task: TaskShape): number | null {
    const max = task.spec.until?.max_runs;
    return max == null ? null : Math.max(max - (task.runs_started ?? 0), 0);
}

/** A periodic resume ends instead of pausing; the kept failure reason says why. */
export function periodicEndReason(task: TaskShape): 'consecutive_failures' | 'unknown_side_effect' | null {
    if (!isPeriodicResume(task) || task.status !== 'completed') return null;
    return task.pause_reasons.find(reason => reason === 'consecutive_failures' || reason === 'unknown_side_effect') ?? null;
}

export type TaskAction = 'runNow' | 'resume' | 'pause' | 'cancelRun' | 'failureThreshold' | 'editPrompt' | 'rename' | 'time' | 'delete';
const settled = ['completed', 'deleted', 'expired'];

/** Owner actions a task offers; a periodic resume only cancels its current run or is deleted. */
export function taskActions(task: TaskShape): Set<TaskAction> {
    if (isPeriodicResume(task)) return new Set<TaskAction>(task.active_run_id ? ['cancelRun', 'delete'] : ['delete']);
    const actions = new Set<TaskAction>(['delete']);
    if (task.kind === 'fresh_task' && task.status === 'active') actions.add('runNow');
    if (task.status === 'paused') actions.add('resume');
    if (task.status === 'active' || task.status === 'triggered') actions.add('pause');
    if (task.status !== 'pending_review') {
        actions.add('rename');
        if (!settled.includes(task.status)) { actions.add('time'); actions.add('failureThreshold'); actions.add('editPrompt'); }
    }
    return actions;
}

export type PeriodicReceipt = { scheduleId: string; everySeconds: number; until: ScheduleUntil; firstRunAt: string | null };

/** The creation receipt of an enabled periodic conversation resume; it never reflects the current task state. */
export function periodicReceipt(tool: AiAgentToolActivity): PeriodicReceipt | null {
    if (tool.name !== 'request_scheduled_task' || tool.status === 'running' || tool.status === 'failed' || !tool.output) return null;
    try {
        const value = JSON.parse(tool.output);
        const rule = value?.rule;
        const until = value?.until;
        if (value.kind !== 'conversation_resume' || value.state !== 'active' || rule?.kind !== 'interval'
            || !Number.isInteger(rule.every_seconds) || rule.every_seconds <= 0
            || !until || (until.end_at == null && until.max_runs == null)
            || typeof value.schedule_id !== 'string' || !/^[a-f0-9-]{36}$/.test(value.schedule_id)) return null;
        const firstRunAt = typeof value.next_run_at_utc_ms === 'number' ? new Date(value.next_run_at_utc_ms).toISOString()
            : typeof rule.anchor_at === 'string' ? rule.anchor_at : null;
        return { scheduleId: value.schedule_id, everySeconds: rule.every_seconds, until: { end_at: until.end_at ?? null, max_runs: until.max_runs ?? null }, firstRunAt };
    } catch { return null; }
}
