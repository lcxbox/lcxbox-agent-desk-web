import { ApprovalReviews } from '@/features/approval/reviews';
import { SecretText } from '@/components/secret-placeholder';
import { useFollowLatest } from '@/hooks/use-follow-latest';
import { AgentTranscript } from './agent-transcript';
import { AgentContextMeter } from './agent-context-meter';
import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { Bot, ClipboardList, ArrowDown, Paperclip, FolderKey, Layers, ListTodo, ListTree, ShieldCheck, ChevronLeft, ChevronRight, ListFilter, Trash2 } from 'lucide-react';
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu';
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription,
    AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from '@/components/ui/alert-dialog';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Disclosure } from '@/components/ui/disclosure';
import { MarkdownContent } from '@/components/markdown-content';
import type { DeviceFileLinkTarget } from '@/components/markdown-device-file-links';
import { deriveDefaultDeviceRef } from './agent-device-files';
import { formatLocalTime } from '@/lib/local-time';
import { AgentPermissionRequest } from './agent-permission-request';
import { AgentDirectoryApproval } from './agent-directory-approval';
import { ownerPendingDirectories } from './agent-decision-receipt';
import { AgentAttachments } from './agent-attachments';
import { AgentPermissionRecords, permissionIsAutomaticallyReviewed } from './agent-permission-records';
import { AgentFileScope } from './agent-file-scope';
import { AgentBackgroundTasks } from './agent-background-tasks';
import { AgentTaskStatusBar } from './agent-task-status-bar';
import { AgentDetailsSheet } from './agent-details-sheet';
import { AgentComposerTools } from './agent-composer-tools';
import { AgentComposerMenu } from './agent-composer-menu';
import { AgentComposerStatus } from './agent-composer-status';
import { AgentOwnerQuestion } from './agent-owner-question';
import { permissionToolLabel, permissionOperationLabel } from './agent-permission-labels';
import { taskIsEnded, useAiAgentSubagents } from './use-ai-agent-subagents';
import type { AiAgentSubAgentSummary, AiAgentSubAgentTask } from '@/services/types';
import type { InteractiveCommandContext } from './agent-interactive-command';

/** Subagents waiting for the owner's approval or answer, shown above the main composer. */
export function AgentSubagentApprovalNotice({ agents }: {
    agents: Pick<ReturnType<typeof useAiAgentSubagents>, 'subagents' | 'open'>;
}) {
    const { t } = useTranslation();
    const waiting = agents.subagents.filter(subagent => subagent.pending_approval || subagent.pending_question);
    if (waiting.length === 0) return null;
    return <div role="status" className="flex min-w-0 shrink-0 flex-wrap items-center gap-2 rounded-md border border-amber-500/50 bg-amber-500/5 p-2 text-sm">
        <span className="flex items-center gap-2"><ClipboardList className="h-4 w-4 shrink-0" aria-hidden="true" />
            {t('pages.aiAgent.subagents.approvalCount', { count: waiting.length })}</span>
        {waiting.map(subagent => <Button key={subagent.subagent_id} type="button" size="sm" variant="outline"
            className="h-auto max-w-full whitespace-normal break-words text-left"
            onClick={() => agents.open(subagent)}>
            {t('pages.aiAgent.subagents.viewApproval', { name: subagent.name })}
        </Button>)}
    </div>;
}

export type AgentSubagentPanel = 'details' | 'capabilities' | 'context' | 'attachments' | 'directories' | 'permissions' | 'tasks';

