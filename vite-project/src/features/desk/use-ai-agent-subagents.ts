import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { v4 } from 'uuid';
import { deskErrorCodeEnum } from '@/services/types';
import type { AiAgentDelegationSnapshot, AiAgentSubAgentSummary, AiAgentSubAgentTask, AiAgentSubAgentTaskCancelResult, AiAgentSubAgentTaskPage,
    PermissionDecisionBody, PermissionRequestDto } from '@/services/types';
import { projectPersistedSnapshot, type PersistedSnapshot } from './use-ai-agent-chat';
import type { AgentDirectoryOperation } from './agent-file-scope';
import { prependSubagentHistory, refreshSubagentHistory, type SubagentHistory } from './agent-subagent-history';
import { requireCompleteSnapshot } from './agent-snapshot-sections';

export const taskIsEnded = (task: AiAgentSubAgentTask) => ['done', 'unable', 'cancelled'].includes(task.state);

class SubagentRequestError extends Error {
    readonly code: number | undefined;
    constructor(message: string, code: number | undefined) { super(message); this.code = code; }
}

async function request<T>(url: string, body?: unknown): Promise<T> {
    const controller = new AbortController();
    const timer = window.setTimeout(() => controller.abort(), 15_000);
    try {
        const response = await fetch(url, { credentials: 'include', signal: controller.signal,
            method: body === undefined ? 'GET' : 'POST',
            headers: { Accept: 'application/json', ...(body === undefined ? {} : { 'Content-Type': 'application/json' }) },
            ...(body === undefined ? {} : { body: JSON.stringify(body) }) });
        const result = await response.json();
        if (!response.ok || result.success !== true || result.code !== deskErrorCodeEnum.SUCCESS || result.data == null) {
            throw new SubagentRequestError(result.message || 'Subagent state unavailable', result.code);
        }
        return result.data as T;
    } finally { window.clearTimeout(timer); }
}

/** Newest first; a newer revision of a task replaces the older one. */
function mergeTasks(...sets: AiAgentSubAgentTask[][]) {
    const tasks = new Map<string, AiAgentSubAgentTask>();
    for (const set of sets) for (const task of set) {
        const prior = tasks.get(task.task_id);
        if (!prior || prior.revision <= task.revision) tasks.set(task.task_id, task);
    }
    return [...tasks.values()].sort((a, b) => b.created_at.localeCompare(a.created_at) || b.task_id.localeCompare(a.task_id));
}

/**
 * The main conversation's subagents as tabs. The open tab reads the subagent's
 * own conversation through the ordinary session API and its task list; the owner
 * cancels tasks, deletes the subagent and decides its approvals there.
 */