export function AgentSubagentMenu({ onSelect, onDeviceSettings, onApprovalSettings }: {
    onSelect: (panel: AgentSubagentPanel) => void; onDeviceSettings?: () => void; onApprovalSettings?: () => void;
}) {
    const { t } = useTranslation();
    return <AgentComposerMenu sections={[
        { label: t('pages.aiAgent.workspace.resources'), actions: [
            { label: t('pages.aiAgent.attachments.title'), icon: Paperclip, onSelect: () => onSelect('attachments') },
            { label: t('pages.aiAgent.contextTitle'), icon: Layers, onSelect: () => onSelect('context') },
            { label: t('pages.aiAgent.directories.title'), icon: FolderKey, onSelect: () => onSelect('directories') },
        ] },
        { label: t('pages.aiAgent.workspace.manage'), actions: [
            { label: t('pages.aiAgent.tasks.title'), icon: ListTodo, onSelect: () => onSelect('tasks') },
            { label: t('pages.aiAgent.permissionHistory'), icon: ShieldCheck, onSelect: () => onSelect('permissions') },
            ...(onApprovalSettings ? [{ label: t('pages.aiAgent.autoApprovalTitle'), icon: Bot, onSelect: onApprovalSettings }] : []),
            ...(onDeviceSettings ? [{ label: t('pages.aiAgent.workspace.deviceSettings'), onSelect: onDeviceSettings }] : []),
        ] },
        { label: t('pages.aiAgent.workspace.troubleshoot'), actions: [
            { label: t('pages.aiAgent.workspace.details'), icon: ListTree, onSelect: () => onSelect('details') },
            { label: t('pages.aiAgent.workspace.capabilities'), onSelect: () => onSelect('capabilities') },
        ] },
    ]} />;
}

function AgentSubagentTask({ task, disabled, onCancel }: {
    task: AiAgentSubAgentTask; disabled: boolean; onCancel: (task: AiAgentSubAgentTask) => void;
}) {
    const { t } = useTranslation();
    return <li className="space-y-1 rounded-md border p-2">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
            <span className="min-w-0 flex-1 break-words text-sm font-medium"><SecretText text={task.title} /></span>
            <Badge variant={taskIsEnded(task) ? 'outline' : 'secondary'}>{t(`pages.aiAgent.subagents.taskStates.${task.state}`)}</Badge>
            {!taskIsEnded(task) && <Button type="button" size="sm" variant="ghost" disabled={disabled}
                onClick={() => onCancel(task)}>{t('pages.aiAgent.subagents.cancelTask')}</Button>}
        </div>
        <Disclosure title={t('pages.aiAgent.subagents.taskDetails')} summaryClassName="text-xs text-muted-foreground">
            <p className="mt-1 whitespace-pre-wrap break-words text-sm"><SecretText text={task.details} /></p>
            {task.acceptance_criteria.length > 0 && <ul className="mt-1 list-disc space-y-1 pl-5 text-xs text-muted-foreground">
                {task.acceptance_criteria.map((criterion, index) => <li key={index}>{criterion}</li>)}
            </ul>}
        </Disclosure>
        {task.result && <MarkdownContent disableLinks>{task.result.summary}</MarkdownContent>}
        <p className="text-xs text-muted-foreground">{formatLocalTime(task.updated_at)}</p>
    </li>;
}

export function AgentSubagents({ agents, connected, canDecide, interactive, exportBackup, viewChanges, panel: externalPanel,
    onPanelChange, deskId, sessionTargetId, capabilityList, onDeviceSettings, onApprovalSettings, focusPermissionId,
    defaultDeviceRef, onOpenDeviceFile }: {
    agents: ReturnType<typeof useAiAgentSubagents>; connected: boolean; canDecide: boolean;
    interactive?: Omit<InteractiveCommandContext, 'runId'>;
    exportBackup?: (session: string, id: string) => Promise<void>;
    /** Opens a device backup record of the child's durable session. */
    viewChanges?: (session: string, id: string) => void;
    panel?: AgentSubagentPanel | null; onPanelChange?: (panel: AgentSubagentPanel | null) => void;
    deskId?: string; sessionTargetId?: string | null;
    capabilityList?: ReactNode;
    onDeviceSettings?: () => void; onApprovalSettings?: () => void;
    focusPermissionId?: string;
    defaultDeviceRef?: string | null;
    onOpenDeviceFile?: (target: DeviceFileLinkTarget) => void;
}) {
    const { t } = useTranslation();
    const [localPanel, setLocalPanel] = useState<AgentSubagentPanel | null>(null);
    const [deleting, setDeleting] = useState(false);
    const panel = externalPanel === undefined ? localPanel : externalPanel;
    const setPanel = onPanelChange ?? setLocalPanel;
    const subagent = agents.selected;
    useEffect(() => { setLocalPanel(null); setDeleting(false); }, [subagent?.subagent_id]);
    const child = agents.detail;
    const { scrollRef, contentRef, onScroll, showJumpToLatest, jumpToLatest } = useFollowLatest(true, child?.sessionId ?? subagent?.child_session_id ?? '');
    const focusedPermission = useRef<string | undefined>(undefined);
    useEffect(() => {
        if (!focusPermissionId || focusedPermission.current === focusPermissionId) return;
        const card = [...(contentRef.current?.querySelectorAll<HTMLElement>('[data-permission-id]') ?? [])]
            .find(element => element.dataset.permissionId === focusPermissionId);
        if (card) {
            focusedPermission.current = focusPermissionId;
            card.scrollIntoView?.({ block: 'center' });
            card.focus({ preventScroll: true });
        }
    }, [child?.sessionId, child?.permissionRequests, contentRef, focusPermissionId]);
    if (!subagent) return null;
    const controlsDisabled = !canDecide || !connected || agents.updating;
    const automaticApproval = child?.approvalDelegation?.status === 'active';
    const pendingDirectories = ownerPendingDirectories(child?.fileScope?.directories ?? [], child?.decisionPause, automaticApproval);
    const pendingPermissions = child?.permissionRequests?.filter(request => ['pending', 'needs_revalidation'].includes(request.state)
        && !permissionIsAutomaticallyReviewed(request, automaticApproval)) ?? [];
    const question = child?.decisionPause?.ownerQuestion;
    const runningTaskCount = [...(child?.commandTasks ?? []), ...(child?.backgroundTasks ?? [])]
        .filter(work => ['running', 'cancel_requested', 'outcome_unknown'].includes(work.state)).length;
    const jumpToPending = (id?: string) => {
        const target = id ? contentRef.current?.querySelector<HTMLElement>(`[id="agent-directory-${id}"]`)
            : contentRef.current?.querySelector<HTMLElement>('[data-agent-pending]');
        target?.scrollIntoView({ block: 'center', behavior: 'smooth' }); target?.focus({ preventScroll: true });
    };
    const cancelTask = (task: AiAgentSubAgentTask) => { void agents.cancelTask(task); };
    const detailsContent = () => <div className="space-y-4">
        <p className="text-sm font-medium">{subagent.name}</p>
        {(subagent.active_turn || subagent.waiting_device_ref) && <div className="flex flex-wrap gap-2">
            {subagent.active_turn && <Badge variant="secondary">{t('pages.aiAgent.subagents.activeTurn')}</Badge>}
            {subagent.waiting_device_ref && <Badge variant="outline">{t('pages.aiAgent.subagents.waitingDevice', { device: subagent.waiting_device_ref })}</Badge>}
        </div>}
        <p className="break-words text-xs text-muted-foreground">{subagent.device_refs?.length
            ? subagent.device_refs.join(' · ') : t('pages.aiAgent.subagents.allDevices')}</p>
        <p className="text-xs text-muted-foreground">{formatLocalTime(subagent.created_at)}</p>
        {!!child?.capabilityGrants?.length && <Disclosure title={t('pages.aiAgent.grantTitle')} summaryClassName="text-sm">
            {child.capabilityGrants.map(grant => <div key={grant.grantId} className="mt-2 space-y-2 rounded-md border p-2">
                <p className="break-all text-xs">{grant.grantId}</p>
                <p className="break-words text-xs">{permissionToolLabel(t, grant.toolName)} · {grant.operationScope.map(value => permissionOperationLabel(t, value, grant.toolName)).join(', ')}</p>
                {grant.revokedAtUnixMs == null && <Button type="button" size="sm" variant="outline"
                    disabled={controlsDisabled} onClick={() => void agents.revokeGrant(grant.grantId)}>{t('pages.aiAgent.grantRevoke')}</Button>}
            </div>)}
        </Disclosure>}
        <Button type="button" variant="outline" disabled={agents.detailLoading} onClick={agents.refresh}>{t('common.refresh')}</Button>
    </div>;
    return <div className="flex min-h-0 flex-1 flex-col gap-2">
        {(pendingDirectories.length + pendingPermissions.length > 0 || runningTaskCount > 0) && <div className="flex shrink-0 flex-wrap gap-2 text-xs">
            {pendingDirectories.length + pendingPermissions.length > 0 && <Button type="button" size="sm" variant="outline" className="border-amber-500/50"
                onClick={() => jumpToPending()}>{t('pages.aiAgent.workspace.pendingCount', { count: pendingDirectories.length + pendingPermissions.length })}</Button>}
            {runningTaskCount > 0 && <Button type="button" size="sm" variant="ghost" onClick={() => setPanel('tasks')}>
                {t('pages.aiAgent.tasks.title')} ({runningTaskCount})</Button>}
        </div>}
        <div className="relative min-h-0 flex-1">
            <div ref={scrollRef} onScroll={onScroll} className="agent-scrollbar h-full overflow-y-auto overscroll-contain [overflow-wrap:anywhere]">
                <div ref={contentRef} className="mx-auto w-full max-w-[840px] space-y-4 pb-4">
                    {agents.error && <p role="alert" className="text-sm text-destructive">{agents.error}</p>}
                    {agents.detailLoading && !child && <p role="status" className="text-sm text-muted-foreground">{t('pages.aiAgent.subagents.loading')}</p>}
                    <Disclosure title={t('pages.aiAgent.subagents.tasks', { count: subagent.unfinished_tasks })} defaultOpen summaryClassName="text-sm font-medium">
                        {agents.tasks.length === 0 ? <p className="mt-2 text-sm text-muted-foreground">{t('pages.aiAgent.subagents.noTasks')}</p>
                            : <ol className="mt-2 space-y-2">{agents.tasks.map(task => <AgentSubagentTask key={task.task_id} task={task}
                                disabled={controlsDisabled} onCancel={cancelTask} />)}</ol>}
                        {agents.hasMoreTasks && <Button type="button" size="sm" variant="ghost" className="mt-2" disabled={agents.tasksLoading}
                            onClick={() => void agents.loadMoreTasks()}>{t('pages.aiAgent.subagents.earlierTasks')}</Button>}
                    </Disclosure>
                    {child && <>
                        {agents.hasMoreMessages && <Button type="button" size="sm" variant="ghost" disabled={agents.historyLoading}
                            onClick={() => void agents.loadOlderMessages()}>{t('pages.aiAgent.loadEarlierMessages')}</Button>}
                        <AgentTranscript sessionId={child.sessionId} messages={agents.childMessages} tools={agents.childTools}
                            running={child.active} evidence={child.visualEvidence ?? []} notices={child.contextNotices ?? []}
                            deviceAliases={child.deviceAliases}
                            fileScope={child.fileScope}
                            defaultDeviceRef={deriveDefaultDeviceRef({
                                deviceAliases: child.deviceAliases,
                                subagentDeviceRefs: subagent.device_refs,
                                selectedDeviceIds: defaultDeviceRef ? [defaultDeviceRef] : undefined,
                            })}
                            onOpenDeviceFile={onOpenDeviceFile}
                            exportBackup={exportBackup && child.sessionId ? id => exportBackup(child.sessionId!, id) : undefined}
                            viewChanges={viewChanges && child.sessionId ? id => viewChanges(child.sessionId!, id) : undefined} />
                        {question && child.sessionId && <AgentOwnerQuestion key={question.waitId} session={child.sessionId}
                            wait={question} refresh={agents.refresh} />}
                        {pendingDirectories.map(directory => <div key={`${child.sessionId}:${directory.requestId}`} data-agent-pending tabIndex={-1}>
                            <AgentDirectoryApproval directory={directory} revision={child.fileScope!.revision}
                                disabled={!canDecide || !connected || child.active}
                                busy={agents.updating} onUpdate={agents.updateDirectory} />
                        </div>)}
                        <div data-agent-pending={pendingPermissions.length > 0 ? '' : undefined} tabIndex={-1}>
                        <AgentPermissionRecords approvalRecords={<ApprovalReviews session={child.sessionId} open={panel === 'permissions'} includeChildren={false}/>} key={child.sessionId} requests={child.permissionRequests ?? []} automaticApproval={automaticApproval}
                            open={panel === 'permissions'} onOpenChange={open => setPanel(open ? 'permissions' : null)}
                            decisions={{
                                canDecide: permission => canDecide && permission.inputRevision === child.inputRevision,
                                disabled: !connected || child.active || agents.updating,
                                onDecide: agents.decidePermission,
                            }}>
                            {permission => <div key={`${child.sessionId}:${permission.requestId}:${permission.inputRevision}`}
                                data-permission-id={permission.requestId} tabIndex={-1}><AgentPermissionRequest
                                request={permission} canDecide={canDecide && permission.inputRevision === child.inputRevision}
                                disabled={!connected || child.active || agents.updating} busy={agents.updating} waitingForTurn={child.active}
                                interactive={interactive ? { ...interactive, runId: child.sessionId } : undefined} onDecide={agents.decidePermission} /></div>}
                        </AgentPermissionRecords>
                        </div>
                        {child.terminalError && <p role="alert" className="text-sm text-destructive">{child.terminalError.message}</p>}
                    </>}
                </div>
            </div>
            {showJumpToLatest && <Button type="button" variant="outline" size="icon" onClick={jumpToLatest}
                className="agent-jump-action absolute bottom-3 right-3 rounded-full bg-background shadow-md"
                aria-label={t('pages.aiAgent.scrollToLatest')}><ArrowDown className="h-4 w-4" /></Button>}
        </div>
        {!!child?.taskStatusProjection?.items.length && (
            <AgentTaskStatusBar projection={child.taskStatusProjection} />
        )}
        <div className="agent-composer mx-auto flex w-full max-w-[840px] shrink-0 flex-wrap items-center justify-between gap-2 rounded-xl border bg-background p-3 shadow-sm">
            <div className="flex min-w-0 flex-wrap items-center gap-1">
                <AgentSubagentMenu onSelect={setPanel} onDeviceSettings={onDeviceSettings} onApprovalSettings={onApprovalSettings} />
                {automaticApproval && <AgentComposerStatus automaticApproval onApprovalSettings={onApprovalSettings} />}
                <AgentComposerTools meter={<AgentContextMeter usage={child?.contextUsage ?? null} draft="" />}
                    onDetails={() => setPanel('details')} onPermissionHistory={() => setPanel('permissions')}
                    onDirectories={() => setPanel('directories')} onTasks={() => setPanel('tasks')} runningTaskCount={runningTaskCount} />
            </div>
            <Button type="button" variant="outline" disabled={controlsDisabled} onClick={() => setDeleting(true)}>
                <Trash2 className="mr-2 h-4 w-4" aria-hidden="true" />{t('pages.aiAgent.subagents.delete')}
            </Button>
        </div>
        <AlertDialog open={deleting} onOpenChange={setDeleting}>
            <AlertDialogContent>
                <AlertDialogHeader>
                    <AlertDialogTitle>{t('pages.aiAgent.subagents.deleteTitle', { name: subagent.name })}</AlertDialogTitle>
                    <AlertDialogDescription>{t('pages.aiAgent.subagents.deleteDescription')}</AlertDialogDescription>
                </AlertDialogHeader>
                <AlertDialogFooter>
                    <AlertDialogCancel>{t('common.cancel')}</AlertDialogCancel>
                    <AlertDialogAction disabled={controlsDisabled} onClick={() => { void agents.deleteSubagent(); }}>
                        {t('pages.aiAgent.subagents.delete')}
                    </AlertDialogAction>
                </AlertDialogFooter>
            </AlertDialogContent>
        </AlertDialog>
        <AgentDetailsSheet panel={panel === 'details' || panel === 'context' || panel === 'capabilities' ? panel : null}
            onPanelChange={next => setPanel(next === 'details' || next === 'context' || next === 'capabilities' ? next : null)} sections={{ details: detailsContent, ...(capabilityList ? { capabilities: () => capabilityList } : {}), context: () => child ? <div className="space-y-3">
                        {!!child.contextAttachments?.length && <Disclosure title={t('pages.aiAgent.attachmentTitle')} defaultOpen summaryClassName="text-sm">
                            {child.contextAttachments.map(attachment => <div key={`${child.sessionId}:${attachment.id}`} className="mt-2 space-y-1 rounded-md border p-2">
                                <p className="break-words text-xs">{attachment.displaySummary}</p>
                                <p className="text-xs text-muted-foreground">{attachment.providerId} · {attachment.kind}</p>
                                <Badge variant={attachment.state === 'active' ? 'secondary' : 'outline'}>
                                    {attachment.state === 'active' ? t('pages.aiAgent.attachmentActive')
                                        : t('pages.aiAgent.attachmentStale', { reason: attachment.staleReason ?? attachment.state })}
                                </Badge>
                            </div>)}
                        </Disclosure>}
            {!child.contextAttachments?.length && <p className="text-sm text-muted-foreground">{t('pages.aiAgent.contextEmpty')}</p>}
        </div> : null }} />
        {child && <>
            <AgentAttachments key={`attachments:${child.sessionId}`} sessionId={child.sessionId} open={panel === 'attachments'}
                onOpenChange={open => setPanel(open ? 'attachments' : null)} showTrigger={false} />
            <AgentFileScope key={`directories:${child.sessionId}`} scope={child.fileScope ?? { revision: 0, directories: [] }} automaticApproval={automaticApproval} decisionPause={child.decisionPause}
                deskId={deskId} sessionTargetId={sessionTargetId} open={panel === 'directories'}
                onOpenChange={open => setPanel(open ? 'directories' : null)}
                disabled={controlsDisabled} selectionDisabled={child.active}
                onUpdate={agents.updateDirectory} showPendingActions={false} onPendingJump={jumpToPending} />
            <AgentBackgroundTasks key={`tasks:${child.sessionId}`} open={panel === 'tasks'}
                onOpenChange={open => setPanel(open ? 'tasks' : null)} commands={child.commandTasks ?? []}
                providers={child.backgroundTasks ?? []} tools={agents.childTools} connected={canDecide && connected}
                canCancelProvider={canDecide && connected} cancelling={agents.updating ? 'busy' : null}
                onCancel={async (kind, id) => {
                    if (!await (kind === 'command' ? agents.cancelCommandTask(id) : agents.cancelProviderTask(id))) throw new Error('Cancellation failed');
                }} />
        </>}
    </div>;
}