export function useAiAgentSubagents({ connection, conversation, session, snapshot, connected,
    onChanged }: { connection: string; conversation: string | null; session?: string;
    snapshot: AiAgentDelegationSnapshot; connected: boolean; onChanged: () => void }) {
    const { t } = useTranslation();
    const scope = JSON.stringify([connection, session ?? '']);
    const currentScope = useRef(scope);
    currentScope.current = scope;
    const [selectedId, setSelectedId] = useState<string | null>(null);
    const selectedRef = useRef<string | null>(null);
    selectedRef.current = selectedId;
    const [detail, setDetail] = useState<PersistedSnapshot | null>(null);
    const [history, setHistory] = useState<SubagentHistory | null>(null);
    const historyRef = useRef<SubagentHistory | null>(null);
    const [historyLoading, setHistoryLoading] = useState(false);
    const [tasks, setTasks] = useState<AiAgentSubAgentTask[]>([]);
    const [tasksCursor, setTasksCursor] = useState<string | null>(null);
    const [tasksLoading, setTasksLoading] = useState(false);
    const [detailLoading, setDetailLoading] = useState(false);
    const [updating, setUpdating] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const operation = useRef<object | null>(null);
    const reportedReadIds = useRef(new Map<string, Set<string>>());
    const childSeqWatermark = useRef(new Map<string, { generation: number; seq: number; retractionRev: number }>());

    const subagents = snapshot.subagents;
    const selected = useMemo(() => subagents.find(item => item.subagent_id === selectedId) ?? null, [subagents, selectedId]);
    const body = useCallback((extra: Record<string, unknown>) => ({ connection, session,
        ...(conversation ? { conversation } : {}), ...extra }), [connection, session, conversation]);
    const tasksUrl = useCallback((subagentId: string, cursor?: string) => {
        const query = new URLSearchParams({ connection, session: session ?? '', subagent_id: subagentId,
            limit: '20', ...(conversation ? { conversation } : {}), ...(cursor ? { cursor } : {}) });
        return `/api/my/ai-agent-session/subagents/tasks?${query}`;
    }, [connection, session, conversation]);

    const reset = useCallback(() => {
        historyRef.current = null; setHistory(null); setHistoryLoading(false);
        setDetail(null); setTasks([]); setTasksCursor(null); setTasksLoading(false);
        setDetailLoading(false); setError(null);
        childSeqWatermark.current.clear();
    }, []);
    useEffect(() => {
        setSelectedId(null); reset(); operation.current = null; setUpdating(false);
        reportedReadIds.current.clear();
        childSeqWatermark.current.clear();
    }, [scope, reset]);
    // A deleted subagent leaves the snapshot; its tab closes.
    useEffect(() => {
        if (selectedId && !subagents.some(item => item.subagent_id === selectedId)) { setSelectedId(null); reset(); }
    }, [subagents, selectedId, reset]);

    const failed = useCallback((reason: unknown, fallback: string) => {
        if (reason instanceof SubagentRequestError && reason.code === deskErrorCodeEnum.AI_AGENT_SUBAGENT_DELETED) {
            setSelectedId(null); reset(); onChanged();
            return;
        }
        setError(reason instanceof Error ? reason.message : t(fallback));
    }, [onChanged, reset, t]);

    const load = useCallback(async (subagent: AiAgentSubAgentSummary, foreground = false) => {
        if (!session) return;
        const at = currentScope.current;
        const isCurrent = () => currentScope.current === at && selectedRef.current === subagent.subagent_id;
        if (foreground) setDetailLoading(true);
        try {
            const [child, page] = await Promise.all([
                request<PersistedSnapshot>(`/api/my/ai-agent-session?${new URLSearchParams({ connection,
                    session: subagent.child_session_id })}`).then(requireCompleteSnapshot),
                request<AiAgentSubAgentTaskPage>(tasksUrl(subagent.subagent_id)),
            ]);
            if (!isCurrent()) return;
            if (!child || child.sessionId !== subagent.child_session_id || child.subagents.parent_session_id !== session
                || child.subagents.subagent_id !== subagent.subagent_id || !Array.isArray(child.messages)) {
                throw new Error(t('pages.aiAgent.subagents.readFailed'));
            }
            const nextGeneration = child.sessionGeneration ?? 1;
            const nextRetractionRev = child.safetyRetractionRevision ?? 0;
            const watermark = childSeqWatermark.current.get(subagent.child_session_id);
            if (watermark !== undefined && (
                nextGeneration < watermark.generation
                || (nextGeneration === watermark.generation && (
                    child.seq < watermark.seq
                    || nextRetractionRev < watermark.retractionRev
                ))
            )) return;
            if (watermark !== undefined && (
                nextGeneration > watermark.generation
                || nextRetractionRev > watermark.retractionRev
            )) {
                historyRef.current = null;
            }
            childSeqWatermark.current.set(subagent.child_session_id, {
                generation: nextGeneration,
                seq: child.seq,
                retractionRev: nextRetractionRev,
            });
            historyRef.current = refreshSubagentHistory(historyRef.current, child);
            setHistory(historyRef.current); setDetail(child);
            setTasks(prior => mergeTasks(prior, page.items));
            setTasksCursor(prior => prior ?? page.next_cursor ?? null);
        } catch (reason) {
            if (isCurrent() && foreground) failed(reason, 'pages.aiAgent.subagents.readFailed');
        } finally { if (isCurrent() && foreground) setDetailLoading(false); }
    }, [session, connection, tasksUrl, failed, t]);

    const open = useCallback((subagent: AiAgentSubAgentSummary) => {
        if (selectedRef.current === subagent.subagent_id) return;
        reset(); selectedRef.current = subagent.subagent_id; setSelectedId(subagent.subagent_id);
        void load(subagent, true);
    }, [load, reset]);
    const openById = useCallback((subagentId: string) => {
        const subagent = subagents.find(item => item.subagent_id === subagentId);
        if (subagent) open(subagent);
    }, [subagents, open]);
    const close = useCallback(() => { selectedRef.current = null; setSelectedId(null); reset(); }, [reset]);

    useEffect(() => {
        if (!selected) return;
        const timer = window.setInterval(() => { void load(selected); }, 2_000);
        return () => window.clearInterval(timer);
    }, [selected, load]);

    const loadMoreTasks = useCallback(async () => {
        if (!selected || !tasksCursor || tasksLoading) return;
        const id = selected.subagent_id;
        setTasksLoading(true);
        try {
            const page = await request<AiAgentSubAgentTaskPage>(tasksUrl(id, tasksCursor));
            if (selectedRef.current !== id) return;
            setTasks(prior => mergeTasks(prior, page.items)); setTasksCursor(page.next_cursor ?? null);
        } catch (reason) {
            if (selectedRef.current === id) failed(reason, 'pages.aiAgent.subagents.readFailed');
        } finally { if (selectedRef.current === id) setTasksLoading(false); }
    }, [selected, tasksCursor, tasksLoading, tasksUrl, failed]);

    // Mark only the ended tasks currently loaded and shown to the owner, in bounded batches.
    useEffect(() => {
        if (!selected || !session) return;
        const at = currentScope.current;
        const subagentId = selected.subagent_id;
        let reported = reportedReadIds.current.get(subagentId);
        if (!reported) {
            reported = new Set<string>();
            reportedReadIds.current.set(subagentId, reported);
        }
        const batch = tasks
            .filter(task => taskIsEnded(task) && !task.owner_read && !reported!.has(task.task_id))
            .slice(0, 50)
            .map(task => task.task_id);
        if (batch.length === 0) return;
        for (const id of batch) reported.add(id);
        void request('/api/my/ai-agent-session/subagents/read', body({ subagent_id: subagentId,
            task_ids: batch })).then(() => {
            if (currentScope.current === at) onChanged();
        }).catch(() => {
            if (currentScope.current !== at) return;
            const current = reportedReadIds.current.get(subagentId);
            if (current) for (const id of batch) current.delete(id);
        });
    }, [tasks, selected, session, body, onChanged]);

    const mutate = useCallback(async (path: string, payload: unknown, after?: (value: unknown) => void) => {
        if (!selected || operation.current) return false;
        const at = currentScope.current;
        const id = selected.subagent_id;
        const token = {}; operation.current = token; setUpdating(true); setError(null);
        try {
            const value = await request<unknown>(`/api/my/ai-agent-session/${path}`, payload);
            if (currentScope.current !== at) return false;
            if (selectedRef.current === id) after?.(value);
            onChanged();
            if (selectedRef.current === id) await load(selected, true);
            return true;
        } catch (reason) {
            if (currentScope.current === at && selectedRef.current === id) failed(reason, 'pages.aiAgent.subagents.controlFailed');
            return false;
        } finally { if (operation.current === token) { operation.current = null; setUpdating(false); } }
    }, [selected, onChanged, load, failed]);

    const cancelTask = useCallback((task: AiAgentSubAgentTask) => {
        if (!selected || taskIsEnded(task)) return Promise.resolve(false);
        return mutate('subagents/tasks/cancel', body({ subagent_id: selected.subagent_id, task_id: task.task_id,
            expected_revision: task.revision }), value => {
            const result = value as AiAgentSubAgentTaskCancelResult;
            setTasks(prior => mergeTasks(prior, [result.task]));
        });
    }, [selected, body, mutate]);

    const deleteSubagent = useCallback(async () => {
        if (!selected) return false;
        const ok = await mutate('subagents/delete', body({ subagent_id: selected.subagent_id,
            expected_version: selected.version }));
        if (ok) close();
        return ok;
    }, [selected, body, mutate, close]);

    const decidePermission = useCallback((permission: PermissionRequestDto, items: PermissionDecisionBody['items'], carrierId?: string) => {
        if (!detail || !connected || detail.active || permission.inputRevision !== detail.inputRevision
            || !detail.permissionRequests?.some(item => item.requestId === permission.requestId && item.state === 'pending')) {
            return Promise.resolve(false);
        }
        const value: PermissionDecisionBody = { connection: connection || undefined, session: detail.sessionId,
            requestId: permission.requestId, items, expectedRunRequestId: detail.requestId, ...(carrierId ? { carrierId } : {}) };
        return mutate('permission-decision', value);
    }, [detail, connected, connection, mutate]);

    const updateDirectory = useCallback((action: AgentDirectoryOperation, _timeoutMessage: string) => {
        if (!detail || operation.current || action.expected_revision !== detail.fileScope?.revision) return false;
        if (action.kind === 'select_directory') {
            if (!connected || detail.active || !action.path.trim() || !action.purpose.trim()
                || /[\u0000-\u001f\u007f-\u009f]/.test(action.path + action.purpose)) return false;
        } else if (!detail.fileScope.directories.some(item => item.requestId === action.directory_request_id)) return false;
        if (action.kind === 'decide_directory' && action.approve && (!connected || detail.active)) return false;
        void mutate('directory-control', { connection, session: detail.sessionId, client_request_id: v4(), operation: action });
        return true;
    }, [detail, connected, connection, mutate]);

    const revokeGrant = useCallback((grantId: string) => {
        if (!detail?.capabilityGrants?.some(grant => grant.grantId === grantId)) return Promise.resolve(false);
        return mutate('capability-grant/revoke', { connection, session: detail.sessionId, grantId, reason: 'revoked_by_owner' });
    }, [detail, connection, mutate]);

    const cancelProviderTask = useCallback((taskId: string) => {
        if (!detail?.backgroundTasks?.some(task => task.taskId === taskId && task.supportsCancel
            && ['running', 'outcome_unknown'].includes(task.state))) return Promise.resolve(false);
        return mutate('background-task/cancel', { connection, session: detail.sessionId,
            taskId, requestId: v4(), reason: 'Cancelled by the conversation owner.' });
    }, [detail, connection, mutate]);

    const cancelCommandTask = useCallback((taskId: string) => {
        const task = detail?.commandTasks?.find(item => item.taskId === taskId && ['running', 'outcome_unknown'].includes(item.state));
        if (!task || !detail) return Promise.resolve(false);
        return mutate('command/cancel', { connection, session: detail.sessionId,
            exec_request_id: task.taskId, execution_generation: task.executionGeneration });
    }, [detail, connection, mutate]);

    const loadOlderMessages = useCallback(async () => {
        const window = historyRef.current;
        if (!selected || !detail || !window?.hasMore || !window.nextBefore || historyLoading) return;
        const id = selected.subagent_id;
        setHistoryLoading(true);
        try {
            const page = requireCompleteSnapshot(await request<PersistedSnapshot>(`/api/my/ai-agent-session?${new URLSearchParams({
                connection, session: selected.child_session_id, message_before: window.nextBefore, message_limit: '100' })}`));
            if (!page) throw new Error(t('pages.aiAgent.subagents.readFailed'));
            if (selectedRef.current !== id || historyRef.current?.nextBefore !== window.nextBefore
                || page.sessionId !== selected.child_session_id || !Array.isArray(page.messages)) return;
            historyRef.current = prependSubagentHistory(historyRef.current, page); setHistory(historyRef.current);
        } catch (reason) {
            if (selectedRef.current === id) failed(reason, 'pages.aiAgent.subagents.readFailed');
        } finally { if (selectedRef.current === id) setHistoryLoading(false); }
    }, [selected, detail, historyLoading, connection, failed, t]);

    const projected = useMemo(() => detail
        ? projectPersistedSnapshot({ ...detail, messages: history?.messages ?? detail.messages }) : null, [detail, history]);
    const ready = !!session;
    return { ready, subagents: ready ? subagents : [], selected: ready ? selected : null, open, openById, close,
        detail: ready && selected ? detail : null, detailLoading, error: ready ? error : null, updating,
        tasks: ready && selected ? tasks : [], hasMoreTasks: !!tasksCursor, tasksLoading, loadMoreTasks,
        cancelTask, deleteSubagent, decidePermission, updateDirectory, revokeGrant, cancelProviderTask, cancelCommandTask,
        historyLoading, hasMoreMessages: history?.hasMore ?? false, loadOlderMessages,
        refresh: () => { if (selected) void load(selected, true); },
        childMessages: projected?.messages ?? [], childTools: projected?.tools ?? [] };
}