/** One tab per subagent: name, unfinished tasks, pending approval or question, unread results. */
export function AgentConversationTabs({ agents, mainNeedsApproval = false }: {
    agents: Pick<ReturnType<typeof useAiAgentSubagents>, 'subagents' | 'selected' | 'open' | 'close'>;
    mainNeedsApproval?: boolean;
}) {
    const { t } = useTranslation();
    const needsOwner = (subagent: AiAgentSubAgentSummary) => subagent.pending_approval || subagent.pending_question;
    const subagents = [...agents.subagents].sort((a, b) => Number(needsOwner(b)) - Number(needsOwner(a))
        || a.created_at.localeCompare(b.created_at) || a.subagent_id.localeCompare(b.subagent_id));
    const viewport = useRef<HTMLDivElement>(null);
    const [scroll, setScroll] = useState({ previous: false, next: false });
    const revealSelected = useCallback(() => {
        const element = viewport.current;
        const selected = element?.querySelector<HTMLElement>('[aria-selected="true"]');
        if (!element || !selected) return;
        selected.scrollIntoView?.({ block: 'nearest', inline: selected.offsetWidth > element.clientWidth ? 'start' : 'nearest' });
    }, []);
    const measure = useCallback(() => {
        const element = viewport.current;
        if (!element) return;
        const previous = element.scrollLeft > 1;
        const next = element.scrollLeft + element.clientWidth < element.scrollWidth - 1;
        setScroll(current => current.previous === previous && current.next === next ? current : { previous, next });
    }, []);
    const hasTabs = subagents.length > 0;
    const order = subagents.map(subagent => subagent.subagent_id).join('|');
    const layout = subagents.map(subagent => `${subagent.subagent_id}:${subagent.name}:${subagent.unfinished_tasks}:${needsOwner(subagent)}:${subagent.active_turn}:${subagent.waiting_device_ref ?? ''}`).join('|');
    const selectedId = agents.selected?.subagent_id;
    useEffect(() => {
        const element = viewport.current;
        if (!element) return;
        measure();
        const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(() => { revealSelected(); measure(); });
        observer?.observe(element);
        element.querySelectorAll('[role="tab"]').forEach(tab => observer?.observe(tab));
        window.addEventListener('resize', measure);
        const wheel = (event: WheelEvent) => {
            if (Math.abs(event.deltaY) <= Math.abs(event.deltaX) || event.shiftKey) return;
            const next = Math.max(0, Math.min(element.scrollWidth - element.clientWidth, element.scrollLeft + event.deltaY));
            if (next === element.scrollLeft) return;
            event.preventDefault(); element.scrollLeft = next; measure();
        };
        element.addEventListener('wheel', wheel, { passive: false });
        return () => { observer?.disconnect(); window.removeEventListener('resize', measure); element.removeEventListener('wheel', wheel); };
    }, [hasTabs, layout, measure, revealSelected]);
    useEffect(() => {
        revealSelected(); measure();
    }, [selectedId, order, measure, revealSelected]);
    const move = (direction: number) => {
        const element = viewport.current;
        if (!element) return;
        const reducedMotion = window.matchMedia?.('(prefers-reduced-motion: reduce)').matches;
        element.scrollBy({ left: direction * Math.max(80, element.clientWidth * 0.8), behavior: reducedMotion ? 'auto' : 'smooth' });
    };
    if (!hasTabs) return null;
    return <div role="tablist" onKeyDown={event => {
        if (!(event.target instanceof HTMLElement) || event.target.getAttribute('role') !== 'tab'
            || !['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
        const tabs = Array.from(event.currentTarget.querySelectorAll<HTMLButtonElement>('[role="tab"]'));
        const index = tabs.indexOf(document.activeElement as HTMLButtonElement);
        const next = event.key === 'Home' ? 0 : event.key === 'End' ? tabs.length - 1
            : (Math.max(index, 0) + (event.key === 'ArrowRight' ? 1 : -1) + tabs.length) % tabs.length;
        event.preventDefault(); tabs[next]?.focus(); tabs[next]?.scrollIntoView?.({ block: 'nearest', inline: 'nearest' }); tabs[next]?.click();
    }} aria-label={t('pages.aiAgent.subagents.conversationTabs')}
        className="agent-conversation-tabs flex w-full max-w-full min-w-0 shrink-0 items-center gap-1 border-t pt-2">
        <Button type="button" role="tab" id="agent-tab-main" aria-controls="agent-main-panel"
            aria-selected={!agents.selected} tabIndex={agents.selected ? -1 : 0} variant={!agents.selected ? 'secondary' : 'ghost'}
            className="max-w-28 shrink-0" onClick={agents.close}>
            <span className={`min-w-0 truncate${mainNeedsApproval ? ' agent-approval-tab-title' : ''}`}
                data-approval-pending={mainNeedsApproval || undefined}>{t('pages.aiAgent.subagents.mainConversation')}</span>
            {mainNeedsApproval && <span className="sr-only">{t('pages.aiAgent.subagents.pendingApproval')}</span>}
        </Button>
        {(scroll.previous || scroll.next) && <Button type="button" variant="ghost" size="icon" className="agent-tab-scroll-button h-8 w-8 shrink-0"
            aria-label={t('pages.aiAgent.subagents.scrollPrevious')} disabled={!scroll.previous} onClick={() => move(-1)}>
            <ChevronLeft className="h-4 w-4" aria-hidden="true" />
        </Button>}
        <div ref={viewport} data-testid="agent-tab-viewport" onScroll={measure}
            className="agent-scrollbar flex min-w-0 flex-1 items-center gap-1 overflow-x-auto pb-1">
        {subagents.map(subagent => <Button key={subagent.subagent_id} type="button" role="tab" id={`agent-tab-${subagent.subagent_id}`}
            aria-controls="agent-child-panel" aria-selected={selectedId === subagent.subagent_id}
            tabIndex={selectedId === subagent.subagent_id ? 0 : -1}
            variant={selectedId === subagent.subagent_id ? 'secondary' : 'ghost'} className="h-auto max-w-64 shrink-0 gap-2"
            onClick={() => agents.open(subagent)}>
            <Bot className="h-4 w-4 shrink-0" aria-hidden="true" />
            <span className={`min-w-0 truncate${needsOwner(subagent) ? ' agent-approval-tab-title' : ''}`}
                data-approval-pending={needsOwner(subagent) || undefined}>{subagent.name}</span>
            {needsOwner(subagent) && <span className="sr-only">{t(subagent.pending_question
                ? 'pages.aiAgent.subagents.pendingQuestion' : 'pages.aiAgent.subagents.pendingApproval')}</span>}
            {subagent.unfinished_tasks > 0 && <Badge variant="outline">{subagent.unfinished_tasks}</Badge>}
            {!needsOwner(subagent) && subagent.waiting_device_ref && <Badge variant="outline" aria-label={t('pages.aiAgent.subagents.waitingDevice', { device: subagent.waiting_device_ref })} className="max-w-28 truncate">{subagent.waiting_device_ref}</Badge>}
            {!needsOwner(subagent) && !subagent.waiting_device_ref && subagent.active_turn && <span aria-label={t('pages.aiAgent.subagents.activeTurn')} className="h-2 w-2 shrink-0 rounded-full bg-emerald-500" />}
            {subagent.unread_tasks > 0 && <span aria-label={t('pages.aiAgent.subagents.unread')} className="h-2 w-2 shrink-0 rounded-full bg-primary" />}
        </Button>)}
        </div>
        {(scroll.previous || scroll.next) && <Button type="button" variant="ghost" size="icon" className="agent-tab-scroll-button h-8 w-8 shrink-0"
            aria-label={t('pages.aiAgent.subagents.scrollNext')} disabled={!scroll.next} onClick={() => move(1)}>
            <ChevronRight className="h-4 w-4" aria-hidden="true" />
        </Button>}
        <DropdownMenu><DropdownMenuTrigger asChild>
            <Button type="button" variant="ghost" size="icon" className="h-9 w-9 shrink-0" aria-label={t('pages.aiAgent.subagents.switchConversation')}>
                <ListFilter className="h-4 w-4" aria-hidden="true" />
            </Button>
        </DropdownMenuTrigger><DropdownMenuContent align="end" className="max-h-80 max-w-[calc(100vw-2rem)] overflow-y-auto">
            <DropdownMenuItem onSelect={agents.close}>{t('pages.aiAgent.subagents.mainConversation')}</DropdownMenuItem>
            {subagents.map(subagent => <DropdownMenuItem key={subagent.subagent_id} onSelect={() => agents.open(subagent)}>
                <span className={needsOwner(subagent) ? 'agent-approval-tab-title' : undefined}>{subagent.name}</span>
                <span className="ml-auto pl-2 text-xs text-muted-foreground">{t('pages.aiAgent.subagents.unfinished', { count: subagent.unfinished_tasks })}</span>
            </DropdownMenuItem>)}
        </DropdownMenuContent></DropdownMenu>
    </div>;
}
