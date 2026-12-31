import { AgentOpenUI } from './agent-openui';
import { AgentOwnerQuestion } from './agent-owner-question';
import { useOptionalDeviceTarget } from './device-target-context';
import { readAgentDraft, writeAgentDraft } from './agent-draft';
import { nextSecretKey, referencedSecretValues, rememberedSecretValues, rememberSecretValues, secretKeysIn, secretMarker,
    serializeSecretTexts, stripUnknownSecretMarkers } from '@/lib/agent-secret-text';
import { insertAtSelection, SecretInsertButton, useAgentSecretsAvailable } from './agent-secret-input';
import { AgentSecrets } from './agent-secrets';
import { resolveAgentReadinessBlocked, useAgentReadiness } from './agent-model-readiness';
import { devicePath } from './device-target-paths';
import { AgentGoalProposalControls } from './agent-goal-proposal-controls';
import { ApprovalReviews, useOwnApprovalAccess } from '@/features/approval/reviews';
import { AgentGoalPanel, goalPlanningAction } from './agent-goal-panel';
import { AgentConversationMessages } from './agent-conversation-messages';
import { AgentConversationHistory } from './agent-conversation-history';
import { useAgentInputMode } from './agent-input-steering';
import { AgentDeliveryCheck } from './agent-delivery-check';
import { AgentQueuedMessages } from './agent-queued-messages';
import { AgentCapabilityGrants } from './agent-capability-grants';
import { AgentAttachments } from './agent-attachments';
import { AgentComposerInput } from './agent-composer-input';
import {
    AgentSelectedSkillChips, AgentSlashSkillPopover, addSelectedSkill, buildExplicitSkills,
    effectiveQuestionForSkills, filterInvocableSkills, matchSlashQuery, removeSlashQuery, type SelectedSkillDraft,
} from './agent-composer-skills';
import { useInvocableSkills } from './use-invocable-skills';
import { AgentComposerUploads } from './agent-composer-uploads';
import { useAgentUploads } from './use-agent-uploads';
import { isImageFile } from './agent-image-normalize';
import { AgentComposerDeviceUploads } from './agent-composer-device-uploads';
import {
    AgentDeviceUploadHost,
    shouldRouteFileToDevice,
    useAgentDeviceUploads,
} from './use-agent-device-uploads';
import { supportsFileTransfer } from './file-transfer-support';
import { AgentObservationResult } from './agent-observation-result';
import { StreamingReasoningPreview } from './agent-reasoning';
import { useFollowLatest } from '@/hooks/use-follow-latest';
import './agent-responsive.css';
import { AgentSchedules } from './agent-schedules';
import { AgentDocumentPreviews } from './agent-document-preview';
import { AgentBackgroundTasks } from './agent-background-tasks';
import { AgentRunningCommands } from './agent-running-commands';
import { AgentTaskStatusBar } from './agent-task-status-bar';
import {
    stripSecretPlaceholders,
    type IncomingAgentHandoff,
} from './desktop-assistance/annotation-state';
import { AgentSubagentApprovalNotice, AgentSubagents, AgentConversationTabs, type AgentSubagentPanel } from './agent-subagents';
import { AgentStopConfirmation } from './agent-stop-confirmation';
import { AgentComposerActions } from './agent-composer-actions';
import { AgentRequestDevices, useConversationRequestDevices } from './agent-request-devices';
import { deriveDefaultDeviceRef } from './agent-device-files';
import { AgentFilePreviewHost, useAgentFilePreview } from './agent-file-preview';
import { AgentIssueSources } from './agent-issue-sources';
import type { IssueSelection, ObjectRef } from '@/services/types';
import { AgentAutomaticApproval } from './agent-automatic-approval';
import { useAgentApprovalMode } from './agent-approval-mode';
import { useAiAgentSubagents } from './use-ai-agent-subagents';
import { ScheduleProposalCards } from '@/features/schedules/proposal-card';
import { PeriodicResumeReceipts } from '@/features/schedules/periodic-receipt';
import { pendingSkillProposalCount, SkillProposalCards } from './agent-skill-proposal-card';
import { ownerPendingDirectories } from './agent-decision-receipt';
import { AgentContextMeter } from './agent-context-meter';
import { AgentDirectoryApproval } from './agent-directory-approval';
import { AgentFileScope, type AgentDirectoryOperation } from './agent-file-scope';
import { AgentConnectionIcon } from './agent-connection-icon';
import { exportDeviceFileRecovery } from '@/services/clients';
import { FileRecoverySettings } from '@/features/settings/file-recovery-settings';
import { FileRecoveryRecordDetail, remoteRecordRequests, saveRecoveryPackage } from '@/features/settings/file-recovery-record';
import { AgentPermissionRequest } from './agent-permission-request';
import { AgentPermissionRecords, permissionIsAutomaticallyReviewed } from './agent-permission-records';
import { AgentHistory } from './agent-history';
import { AgentComposerMenu, type AgentMenuSection } from './agent-composer-menu';
import { AgentComposerStatus } from './agent-composer-status';
import { Sheet, SheetContent, SheetHeader, SheetTitle } from '@/components/ui/sheet';
import { capabilityDescriptionKey } from './agent-capability-copy';
import { type FormEvent, type MouseEvent, useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from 'react';
import { Link, useHref, useLocation, useNavigate, useSearchParams } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import { BookOpen, Bot, Check, ArrowDown, ArrowLeft, CalendarClock, Eye, FolderKey, HardDriveUpload, KeyRound, ListTodo, ListTree, LoaderCircle, Monitor, Paperclip, RefreshCw, Settings2, ShieldCheck, SlidersHorizontal, X } from 'lucide-react';

import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Skeleton } from '@/components/ui/skeleton';
import { MarkdownContent } from '@/components/markdown-content';
import { useGetModelProvider } from '@/services/hooks/modelProviderController/useGetModelProvider';
import { useGetCurrentUser } from '@/services/hooks/userController/useGetCurrentUser';
import { useQueryServerInfo } from '@/services/hooks/systemController/useQueryServerInfo';
import { useRestrictedSession } from './restricted-session';
import { useDeskSignaling } from './use-desk-signaling';
import { isAiAgentEnabled } from './ai-agent-switch';
import {
    type ObservationEntry,
    type OwnerSelectableWindow,
    type SelectableApplication,
    type ObservationRoot,
    ownerSelectableWindows,
    useAiAgentObservation,
} from './use-ai-agent-observation';
import { useAiAgentChat } from './use-ai-agent-chat';
import { fetchGoalBudgetPolicy, type GoalBudgetPolicy } from './goal-budget-policy';
import { SessionTargetDialog } from './session-target-selection';
import { useAiAgentCapabilities } from './use-ai-agent-capabilities';
import { AgentCapabilityList } from './agent-capability-list';
import { AgentDetailsSheet, type AgentPanelId } from './agent-details-sheet';
import { requiresBrowserRemoteTakeover } from './ai-agent-browser-takeover';
import { useConfirmExec } from '../exec/use-confirm-exec';
import { ExecLifecycle } from '../exec/exec-lifecycle';
import {
    type AiAgentFeatureProfile,
    hasAiAgentBrowserEntry,
} from './ai-agent-features';
import { AgentFailedRequests } from './agent-failed-requests';

const CURRENT_SCREEN_CAPABILITY_ID = 'desktop.capture.screen';

function StreamingPartialPreview({ text }: { text: string }) {
    const deferred = useDeferredValue(text);
    const rendered = deferred || text;
    if (!rendered) return null;
    return (
        <MarkdownContent disableLinks className="w-full max-w-full rounded-lg bg-muted px-3 py-2 text-sm sm:max-w-[90%]">
            {rendered}
        </MarkdownContent>
    );
}

function GoalLimitsSummary({
    policy,
}: {
    policy: GoalBudgetPolicy;
}) {
    const { t } = useTranslation();
    const items = [
        ['goalBudgetActiveHours', policy.limits.activeTimeMs, 3_600_000],
        ['goalBudgetDeadlineDays', policy.limits.deadlineMs, 86_400_000],
        ['goalBudgetTokens', policy.limits.modelTokens, 1],
        ['goalBudgetModelCalls', policy.limits.modelCalls, 1],
        ['goalBudgetToolCalls', policy.limits.toolCalls, 1],
        ['goalBudgetSlices', policy.limits.slices, 1],
        ['goalBudgetStalledSlices', policy.limits.stalledSlices, 1],
    ] as const;
    return <p className="mt-1 text-xs text-muted-foreground">{items.map(([label, value, scale]) =>
        `${t(`pages.aiAgent.${label}`)}: ${value === null ? t('pages.aiAgent.goalBudgetDisabled') : (value / scale).toLocaleString()}`,
    ).join(' · ')}</p>;
}

function ObservationCard({
    title,
    description,
    entry,
    onRefresh,
    disabled = false,
    windowCandidates = [],
    onAttachWindow,
    onDelayedRefresh,
    onCancelDelayed,
    remainingSeconds = 0,
    applications = [],
    onListApplications,
    onInspectApplication,
}: {
    title: string;
    description: string;
    entry: ObservationEntry;
    onRefresh: () => void;
    disabled?: boolean;
    windowCandidates?: OwnerSelectableWindow[];
    onAttachWindow?: (candidate: OwnerSelectableWindow) => void;
    onDelayedRefresh?: () => void;
    onCancelDelayed?: () => void;
    remainingSeconds?: number;
    applications?: SelectableApplication[];
    onListApplications?: () => void;
    onInspectApplication?: (root: ObservationRoot) => void;
}) {
    const { t } = useTranslation();
    const isPending = entry.phase === 'pending';
    const isScheduled = entry.phase === 'scheduled';
    const error = entry.outcome?.status === 'err' ? entry.outcome.data : null;

    return (
        <Card>
            <CardHeader>
                <div className="flex items-start justify-between gap-4">
                    <div>
                        <CardTitle className="flex items-center gap-2 text-base">
                            <Eye className="h-4 w-4" />
                            {title}
                        </CardTitle>
                        <CardDescription className="mt-1">{description}</CardDescription>
                    </div>
                    <Badge variant={entry.phase === 'ready' ? 'default' : 'outline'}>
                        {t(`pages.aiAgent.phase.${entry.phase}`)}
                    </Badge>
                </div>
            </CardHeader>
            <CardContent className="space-y-3">
                <Button variant="outline" size="sm" onClick={onRefresh} disabled={disabled || isPending || isScheduled}>
                    {isPending
                        ? <LoaderCircle className="mr-2 h-4 w-4 animate-spin" />
                        : <RefreshCw className="mr-2 h-4 w-4" />}
                    {t('pages.aiAgent.refresh')}
                </Button>
                {onDelayedRefresh && !isScheduled && (
                    <Button className="ml-2" variant="outline" size="sm" onClick={onDelayedRefresh} disabled={disabled || isPending}>
                        {t('pages.aiAgent.delayedObserve')}
                    </Button>
                )}
                {isScheduled && (
                    <div role="status" className="space-y-2 text-sm">
                        <p>{t('pages.aiAgent.observationCountdown', { count: remainingSeconds })}</p>
                        <Button variant="outline" size="sm" onClick={onCancelDelayed}>
                            {t('pages.aiAgent.cancelObservation')}
                        </Button>
                    </div>
                )}
                {onListApplications && (
                    <div className="space-y-2 rounded-md border p-3">
                        <Button variant="outline" size="sm" onClick={onListApplications} disabled={disabled || isPending || isScheduled}>
                            {t('pages.aiAgent.listApplications')}
                        </Button>
                        <p className="text-xs text-muted-foreground">{t('pages.aiAgent.applicationSelectionHint')}</p>
                        <div className="flex flex-wrap gap-2">
                            {applications.map((app) => <Button key={app.objectRef.token} variant="outline" size="sm"
                                disabled={disabled || isPending || isScheduled}
                                onClick={() => onInspectApplication?.(app.objectRef)}>
                                {app.name || t('pages.aiAgent.applicationUnnamed')}
                            </Button>)}
                        </div>
                    </div>
                )}
                {error && (
                    <Alert variant="destructive">
                        <AlertTitle>{error.kind}</AlertTitle>
                        <AlertDescription>{error.message}</AlertDescription>
                        {error.kind === 'permission_denied' && error.message.includes('allowlist') && (
                            <AlertDescription>{t('pages.aiAgent.applicationRestrictionHint')}</AlertDescription>
                        )}
                    </Alert>
                )}
                {windowCandidates.length > 0 && onAttachWindow && (
                    <div className="space-y-2 rounded-md border p-3">
                        <div>
                            <p className="text-sm font-medium">
                                {t('pages.aiAgent.windowSelectorTitle')}
                            </p>
                            <p className="text-xs text-muted-foreground">
                                {t('pages.aiAgent.windowSelectorDescription')}
                            </p>
                        </div>
                        <div className="flex flex-wrap gap-2">
                            {windowCandidates.map((candidate) => {
                                const label = candidate.title
                                    ?? t('pages.aiAgent.windowSelectorUntitled');
                                return (
                                    <Button
                                        key={candidate.objectRef.token}
                                        type="button"
                                        size="sm"
                                        variant="secondary"
                                        disabled={disabled}
                                        onClick={() => onAttachWindow(candidate)}
                                    >
                                        {label}
                                    </Button>
                                );
                            })}
                        </div>
                    </div>
                )}
                {entry.outcome?.status === 'ok' && (
                    <AgentObservationResult key={entry.requestId} data={entry.outcome.data} />
                )}
            </CardContent>
        </Card>
    );
}

export function AiAgentWorkspace({
    initialConversationId,
    deskId,
    stableDeviceId,
    personalScope,
    featureProfile,
    agentEnabled,
    backTo,
    terminal,
    incomingHandoff,
    onConsumeHandoff,
    inspectSessionRequest,
    onBackToCollaboration,
}: {
    initialConversationId?: string | null;
    deskId: string;
    stableDeviceId: string;
    personalScope?: string;
    featureProfile: AiAgentFeatureProfile;
    agentEnabled: boolean;
    backTo?: string;
    terminal?: {
        visible: boolean;
        targetId?: string;
        available: boolean;
        included: boolean;
        toggle: () => void;
        output: () => ObjectRef | undefined;
    };
    incomingHandoff?: IncomingAgentHandoff | null;
    onConsumeHandoff?: (handoffId: string) => void;
    inspectSessionRequest?: { sessionId: string; nonce: number } | null;
    onBackToCollaboration?: () => void;
}) {
    const { t } = useTranslation();
    const { i18n } = useTranslation();
    const hasDevice = Boolean(deskId);
    const { isConnected, subscribe, sendMessage } = useDeskSignaling({ usePrepared: hasDevice });
    const { entries, inspectSession, inspectUi, scheduleUi, cancelDelayedUi, remainingSeconds, applications, listApplications, applicationSelectionAvailable } = useAiAgentObservation({
        deskId,
        enabled: hasDevice && agentEnabled && isConnected,
        subscribe,
        sendMessage,
    });
    const navigate = useNavigate();
    const appRoot = useHref('/');
    // Replacing the terminal route disposes its PTY, even when the new page belongs to the same app.
    const openTab = (href: string) => { window.open(href, '_blank', 'noopener,noreferrer'); };
    const newTab = terminal ? {
        target: '_blank', rel: 'noopener noreferrer',
        onClick: (event: MouseEvent<HTMLAnchorElement>) => {
            // The Tauri opener plugin otherwise routes _blank anchor clicks to the system browser.
            event.preventDefault();
            openTab(event.currentTarget.href);
        },
    } : undefined;
    const openPage = (path: string) => {
        if (terminal) openTab(appRoot.replace(/\/$/, '') + path);
        else navigate(path);
    };
    const setupOrigin = useLocation();
    const target = useOptionalDeviceTarget();
    const draftScope = personalScope ?? (target?.accountKey
        ? JSON.stringify([target.accountKey, target.orgId, stableDeviceId]) : stableDeviceId);
    const canIncludeOutput = (agentTargetId?: string) => featureProfile.object_context
        && (!terminal?.targetId || !agentTargetId || terminal.targetId === agentTargetId);
    const chat = useAiAgentChat({
        initialConversationId,
        deskId,
        connected: isConnected,
        conversationStorageScope: draftScope,
        terminalOutput: terminal?.included && terminal.visible
            ? targetId => canIncludeOutput(targetId) ? terminal.output() : undefined
            : undefined,
        subscribe,
        sendMessage,
    });
    const requestDevices = useConversationRequestDevices(personalScope, chat.conversationId, chat.ensureConversation);
    const subagents = useAiAgentSubagents({ connection: deskId, conversation: chat.conversationId,
        session: chat.sessionId, snapshot: chat.subagents, connected: isConnected, onChanged: chat.refreshSnapshot });
    const [contextDeviceChoice, setContextDeviceChoice] = useState<string>();
    const contextDevice = requestDevices.selected.find(device => device.id === contextDeviceChoice)
        ?? (requestDevices.selected.length === 1 ? requestDevices.selected[0] : undefined);
    const contextConnection = deskId || (contextDevice && requestDevices.connectionFor(contextDevice.id));
    const updateDirectory = (operation: AgentDirectoryOperation, timeoutMessage: string, deviceRef?: string) =>
        chat.updateDirectory(operation, timeoutMessage, deviceRef, requestDevices.connectionFor);
    const capabilities = useAiAgentCapabilities({
        deskId: contextConnection ?? null, subscribe, sendMessage,
        enabled: !!contextConnection && agentEnabled && isConnected,
    });
    const recoveryConnection = target?.connection;
    const defaultDeviceRef = useMemo(
        () => deriveDefaultDeviceRef({
            stableDeviceId,
            deviceAliases: chat.deviceAliases,
            selectedDeviceIds: requestDevices.selected.map(device => device.id),
        }),
        [stableDeviceId, chat.deviceAliases, requestDevices.selected],
    );
    const resolvePreviewTarget = useCallback((deviceRef: string) => {
        if (deskId && stableDeviceId && deviceRef === stableDeviceId) {
            return {
                connectionId: deskId,
                orgId: target?.orgId,
                sessionTargetId: chat.sessionTargetReady ? (chat.sessionTarget?.target_id ?? null) : undefined,
            };
        }
        const connectionId = requestDevices.connectionFor(deviceRef);
        return connectionId ? { connectionId, orgId: target?.orgId } : null;
    }, [deskId, stableDeviceId, target?.orgId, chat.sessionTargetReady, chat.sessionTarget?.target_id, requestDevices]);
    const filePreview = useAgentFilePreview({ resolveTarget: resolvePreviewTarget });
    const deviceUploads = useAgentDeviceUploads({
        resolveTarget: resolvePreviewTarget,
        ensureConversation: chat.ensureConversation,
    });
    const { clear: clearDeviceUploads } = deviceUploads;
    const deviceUploadTargets = useMemo(() => {
        if (hasDevice) {
            const os = recoveryConnection?.peer.operation_system;
            if (!stableDeviceId || !supportsFileTransfer(os)) return [];
            return [{
                id: stableDeviceId,
                name: recoveryConnection?.peer.display_name || chat.sessionTarget?.display_name || stableDeviceId,
            }];
        }
        if (personalScope) {
            return requestDevices.selected
                .filter(device => supportsFileTransfer(device.platform))
                .map(device => ({ id: device.id, name: device.name }));
        }
        return [];
    }, [
        hasDevice,
        personalScope,
        stableDeviceId,
        recoveryConnection?.peer.operation_system,
        recoveryConnection?.peer.display_name,
        chat.sessionTarget?.display_name,
        requestDevices.selected,
    ]);
    const [deviceUploadChoice, setDeviceUploadChoice] = useState<string>();
    const singleDeviceUploadTarget = deviceUploadTargets.length === 1 ? deviceUploadTargets[0] : null;
    const activeDeviceUploadTarget = singleDeviceUploadTarget
        ?? deviceUploadTargets.find(item => item.id === deviceUploadChoice)
        ?? deviceUploadTargets[0]
        ?? null;
    // Stable callbacks keep the memoized transcript from re-rendering while
    // the owner types.
    const exportSessionBackup = useCallback(async (conversation: string | undefined, id: string) => {
        // Recovery records use the durable server session key, not the client
        // conversation UUID used when submitting new agent turns.
        const connection = recoveryConnection;
        if (!conversation || !connection) throw new Error('Backup target unavailable');
        const data = await exportDeviceFileRecovery({ connection: deskId, device_id: connection.device_id,
            conversation_id: conversation, recovery_id: id }, { responseType: 'blob' });
        await saveRecoveryPackage(data);
    }, [recoveryConnection, deskId]);
    const exportBackup = useCallback(
        (id: string) => exportSessionBackup(chat.sessionId, id),
        [exportSessionBackup, chat.sessionId],
    );
    // A backup record of this device's session (or a child's), shown beside
    // the transcript; the personal multi-device workspace has no device page.
    const [changesView, setChangesView] = useState<{ session: string; id: string } | null>(null);
    const canViewChanges = !!deskId && !!recoveryConnection;
    const viewSessionChanges = useCallback((session: string, id: string) => setChangesView({ session, id }), []);
    const viewChanges = useCallback((id: string) => {
        if (chat.sessionId) setChangesView({ session: chat.sessionId, id });
    }, [chat.sessionId]);
    const exec = useConfirmExec({
        deskId,
        deviceId: stableDeviceId,
        subscribe,
        sendMessage,
        acceptUnsolicitedPreviews: hasDevice,
    });
    const externalReadiness = useAgentReadiness();
    const hasExternalReadiness = externalReadiness !== undefined;
    const provider = useGetModelProvider({ query: { enabled: !hasExternalReadiness } });
    const providerConfig = provider.data?.data?.active;
    const modelMissing = resolveAgentReadinessBlocked(externalReadiness, provider);
    // Inserted secrets: the draft keeps their markers, their values stay in memory.
    const [question, setQuestion] = useState(() => stripUnknownSecretMarkers(readAgentDraft(draftScope), rememberedSecretValues(draftScope)));
    const [selectedSkills, setSelectedSkills] = useState<SelectedSkillDraft[]>([]);
    const [slashDismissedFor, setSlashDismissedFor] = useState<string | null>(null);
    const [slashActiveIndex, setSlashActiveIndex] = useState(0);
    const [secretValues, setSecretValues] = useState(() => rememberedSecretValues(draftScope));
    const secretsAvailable = useAgentSecretsAvailable();
    const composerEnabled = agentEnabled && isConnected && !chat.hydrating && !chat.contextUpdating && !modelMissing;
    const { skills: invocableSkills, refreshIfStale: refreshInvocableSkills } = useInvocableSkills(composerEnabled);
    const skillArgTexts = useMemo(() => selectedSkills.map(item => item.arguments), [selectedSkills]);
    const secretKeys = useMemo(() => secretKeysIn([question, ...skillArgTexts], secretValues), [question, skillArgTexts, secretValues]);
    useEffect(() => {
        writeAgentDraft(draftScope, question);
        rememberSecretValues(draftScope, referencedSecretValues([question, ...skillArgTexts], secretValues));
        if (!question && skillArgTexts.every(arg => !arg) && secretValues.size) setSecretValues(new Map());
    }, [draftScope, question, skillArgTexts, secretValues]);
    const [secretsOpen, setSecretsOpen] = useState(false);
    const insertSecret = (value: string) => {
        const key = nextSecretKey([question], secretValues);
        const next = insertAtSelection(question, goalReplyRef.current, secretMarker(key));
        setQuestion(next.text);
        setSecretValues(current => new Map(current).set(key, value));
        return next.caret;
    };
    const [schedulesOpen, setSchedulesOpen] = useState(false);
    const [taskPanelSession, setTaskPanelSession] = useState<string | null>(null);
    const [attachmentsOpen, setAttachmentsOpen] = useState(false);
    const [goalDetailsOpen, setGoalDetailsOpen] = useState(false);
    const goalReplyRef = useRef<HTMLTextAreaElement>(null);
    const goalComposerRequested = useRef(false);
    const fileInputRef = useRef<HTMLInputElement>(null);
    const deviceFileInputRef = useRef<HTMLInputElement>(null);
    const [dragOverFiles, setDragOverFiles] = useState(false);
    const uploads = useAgentUploads();
    const { clear: clearUploads, syncHandedOffPreviews } = uploads;
    useEffect(() => {
        const activeUrls = new Set<string>();
        for (const message of chat.messages) {
            for (const upload of message.uploads ?? []) {
                if (upload.previewUrl) activeUrls.add(upload.previewUrl);
            }
        }
        syncHandedOffPreviews(activeUrls);
    }, [chat.messages, syncHandedOffPreviews]);
    const addRoutedFiles = useCallback((files: FileList | File[]) => {
        const list = Array.from(files);
        if (!list.length) return;
        if (!singleDeviceUploadTarget) {
            uploads.addFiles(list);
            return;
        }
        const deviceBatch: File[] = [];
        const attachmentBatch: File[] = [];
        for (const file of list) {
            if (shouldRouteFileToDevice(file)) deviceBatch.push(file);
            else attachmentBatch.push(file);
        }
        if (attachmentBatch.length) uploads.addFiles(attachmentBatch);
        if (deviceBatch.length) {
            deviceUploads.addFiles(deviceBatch, singleDeviceUploadTarget.id, singleDeviceUploadTarget.name);
        }
    }, [singleDeviceUploadTarget, uploads, deviceUploads]);
    const focusGoalComposer = () => {
        if (goalDetailsOpen) {
            goalComposerRequested.current = true;
            setGoalDetailsOpen(false);
        } else goalReplyRef.current?.focus();
    };
    const continueCompletedGoal = () => {
        setStartGoal(true);
        setPreviousCompletedGoalId(chat.goal?.goalId ?? null);
        const draft = t('pages.aiAgent.goalStillIncompletePrompt', { goal: chat.goal?.goalText ?? '' });
        setQuestion(draft);
        focusGoalComposer();
    };
    const [approvalSettingsOpen, setApprovalSettingsOpen] = useState(false);
    const [pendingScheduleCount, setPendingScheduleCount] = useState(0);
    const [deviceSettingsOpen, setDeviceSettingsOpen] = useState(false);
    const [panel, setPanel] = useState<AgentPanelId | null>(null);
    const [childPanel, setChildPanel] = useState<{ subagentId: string; panel: AgentSubagentPanel | null } | null>(null);
    const setSelectedChildPanel = (panel: AgentSubagentPanel | null) => {
        if (subagents.selected) setChildPanel({ subagentId: subagents.selected.subagent_id, panel });
    };
    useEffect(() => {
        setChildPanel(null); setPanel(null); setAttachmentsOpen(false); setTaskPanelSession(null);
        setPermissionHistorySession(null); setDirectorySession(null);
        setApprovalSettingsOpen(false); setDeviceSettingsOpen(false); setGoalDetailsOpen(false); setSchedulesOpen(false);
    }, [subagents.selected?.subagent_id]);
    const approvalAccess = useOwnApprovalAccess();
    const [permissionHistorySession, setPermissionHistorySession] = useState<string | null>(null);
    const [directorySession, setDirectorySession] = useState<string | null>(null);
    const permissionHistoryKey = `${deskId}:${chat.conversationKey}`;
    const { scrollRef, contentRef, onScroll, showJumpToLatest, jumpToLatest } = useFollowLatest(!subagents.selected, permissionHistoryKey);
    const approvalSettingsAvailable = target?.orgId == null && !!(hasDevice || personalScope) && featureProfile.approval_delegation;
    const approvalMode = useAgentApprovalMode(chat.sessionId, approvalSettingsAvailable);
    const noReview = approvalMode.data?.mode === 'no_review';
    const automaticApproval = approvalMode.data?.mode !== 'manual' && chat.approvalDelegation?.status === 'active';
    const pause = chat.decisionPause;
    const pendingDirectories = ownerPendingDirectories(chat.fileScope.directories, pause, automaticApproval);
    const pendingPermissionCount = chat.permissionRequests.filter(request => ['pending', 'needs_revalidation'].includes(request.state)
        && !permissionIsAutomaticallyReviewed(request, automaticApproval)).length;
    const pendingCount = pendingDirectories.length + pendingPermissionCount + pendingScheduleCount + Number(Boolean(chat.pendingGoalOpenRequest))
        + pendingSkillProposalCount(chat.skillProposals);
    const runningTaskCount = [...chat.commandTasks, ...chat.backgroundTasks]
        .filter(task => ['running', 'cancel_requested'].includes(task.state)).length;
    const jumpToPending = (id?: string) => {
        const target = id ? document.getElementById(id) : document.querySelector<HTMLElement>('[data-agent-pending]');
        target?.scrollIntoView({ block: 'center', behavior: 'smooth' });
        target?.focus({ preventScroll: true });
    };
    useEffect(() => { setPermissionHistorySession(null); }, [permissionHistoryKey]);
    useEffect(() => { setPendingScheduleCount(0); }, [permissionHistoryKey]);
    const [selectedCapabilityIds, setSelectedCapabilityIds] = useState<string[]>([]);
    const [selectedIssues, setSelectedIssues] = useState<IssueSelection[]>([]);
    const selectedContextCount = (hasDevice
        ? new Set([...selectedCapabilityIds,
            ...chat.attachments.filter(item => item.state === 'active').map(item => item.capabilityId)]).size
        : chat.attachments.filter(item => item.state === 'active'
            && requestDevices.selected.some(device => device.id === item.deviceRef)).length) + selectedIssues.length;
    const [startGoal, setStartGoal] = useState(false);
    const [goalTargetRef, setGoalTargetRef] = useState<string | null>(null);
    const goalDevice = requestDevices.selected.length === 1 ? requestDevices.selected[0]
        : requestDevices.selected.find(device => device.id === goalTargetRef);
    const [goalBudgetPolicy, setGoalBudgetPolicy] = useState<GoalBudgetPolicy | null>(null);
    useEffect(() => {
        if (!startGoal && !chat.pendingGoalOpenRequest && !chat.goal) return;
        let current = true;
        setGoalBudgetPolicy(null);
        const reload = () => { void fetchGoalBudgetPolicy()
            .then(value => { if (current) setGoalBudgetPolicy(value); })
            .catch(() => { if (current) setGoalBudgetPolicy(null); }); };
        reload();
        const timer = window.setInterval(reload, 15_000);
        return () => { current = false; window.clearInterval(timer); };
    }, [startGoal, chat.pendingGoalOpenRequest?.requestId, chat.goal?.goalId]);
    const [previousCompletedGoalId, setPreviousCompletedGoalId] = useState<string | null>(null);
    const [offPageReminderAvailable, setOffPageReminderAvailable] = useState(() => {
        try { return sessionStorage.getItem('lcxbox.tauriShell') === '1'; }
        catch { return false; }
    });
    useEffect(() => {
        const abort = new AbortController();
        void fetch('/api/my/ai-agent-attention?limit=1', {
            credentials: 'include', headers: { Accept: 'application/json' }, signal: abort.signal,
        }).then(response => response.ok ? response.json() : null)
            .then(body => {
                if (!abort.signal.aborted && body?.data?.offPageReminderAvailable === true) {
                    setOffPageReminderAvailable(true);
                }
            }).catch(() => {});
        return () => abort.abort();
    }, []);

    const contextCapabilities = contextConnection && featureProfile.object_context
        ? (capabilities.snapshot?.entries ?? []).filter((entry) =>
            hasDevice ? entry.context_selectable : entry.selectable_device_context)
        : [];

    const browserTakeoverRequired = hasDevice && requiresBrowserRemoteTakeover(
        capabilities.snapshot?.entries,
    );

    useEffect(() => {
        if (!hasDevice) return;
        const ready = new Set(
            contextCapabilities
                .filter((entry) => entry.ready)
                .map((entry) => entry.capability.capability_id),
        );
        setSelectedCapabilityIds((current) => current.filter((id) => ready.has(id)));
    }, [capabilities.snapshot, hasDevice]);

    useEffect(() => {
        const restored = featureProfile.object_context
            ? chat.attachments
            .filter((attachment) =>
                attachment.state === 'active' && attachment.kind === 'interactive_session'
                    && (hasDevice || attachment.deviceRef === contextDevice?.id),
            )
            .map((attachment) => attachment.capabilityId)
            : [];
        setSelectedCapabilityIds([...new Set(restored)]);
    }, [chat.attachments, contextDevice?.id, featureProfile.object_context, hasDevice]);

    const toggleContext = (capabilityId: string) => {
        if (!contextConnection || !agentEnabled || !featureProfile.object_context) return;
        const next = selectedCapabilityIds.includes(capabilityId)
            ? selectedCapabilityIds.filter((id) => id !== capabilityId)
            : [...selectedCapabilityIds, capabilityId];
        // CurrentScreen is deliberately one-shot: selecting it never writes a
        // durable context update, and the UI clears it immediately after the
        // turn is accepted so every screenshot requires a fresh user gesture.
        if (capabilityId === CURRENT_SCREEN_CAPABILITY_ID) {
            setSelectedCapabilityIds(next);
            return;
        }
        if (chat.updateContext(next.filter(id => id !== CURRENT_SCREEN_CAPABILITY_ID), contextConnection)) {
            setSelectedCapabilityIds(next);
        }
    };

    const busy = !!chat.steerTarget || chat.turnRunning || !!chat.queuedMessages.length
        || !!chat.decisionPause || pendingPermissionCount > 0 || chat.mainStopped || !!chat.pendingInputCount;
    const inputMode = useAgentInputMode(JSON.stringify([draftScope, chat.conversationKey]),
        providerConfig?.model ?? '', draftScope, !!question || !!uploads.items.length || !!deviceUploads.items.length || !!selectedSkills.length,
        busy, chat.steerTarget, !chat.temporaryConversation);
    const deviceSelection = JSON.stringify(requestDevices.selected.map(device => device.id));
    const capabilitySelection = JSON.stringify(selectedCapabilityIds);
    const draftGeneration = useMemo(() => ({}), [question, selectedSkills, secretValues, uploads.items, deviceUploads.items, selectedIssues,
        capabilitySelection, deviceSelection, startGoal, previousCompletedGoalId, goalTargetRef, inputMode.binding]);
    const handledInput = useRef<string | null>(null);
    const consumedHandoffIdsRef = useRef<Set<string>>(new Set());
    const [pendingHandoffConflict, setPendingHandoffConflict] = useState<{
        handoff: IncomingAgentHandoff;
        existingStates: string[];
    } | null>(null);
    const [handoffNotice, setHandoffNotice] = useState<string | null>(null);

    useEffect(() => {
        setPendingHandoffConflict(null);
        setHandoffNotice(null);
    }, [draftScope, target?.orgId, stableDeviceId]);

    useEffect(() => {
        if (!incomingHandoff) return;
        if (consumedHandoffIdsRef.current.has(incomingHandoff.handoffId)) {
            onConsumeHandoff?.(incomingHandoff.handoffId);
            return;
        }
        const currentAccount = target?.accountKey ?? '';
        const currentOrgId = target?.orgId ?? null;
        if (
            currentOrgId !== null
            || incomingHandoff.orgId !== null
            || incomingHandoff.stableDeviceId !== stableDeviceId
            || (incomingHandoff.accountKey && incomingHandoff.accountKey !== currentAccount)
        ) {
            consumedHandoffIdsRef.current.add(incomingHandoff.handoffId);
            onConsumeHandoff?.(incomingHandoff.handoffId);
            return;
        }
        const existingStates: string[] = [];
        if (question.trim().length > 0) existingStates.push(t('pages.desktopAssist.handoffStateDraft'));
        if (selectedSkills.length > 0) existingStates.push(t('pages.desktopAssist.handoffStateSkills'));
        if (uploads.items.length > 0) existingStates.push(t('pages.desktopAssist.handoffStateFiles'));
        if (deviceUploads.items.length > 0) existingStates.push(t('pages.desktopAssist.handoffStateDeviceUploads'));
        if (selectedIssues.length > 0) existingStates.push(t('pages.desktopAssist.handoffStateIssues'));
        if (Object.keys(secretValues).length > 0) existingStates.push(t('pages.desktopAssist.handoffStateSecrets'));

        consumedHandoffIdsRef.current.add(incomingHandoff.handoffId);
        onConsumeHandoff?.(incomingHandoff.handoffId);

        const safeText = stripSecretPlaceholders(incomingHandoff.draftText);
        if (!safeText) return;
        if (existingStates.length > 0) {
            setPendingHandoffConflict({
                handoff: { ...incomingHandoff, draftText: safeText },
                existingStates,
            });
            return;
        }
        setQuestion(safeText);
        setHandoffNotice(t('pages.desktopAssist.handoffDraftApplied'));
        goalReplyRef.current?.focus();
    }, [
        incomingHandoff,
        onConsumeHandoff,
        target?.accountKey,
        target?.orgId,
        stableDeviceId,
        question,
        selectedSkills.length,
        uploads.items.length,
        deviceUploads.items.length,
        selectedIssues.length,
        secretValues,
        t,
    ]);
    useEffect(() => {
        const accepted = chat.acceptedInput;
        if (!accepted || handledInput.current === accepted.id) return;
        handledInput.current = accepted.id;
        if (!accepted.draftGeneration) {
            setQuestion(current => current === accepted.question ? '' : current);
            return;
        }
        if (accepted.draftGeneration !== draftGeneration) return;
        setQuestion('');
        setSelectedSkills([]);
        setStartGoal(false);
        setGoalTargetRef(null);
        setPreviousCompletedGoalId(null);
        setSelectedCapabilityIds(current => current.filter(id => id !== CURRENT_SCREEN_CAPABILITY_ID));
        clearUploads();
        clearDeviceUploads();
    }, [chat.acceptedInput, clearUploads, clearDeviceUploads, draftGeneration]);

    const handledInspectNonceRef = useRef<number | null>(null);
    useEffect(() => {
        if (!inspectSessionRequest?.sessionId) return;
        if (handledInspectNonceRef.current === inspectSessionRequest.nonce) return;
        if (!chat.selectSavedSession(inspectSessionRequest.sessionId)) return;
        handledInspectNonceRef.current = inspectSessionRequest.nonce;
        setSelectedCapabilityIds([]);
        setSelectedIssues([]);
        setStartGoal(false);
        setPreviousCompletedGoalId(null);
        uploads.discardAll();
        clearDeviceUploads();
    }, [inspectSessionRequest, chat.selectSavedSession, uploads, clearDeviceUploads]);

    const canQueueInput = !startGoal;
    const composerDisabled = !agentEnabled || !isConnected || chat.hydrating || chat.contextUpdating || modelMissing || chat.readOnlySession;
    const sendDisabled = chat.recoveringInput || (canQueueInput && inputMode.disabled) || (!canQueueInput && chat.turnRunning) || chat.stopping || !!chat.deliveryState
        || !agentEnabled || (!question.trim() && selectedSkills.length === 0) || !isConnected || chat.hydrating || chat.historyRestoreFailed || !chat.sessionTargetReady
        || chat.sessionTargetResolving || chat.contextUpdating || modelMissing || uploads.uploading || deviceUploads.inFlight
        || !requestDevices.ready || (startGoal && (!goalBudgetPolicy || (!hasDevice && !goalDevice)));
    const slashMatch = !composerDisabled && slashDismissedFor !== question ? matchSlashQuery(question) : null;
    const slashCandidates = useMemo(
        () => slashMatch
            ? filterInvocableSkills(
                invocableSkills,
                new Set(selectedSkills.map(item => item.skill.skillRef)),
                slashMatch.query,
            )
            : [],
        [invocableSkills, selectedSkills, slashMatch],
    );
    useEffect(() => {
        if (slashMatch) refreshInvocableSkills();
        setSlashActiveIndex(0);
    }, [Boolean(slashMatch), slashMatch?.query, refreshInvocableSkills]);
    const selectSlashSkill = (skill: (typeof invocableSkills)[number]) => {
        if (!slashMatch) return;
        setSelectedSkills(current => addSelectedSkill(current, skill));
        setQuestion(current => removeSlashQuery(current, slashMatch));
        setSlashDismissedFor(null);
        goalReplyRef.current?.focus();
    };
    const cardTargets = deskId ? [stableDeviceId] : requestDevices.selected.map(device => device.id);
    const cardId = chat.interactiveId;
    const interaction = cardId && requestDevices.ready && !busy && !composerDisabled && !chat.recoveringInput && !chat.pendingSafetyReview ? {
        id: cardId,
        targets: cardTargets,
        context: [...cardTargets, ...(deskId ? selectedCapabilityIds : []), approvalMode.data?.mode].filter(Boolean).join(' · '),
        send: (text: string) => chat.start(text, i18n.language, deskId ? selectedCapabilityIds : [],
            false, null, [], cardTargets, [], [], [], [], undefined, undefined, [], [], cardId),
    } : undefined;
    const submit = (event: FormEvent) => {
        event.preventDefault();
        if (sendDisabled) return;
        const selectedContext = featureProfile.object_context ? selectedCapabilityIds : [];
        const effectiveQuestion = effectiveQuestionForSkills(question, selectedSkills);
        const { texts, secretInputs } = serializeSecretTexts(
            [effectiveQuestion, ...selectedSkills.map(item => item.arguments)],
            secretValues,
        );
        const explicitSkills = buildExplicitSkills(selectedSkills, texts.slice(1));
        chat.start(texts[0], i18n.language, selectedContext, startGoal, previousCompletedGoalId, selectedIssues,
            startGoal && goalDevice ? [goalDevice.id] : requestDevices.selected.map(device => device.id),
            secretInputs, uploads.uploadIds, uploads.readyUploads, explicitSkills, startGoal ? undefined : inputMode.expected, draftGeneration,
            deviceUploads.readyItems, deviceUploads.readyPreviews);
    };

    const resetConversation = (temporary = false) => {
        chat.reset(temporary);
        setSelectedCapabilityIds([]);
        setSelectedIssues([]);
        setSlashDismissedFor(null);
        setStartGoal(false);
        setPreviousCompletedGoalId(null);
        uploads.discardAll();
        clearDeviceUploads();
    };

    const displayNameForTool = useCallback((name: string) => {
        if (name === 'issue_read') return t('pages.aiAgent.issueSources.readTool');
        const key = capabilities.snapshot?.entries.find(entry => entry.capability.tool_name === name)?.capability.display_name_key;
        return key ? t(key, { defaultValue: name }) : name;
    }, [t, capabilities.snapshot]);

    const detailsContent = () => (
        <div className="space-y-4">
            <p className="text-sm text-muted-foreground">{t('pages.aiAgent.providerBoundary', {
                provider: providerConfig?.wire_protocol ?? t('pages.aiAgent.providerUnknown'),
                model: providerConfig?.model ?? t('pages.aiAgent.providerUnknown'),
            })}</p>
            {chat.pendingInputCount > 0 && (
                <div className="flex flex-wrap gap-2">
                    <Badge variant="secondary">
                        {t('pages.aiAgent.pendingInputs', { count: chat.pendingInputCount })}
                    </Badge>
                </div>
            )}

                                <AgentCapabilityGrants grants={chat.capabilityGrants}
                                    canRevoke={featureProfile.grant_revoke}
                                    revoking={chat.grantRevoking}
                                    onRevoke={chat.revokeCapabilityGrant} />

                                {chat.draft && (
                        <Card data-testid="computer-action-draft-preview" className="border-violet-500/40">
                            <CardHeader>
                                <CardTitle className="text-base">{t('pages.aiAgent.draftTitle')}</CardTitle>
                                <CardDescription>
                                    {t('pages.aiAgent.draftDescription', {
                                        count: chat.draft.actions.length,
                                        risk: chat.draft.risk,
                                    })}
                                </CardDescription>
                            </CardHeader>
                            <CardContent className="space-y-3">
                                <pre className="max-h-64 overflow-auto whitespace-pre-wrap break-words rounded-md bg-muted p-3 text-xs">
                                    {JSON.stringify(chat.draft, null, 2)}
                                </pre>
                                <Button disabled>{t('pages.aiAgent.executionDisabled')}</Button>
                            </CardContent>
                        </Card>
                    )}

        </div>
    );

    const menuSections: AgentMenuSection[] = [
        { label: t('pages.aiAgent.workspace.resources'), actions: [
            { label: t('pages.aiAgent.attachments.title'), icon: Paperclip,
                disabled: !chat.sessionId, onSelect: () => setAttachmentsOpen(true) },
            ...(secretsAvailable ? [{ label: t('pages.aiAgent.secrets.title'), icon: KeyRound,
                disabled: !chat.sessionId, onSelect: () => setSecretsOpen(true) }] : []),
            ...(hasDevice || personalScope ? [{ label: t('pages.aiAgent.directories.title'), icon: FolderKey,
                onSelect: () => setDirectorySession(permissionHistoryKey) }] : []),
            ...((hasDevice || personalScope) ? [
                { label: t('pages.aiAgent.schedules.title'), icon: CalendarClock,
                    onSelect: () => setSchedulesOpen(true) },
            ] : []),
            ...((hasDevice || personalScope) ? [{ label: t('schedules.createResume'), icon: CalendarClock,
                disabled: !agentEnabled || chat.running || chat.hydrating || !chat.sessionId || !chat.inputRevision || (!hasDevice && !requestDevices.selected.length),
                onSelect: () => { if (chat.sessionId && chat.inputRevision) openPage(`/schedules?${new URLSearchParams({
                    resume_conversation: chat.sessionId,
                    ...(hasDevice ? {resume_device: stableDeviceId} : {resume_devices: requestDevices.selected.map(device => device.id).join(',')}),
                    resume_revision: String(chat.inputRevision),
                })}`); } }] : []),
        ] },
        { label: t('pages.aiAgent.workspace.manage'), actions: [
            { label: `${t('pages.aiAgent.tasks.title')}${runningTaskCount > 0 ? ` (${runningTaskCount})` : ''}`,
                icon: ListTodo, onSelect: () => setTaskPanelSession(permissionHistoryKey) },
            { label: t('pages.aiAgent.permissionHistory'), icon: ShieldCheck,
                onSelect: () => setPermissionHistorySession(permissionHistoryKey) },
            ...(approvalSettingsAvailable ? [{ label: t('pages.aiAgent.approvalMode.title'), icon: Bot,
                onSelect: () => setApprovalSettingsOpen(true) }] : []),
            { label: t('pages.aiAgent.personalization.title'), icon: SlidersHorizontal,
                onSelect: () => openPage('/ai-agent/personalization') },
            { label: t('pages.agentSkills.personal.title'), icon: BookOpen,
                onSelect: () => openPage('/ai-agent/skills') },
            ...(hasDevice ? [{ label: t('pages.aiAgent.workspace.deviceSettings'), icon: Settings2,
                onSelect: () => setDeviceSettingsOpen(true) }] : []),
        ] },
        { label: t('pages.aiAgent.workspace.troubleshoot'), actions: [
            { label: t('pages.aiAgent.workspace.details'), icon: ListTree, onSelect: () => setPanel('details') },
        ] },
    ];

    const issueSources = <AgentIssueSources value={selectedIssues} onChange={setSelectedIssues}
        disabled={!agentEnabled || chat.hydrating || !!chat.deliveryState || chat.historyRestoreFailed} />;

    const contextSection = () => <>
        {featureProfile.object_context && (hasDevice || personalScope) && (
            <Card data-testid="ai-agent-context-selector">
                <CardHeader>
                    <CardTitle className="text-base">{t('pages.aiAgent.contextTitle')}</CardTitle>
                    <CardDescription>{t('pages.aiAgent.contextDescription')}</CardDescription>
                </CardHeader>
                <CardContent className="space-y-2">
                    {!hasDevice && requestDevices.selected.length > 1 && <DropdownMenu>
                        <DropdownMenuTrigger asChild>
                            <Button type="button" variant="outline" disabled={chat.contextUpdating}>
                                {contextDevice?.name ?? t('pages.aiAgent.requestDevices')}
                            </Button>
                        </DropdownMenuTrigger>
                        <DropdownMenuContent>
                            {requestDevices.selected.map(device => <DropdownMenuItem key={device.id}
                                onSelect={() => setContextDeviceChoice(device.id)}>{device.name}</DropdownMenuItem>)}
                        </DropdownMenuContent>
                    </DropdownMenu>}
                    {contextCapabilities.length === 0 && (
                        <p className="text-sm text-muted-foreground">
                            {t('pages.aiAgent.contextEmpty')}
                        </p>
                    )}
                    {contextCapabilities.map((entry) => {
                        const id = entry.capability.capability_id;
                        const selected = selectedCapabilityIds.includes(id);
                        return (
                            <Button variant="unstyled"
                                key={id}
                                type="button"
                                disabled={!agentEnabled || (!entry.ready && (hasDevice || !selected))
                                    || chat.running || chat.contextUpdating}
                                onClick={() => toggleContext(id)}
                                className="flex w-full items-center justify-between gap-3 rounded-md border px-3 py-2 text-left disabled:cursor-not-allowed disabled:opacity-50"
                            >
                                <span className="min-w-0 flex-1">
                                    <span className="block text-sm font-medium">{t(entry.capability.display_name_key, { defaultValue: id })}</span>
                                    <code className="block break-all text-xs text-muted-foreground">{id}</code>
                                    <span className="block text-xs text-muted-foreground">
                                        {t(capabilityDescriptionKey(entry.capability.display_name_key), {
                                            defaultValue: t('pages.aiAgent.workspace.descriptionUnavailable'),
                                        })}
                                    </span>
                                    <span className="block text-xs text-muted-foreground">
                                        {entry.ready
                                            ? t('pages.aiAgent.contextWillSend')
                                            : entry.reason ?? t('pages.aiAgent.contextUnavailable')}
                                    </span>
                                </span>
                                <Badge variant={selected ? 'default' : 'outline'} className="shrink-0 whitespace-nowrap">
                                    {selected && <Check className="mr-1 h-3 w-3" />}
                                    {selected
                                        ? t('pages.aiAgent.contextSelected')
                                        : t('pages.aiAgent.contextNotSelected')}
                                </Badge>
                            </Button>
                        );
                    })}
                    {chat.attachments.length > 0 && (
                        <div className="space-y-2 border-t pt-3" data-testid="ai-agent-attachments">
                            <p className="text-xs font-medium text-muted-foreground">
                                {t('pages.aiAgent.attachmentTitle')}
                            </p>
                            {chat.attachments.map((attachment) => (
                                <div
                                    key={attachment.id}
                                    className="flex items-center justify-between gap-3 rounded-md bg-muted px-3 py-2"
                                >
                                    <span className="min-w-0">
                                        <span className="block truncate text-xs font-medium">
                                            {attachment.displaySummary}
                                        </span>
                                        <span className="block text-xs text-muted-foreground">
                                            {attachment.providerId} · {attachment.kind}
                                            {!hasDevice && attachment.deviceRef
                                                ? ` · ${requestDevices.selected.find(device => device.id === attachment.deviceRef)?.name ?? attachment.deviceRef}`
                                                : ''}
                                        </span>
                                    </span>
                                    <span className="flex shrink-0 items-center gap-1">
                                        <Badge variant={attachment.state === 'active' ? 'secondary' : 'outline'}>
                                            {attachment.state === 'active'
                                                ? t('pages.aiAgent.attachmentActive')
                                                : t('pages.aiAgent.attachmentStale', {
                                                    reason: attachment.staleReason ?? 'unknown',
                                                })}
                                        </Badge>
                                        {attachment.state === 'active' &&
                                            attachment.kind !== 'interactive_session' && (
                                            <Button
                                                type="button"
                                                variant="ghost"
                                                size="icon"
                                                className="h-7 w-7"
                                                disabled={chat.running || chat.readOnlySession}
                                                title={t('pages.aiAgent.attachmentDetach')}
                                                onClick={() => chat.detachAttachment(attachment.id)}
                                            >
                                                <X className="h-3.5 w-3.5" />
                                            </Button>
                                        )}
                                    </span>
                                </div>
                            ))}
                        </div>
                    )}
                </CardContent>
            </Card>
        )}
        {issueSources}
    </>;

    return (
        <>
            <AgentDetailsSheet panel={panel} onPanelChange={setPanel} sections={{
                details: detailsContent,
                context: contextSection,
                ...(hasDevice ? {
                capabilities: () => <AgentCapabilityList entries={capabilities.snapshot?.entries ?? []}
                    loading={capabilities.loading} error={Boolean(capabilities.error)}
                    refreshDisabled={!agentEnabled || !isConnected} onRefresh={capabilities.refresh} />,
                connection: () => <>
            {(recoveryConnection?.connection_id === deskId) && <FileRecoverySettings
                key={deskId} target={{ connection: deskId, device_id: recoveryConnection?.device_id }} />}
</>,
                observation: () => <>            <div className="grid gap-4 lg:grid-cols-2">
                <ObservationCard
                    title={t('pages.aiAgent.sessionTitle')}
                    description={t('pages.aiAgent.sessionDescription')}
                    entry={entries.desktop_session_inspect}
                    onRefresh={() => inspectSession()}
                    disabled={!agentEnabled || !isConnected}
                />
                <ObservationCard
                    title={t('pages.aiAgent.uiTitle')}
                    description={t('pages.aiAgent.uiDescription')}
                    entry={entries.desktop_ui_inspect}
                    onRefresh={() => inspectUi()}
                    applications={applications}
                    onListApplications={applicationSelectionAvailable ? listApplications : undefined}
                    onInspectApplication={inspectUi}
                    onDelayedRefresh={scheduleUi}
                    onCancelDelayed={cancelDelayedUi}
                    remainingSeconds={remainingSeconds}
                    disabled={!agentEnabled || !isConnected || chat.readOnlySession}
                    windowCandidates={ownerSelectableWindows(entries.desktop_ui_inspect)}
                    onAttachWindow={(candidate) => chat.attachWindow(
                        candidate.objectRef,
                        candidate.title ?? t('pages.aiAgent.windowSelectorUntitled'),
                    )}
                />
            </div>
</>,
                } : {}),
            }} />
            {hasDevice && (!terminal || terminal.visible) && <SessionTargetDialog
                targets={chat.sessionTargets}
                onSelect={(targetId) => chat.selectSessionTarget(targetId)}
            />}
            {!agentEnabled && (
                <Alert data-testid="ai-agent-disabled">
                    <AlertTitle>{t('pages.aiAgent.disabledTitle')}</AlertTitle>
                    <AlertDescription>{t('pages.aiAgent.disabledDescription')}
                        <Button type="button" variant="outline" size="sm" className="mt-2" onClick={() => setDeviceSettingsOpen(true)}>
                            {t('pages.aiAgent.workspace.deviceSettings')}
                        </Button>
                    </AlertDescription>
                </Alert>
            )}
            {hasDevice && [
                featureProfile.permission_decision,
                featureProfile.approval_delegation,
                featureProfile.grant_revoke,
                featureProfile.background_task_cancel,
                featureProfile.object_context,
            ].some((enabled) => !enabled) && (
                <Alert data-testid="ai-agent-partial-support">
                    <AlertTitle>{t('pages.aiAgent.partialSupportTitle')}</AlertTitle>
                    <AlertDescription>
                        {t('pages.aiAgent.partialSupportDescription')}
                    </AlertDescription>
                </Alert>
            )}
            {browserTakeoverRequired && (
                <Link to={devicePath(stableDeviceId, 'browser-setup', target?.orgId)} {...newTab}
                    state={{ returnTo: setupOrigin.pathname + setupOrigin.search }} data-testid="browser-remote-takeover"
                    className="flex w-full shrink-0 items-center gap-2 border bg-muted/40 px-3 py-2 text-sm hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring">
                    <Monitor className="h-4 w-4 shrink-0 text-muted-foreground" aria-hidden="true" />
                    <span className="min-w-0 flex-1">{t('pages.aiAgent.browserTakeoverTitle')}</span>
                    <span className="shrink-0 text-xs text-primary">{t('pages.aiAgent.browserSetup.open')}</span>
                </Link>
            )}
            <Card className="flex min-h-0 w-full flex-1 flex-col rounded-none border-0 shadow-none">
                <CardHeader className="agent-header shrink-0 px-3 py-2">
                    <div data-testid="agent-title-row" className="flex items-center justify-between gap-2">
                        <div className="flex min-w-0 flex-1 items-center gap-2">
                            {backTo && (
                                <Button asChild variant="ghost" size="icon" className="agent-header-back h-8 w-8 shrink-0">
                                    <Link to={backTo} aria-label={t(hasDevice ? 'pages.aiAgent.backToDevice' : 'pages.aiAgent.backToOverview')}
                                        title={t(hasDevice ? 'pages.aiAgent.backToDevice' : 'pages.aiAgent.backToOverview')}>
                                        <ArrowLeft className="h-4 w-4" aria-hidden="true" />
                                    </Link>
                                </Button>
                            )}
                            <CardTitle className="flex min-w-0 items-center gap-2 text-base">
                                <AgentConnectionIcon connected={isConnected} enabled={agentEnabled} />
                                <span title={recoveryConnection?.peer.display_name ?? deskId}
                                    className="truncate">{recoveryConnection?.peer.display_name
                                        || chat.sessionTarget?.display_name || t('pages.aiAgent.chatTitle')}</span>
                            </CardTitle>
                        </div>
                        <div className="agent-header-actions flex shrink-0 items-center gap-1">
                            <AgentHistory deskId={deskId} deviceId={recoveryConnection?.device_id} disabled={chat.hydrating || chat.contextUpdating || chat.permissionUpdating || !!chat.grantRevoking}
                                onDeleted={(id, sessionId) => { if (chat.forgetConversation(id, sessionId)) { setSelectedCapabilityIds([]); setSelectedIssues([]); uploads.discardAll(); clearDeviceUploads(); } }}
                                onSelect={(id) => {
                                    if (!chat.selectConversation(id)) return false;
                                    setSelectedCapabilityIds([]);
                                    setSelectedIssues([]);
                                    setStartGoal(false);
                                    setPreviousCompletedGoalId(null);
                                    uploads.discardAll();
                                    clearDeviceUploads();
                                    return true;
                                }}
                                onSelectSession={(sessionId) => {
                                    if (!chat.selectSavedSession(sessionId)) return false;
                                    setSelectedCapabilityIds([]);
                                    setSelectedIssues([]);
                                    setStartGoal(false);
                                    setPreviousCompletedGoalId(null);
                                    uploads.discardAll();
                                    clearDeviceUploads();
                                    return true;
                                }} onNew={resetConversation} />
                        </div>
                    </div>
                </CardHeader>
                <CardContent className="flex min-h-0 flex-1 flex-col gap-2 px-3 pb-3 pt-0">
                    {chat.temporaryConversation && <p role="status" className="shrink-0 rounded-md bg-muted px-3 py-2 text-xs text-muted-foreground">
                        <strong>{t('pages.aiAgent.temporary.title')}</strong> {t('pages.aiAgent.temporary.description')}
                    </p>}
                    {chat.goal && <AgentGoalPanel key={`${permissionHistoryKey}:${chat.goal.goalId}:${subagents.selected?.subagent_id ?? 'main'}`} goal={chat.goal} connected={isConnected}
                        main={!subagents.selected} enabled={agentEnabled && isConnected && !chat.pendingGoalOpenRequest}
                        busy={chat.goalUpdating || chat.turnRunning || !!chat.deliveryState}
                        onDetails={() => setGoalDetailsOpen(true)} onAction={action => void chat.controlGoal(action)}
                        onReply={focusGoalComposer} onContinue={continueCompletedGoal} />}
                    <div role="tabpanel" id="agent-main-panel" aria-labelledby="agent-tab-main" hidden={!!subagents.selected} className={subagents.selected ? 'hidden' : 'contents'}>
                    {(pendingCount > 0 || runningTaskCount > 0) && (
                        <div className="flex w-full min-w-0 shrink-0 items-center gap-2 overflow-x-auto px-1 text-xs">
                            {pendingCount > 0 && <Button type="button" size="sm" variant="outline" className="shrink-0 border-amber-500/50"
                                onClick={() => jumpToPending()}>{t('pages.aiAgent.workspace.pendingCount', { count: pendingCount })}</Button>}
                            {runningTaskCount > 0 && <Button type="button" size="sm" variant="ghost" className="shrink-0" onClick={() => setTaskPanelSession(permissionHistoryKey)}>
                                {t('pages.aiAgent.workspace.runningTasks', { count: runningTaskCount })}</Button>}
                        </div>
                    )}
                    <div className="relative min-h-0 flex-1">
                    <div ref={scrollRef} onScroll={onScroll} data-testid="agent-scroll-area"
                        className="agent-scrollbar h-full overflow-y-auto overscroll-contain [overflow-wrap:anywhere]">
                    <div ref={contentRef} className="mx-auto w-full max-w-[840px] space-y-4 pb-4">
                    <AgentConversationMessages interaction={interaction} sessionId={chat.sessionId} messages={chat.messages} tools={chat.tools}
                        running={chat.running} evidence={chat.visualEvidence} notices={chat.contextNotices}
                        revealSource={chat.revealMessage}
                        displayNameForTool={displayNameForTool} exportBackup={exportBackup}
                        viewChanges={canViewChanges ? viewChanges : undefined}
                        deviceAliases={chat.deviceAliases}
                        fileScope={chat.fileScope}
                        defaultDeviceRef={defaultDeviceRef}
                        onOpenDeviceFile={filePreview.openDeviceFile}
                        loading={chat.hydrating} hasMore={chat.hasMoreMessages} loadingOlder={chat.loadingOlderMessages}
                        onOlder={() => void chat.loadOlderMessages()}
                        before={<AgentDocumentPreviews previews={chat.documentPreviews} requestPage={chat.requestDocumentPreviewPage} />}>
                        <ScheduleProposalCards key={permissionHistoryKey} tools={chat.tools} running={chat.running}
                            awaitingOwnerId={pause?.kind === 'schedule' && pause.awaitingOwner ? pause.requestId : null}
                            deviceId={stableDeviceId} connectionId={deskId} onPendingCountChange={setPendingScheduleCount} />
                        <PeriodicResumeReceipts key={`periodic-${permissionHistoryKey}`} tools={chat.tools} linkProps={newTab} />
                        <SkillProposalCards proposals={chat.skillProposals}
                            onRefresh={chat.refreshSnapshot} onDecided={chat.refreshSnapshot} />
                        {chat.contextCompressing && <p role="status" data-testid="agent-context-compressing"
                            className="flex items-center justify-center gap-2 text-xs text-muted-foreground">
                            <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden="true" />
                            {t('pages.aiAgent.contextCompressing')}
                        </p>}
                        {chat.reasoningPartial && (
                            <div className="w-full max-w-full text-sm sm:max-w-[90%]">
                                <StreamingReasoningPreview
                                    key={`${chat.conversationKey}:${chat.draftState.kind === 'streaming' || chat.draftState.kind === 'awaiting_snapshot' ? chat.draftState.stepId : 0}`}
                                    text={chat.reasoningPartial}
                                    streaming={chat.isReasoningStreaming}
                                />
                            </div>
                        )}
                        {chat.preview ? <AgentOpenUI streaming parts={chat.preview.parts} markdown={text => <StreamingPartialPreview text={text} />} />
                            : chat.partial && <StreamingPartialPreview text={chat.partial} />}
                    </AgentConversationMessages>
                    <div data-agent-pending={chat.pendingGoalOpenRequest ? '' : undefined} tabIndex={-1}>
                    {chat.pendingGoalOpenRequest && (
                        <div data-testid="ai-agent-goal-open-request" className="rounded-md border border-amber-500/50 bg-amber-500/5 px-3 py-2 text-xs">
                            <p className="font-medium">{t(chat.pendingGoalOpenRequest.targetGoalId
                                ? 'pages.aiAgent.goalRevisionTitle'
                                : 'pages.aiAgent.goalProposalTitle')}</p>
                            <p className="mt-1 whitespace-pre-wrap break-words">{chat.pendingGoalOpenRequest.goalText}</p>
                            {chat.pendingGoalOpenRequest.previousCompletedGoalId && <p className="mt-1 text-muted-foreground">
                                {t('pages.aiAgent.goalContinuesPrevious', { goalId: chat.pendingGoalOpenRequest.previousCompletedGoalId })}
                            </p>}
                            <p className="mt-1 text-muted-foreground">
                                {t(chat.pendingGoalOpenRequest.targetGoalId
                                    ? 'pages.aiAgent.goalRevisionDetails'
                                    : 'pages.aiAgent.goalProposalDetails', {
                                    device: chat.pendingGoalOpenRequest.deviceId,
                                    revision: chat.pendingGoalOpenRequest.targetGoalRevision,
                                    expiry: new Date(chat.pendingGoalOpenRequest.expiresAtUnixMs).toLocaleString(),
                                })}
                            </p>
                            {!chat.pendingGoalOpenRequest.targetGoalId && goalBudgetPolicy && <GoalLimitsSummary policy={goalBudgetPolicy} />}
                            <p className="mt-1 text-muted-foreground">{t(chat.pendingGoalOpenRequest.targetGoalId
                                ? 'pages.aiAgent.goalRevisionBoundary'
                                : 'pages.aiAgent.goalProposalBoundary')}</p>
                            {!offPageReminderAvailable && <p className="mt-1 text-amber-700 dark:text-amber-300">
                                {t('pages.aiAgent.goalNoOffPageReminder')}
                            </p>}
                            <AgentGoalProposalControls automaticApproval={automaticApproval}
                                revision={Boolean(chat.pendingGoalOpenRequest.targetGoalId)}
                                busy={chat.goalOpenUpdating || chat.turnRunning || chat.pendingGoalOpenRequest.expiresAtUnixMs <= Date.now()}
                                canApprove={Boolean(chat.pendingGoalOpenRequest.targetGoalId || goalBudgetPolicy)}
                                onDecide={chat.decideGoalOpen} />
                        </div>
                    )}
                    </div>
                    {pendingDirectories.map(directory => <div key={directory.requestId} data-agent-pending tabIndex={-1}>
                        <AgentDirectoryApproval directory={directory} revision={chat.fileScope.revision}
                            deviceLabel={hasDevice ? undefined : requestDevices.selected.find(device => device.id === directory.deviceRef)?.name || directory.deviceRef || undefined}
                            disabled={!agentEnabled || !isConnected || chat.hydrating}
                            busy={chat.contextUpdating} onUpdate={updateDirectory} />
                    </div>)}
                    <AgentBackgroundTasks key={`tasks:${permissionHistoryKey}`}
                        open={taskPanelSession === permissionHistoryKey}
                        onOpenChange={open => setTaskPanelSession(open ? permissionHistoryKey : null)}
                        commands={chat.commandTasks} providers={chat.backgroundTasks} tools={chat.tools}
                        connected={isConnected} canCancelProvider={featureProfile.background_task_cancel}
                        cancelling={chat.taskCancelling} onCancel={chat.cancelTask} />
                    {(hasDevice || personalScope) && <AgentFileScope key={`directories:${permissionHistoryKey}`} scope={chat.fileScope} automaticApproval={automaticApproval} decisionPause={pause}
                        deskId={deskId} sessionTargetId={hasDevice && chat.sessionTargetReady ? (chat.sessionTarget?.target_id ?? null) : undefined}
                        devices={hasDevice ? undefined : requestDevices.selected}
                        connectionFor={requestDevices.connectionFor}
                        open={directorySession === permissionHistoryKey} onOpenChange={open => setDirectorySession(open ? permissionHistoryKey : null)}
                        disabled={!agentEnabled || !isConnected || chat.hydrating || chat.contextUpdating || chat.readOnlySession} onUpdate={updateDirectory}
                        showPendingActions={false} onPendingJump={id => jumpToPending(`agent-directory-${id}`)} />}
                    <div data-agent-pending={pendingPermissionCount > 0 ? '' : undefined} tabIndex={-1}>
                    <AgentPermissionRecords approvalRecords={featureProfile.approval_delegation ? <ApprovalReviews onLocate={record => {
                            if (record.task) {
                                subagents.open(record.task);
                                if (record.source_kind === 'directory_proposal') setChildPanel({ subagentId: record.task.subagent_id, panel: 'directories' });
                            } else {
                                subagents.close();
                                if (record.source_kind === 'directory_proposal') setDirectorySession(permissionHistoryKey);
                            }
                            setPermissionHistorySession(null);
                        }} session={chat.sessionId ?? null} open={permissionHistorySession === permissionHistoryKey}/> : undefined} key={permissionHistoryKey} requests={chat.permissionRequests} automaticApproval={automaticApproval}
                        open={permissionHistorySession === permissionHistoryKey}
                        onOpenChange={(open) => setPermissionHistorySession(open ? permissionHistoryKey : null)}
                        decisions={{
                            canDecide: request => featureProfile.permission_decision && request.inputRevision === chat.inputRevision,
                            disabled: !agentEnabled || !isConnected || chat.hydrating || chat.turnRunning || chat.permissionUpdating,
                            onDecide: chat.decidePermissionItems,
                        }}>
                            {(request) => (
                                <AgentPermissionRequest key={`${permissionHistoryKey}:${request.requestId}:${request.inputRevision}`}
                                    request={request} canDecide={featureProfile.permission_decision && request.inputRevision === chat.inputRevision}
                                    disabled={!agentEnabled || !isConnected || chat.hydrating || chat.turnRunning}
                                    busy={chat.permissionUpdating} waitingForTurn={chat.turnRunning}
                                    interactive={featureProfile.exec_pty ? {
                                        runId: chat.runId,
                                        browserConnectionId: chat.browserConnectionId,
                                        deviceId: stableDeviceId,
                                    } : undefined}
                                    onDecide={chat.decidePermissionItems} />
                            )}
                    </AgentPermissionRecords>
                    </div>
                    {hasDevice && featureProfile.exec_pty && Object.entries(exec.entries).map(([row, entry]) => {
                        const rowIndex = Number(row);
                        return (
                            <div key={row} data-testid="ai-agent-exec">
                                <ExecLifecycle
                                    entry={entry}
                                    onApprove={() => exec.approve(rowIndex)}
                                    onReject={() => exec.reject(rowIndex)}
                                    onCancel={() => exec.cancel(rowIndex)}
                                    onDismiss={() => exec.dismiss(rowIndex)}
                                    ptyClient={exec.ptyClient(rowIndex)}
                                    approvalDisabled={!agentEnabled}
                                />
                            </div>
                        );
                    })}
                    {chat.steerWaiting && <p role="status" className="text-sm text-muted-foreground">{t('pages.aiAgent.steerWaiting')}</p>}
                    <AgentQueuedMessages items={chat.queuedMessages} onCancel={chat.cancelQueuedRequest}
                        onSteer={chat.steerQueuedRequest}
                        steerTarget={composerDisabled || chat.stopping ? null : chat.steerTarget}
                        steerable={chat.steerableRequests} promotions={chat.promotions} />
                    {chat.error && (
                        <Alert variant="destructive">
                            <AlertTitle>{t(chat.error === 'history_restore_failed'
                                ? 'pages.aiAgent.history.restoreError' : 'pages.aiAgent.chatErrorTitle')}</AlertTitle>
                            <AlertDescription>{chat.error === 'history_restore_failed' ? (
                                <div className="flex gap-2">
                                    <Button type="button" variant="outline" size="sm" onClick={chat.refreshSnapshot}>
                                        {t('pages.aiAgent.history.retry')}
                                    </Button>
                                    <Button type="button" variant="outline" size="sm" onClick={() => resetConversation()}>
                                        {t('pages.aiAgent.newConversation')}
                                    </Button>
                                </div>
                            ) : chat.error === 'selected_context_expired' ? t('pages.aiAgent.selectedContextExpired') : chat.error}</AlertDescription>
                        </Alert>
                    )}
                    {pause && chat.status === 'resuming' && !chat.turnRunning && !chat.mainStopped && !chat.error && (
                        <p role="status" className="text-sm text-muted-foreground">{t('pages.aiAgent.waitingToResume')}</p>
                    )}
                    {chat.sessionId && pause?.ownerQuestion && <AgentOwnerQuestion key={pause.ownerQuestion.waitId} session={chat.sessionId} wait={pause.ownerQuestion} refresh={chat.refreshSnapshot} />}
                    </div>
                    </div>
                    {showJumpToLatest && (
                        <Button type="button" variant="outline" size="icon" onClick={jumpToLatest}
                            className="agent-jump-action absolute bottom-3 right-3 rounded-full bg-background shadow-md"
                            aria-label={t('pages.aiAgent.scrollToLatest')}
                            title={t('pages.aiAgent.scrollToLatest')}>
                            <ArrowDown className="h-4 w-4" />
                        </Button>
                    )}
                    </div>
                    {!subagents.selected && <AgentRunningCommands key={`running:${permissionHistoryKey}`} commands={chat.commandTasks}
                        connected={isConnected} cancelling={chat.taskCancelling} onCancel={chat.cancelTask} />}
                    {!subagents.selected && chat.taskStatusProjection && chat.taskStatusProjection.items.length > 0 && (
                        <AgentTaskStatusBar projection={chat.taskStatusProjection} />
                    )}
                    {pendingHandoffConflict && (
                        <div className="mx-auto w-full max-w-[840px] shrink-0 space-y-2 rounded-lg border border-primary/40 bg-muted/40 p-3 text-xs">
                            <p className="font-medium">{t('pages.desktopAssist.handoffConflictTitle')}</p>
                            <p className="text-muted-foreground">
                                {t('pages.desktopAssist.handoffConflictAttachments', {
                                    items: pendingHandoffConflict.existingStates.join('、'),
                                })}
                            </p>
                            <div className="flex flex-wrap gap-2">
                                <Button
                                    type="button"
                                    size="sm"
                                    onClick={() => {
                                        setQuestion(stripSecretPlaceholders(pendingHandoffConflict.handoff.draftText));
                                        setPendingHandoffConflict(null);
                                        setHandoffNotice(t('pages.desktopAssist.handoffDraftApplied'));
                                        goalReplyRef.current?.focus();
                                    }}
                                >
                                    {t('pages.desktopAssist.handoffReplace')}
                                </Button>
                                <Button
                                    type="button"
                                    size="sm"
                                    variant="outline"
                                    onClick={() => {
                                        const sanitized = stripSecretPlaceholders(pendingHandoffConflict.handoff.draftText);
                                        setQuestion(prev => (prev.trim() ? `${prev.trimEnd()}\n\n${sanitized}` : sanitized));
                                        setPendingHandoffConflict(null);
                                        setHandoffNotice(t('pages.desktopAssist.handoffDraftApplied'));
                                        goalReplyRef.current?.focus();
                                    }}
                                >
                                    {t('pages.desktopAssist.handoffAppend')}
                                </Button>
                                <Button
                                    type="button"
                                    size="sm"
                                    variant="ghost"
                                    onClick={() => setPendingHandoffConflict(null)}
                                >
                                    {t('pages.desktopAssist.handoffCancel')}
                                </Button>
                            </div>
                        </div>
                    )}
                    {handoffNotice && !pendingHandoffConflict && (
                        <p role="status" className="mx-auto w-full max-w-[840px] shrink-0 text-xs text-muted-foreground">
                            {handoffNotice}
                        </p>
                    )}
                    {chat.readOnlySession ? (
                        <div data-testid="agent-readonly-footer" className="mx-auto flex w-full max-w-[840px] shrink-0 flex-wrap items-center justify-between gap-2 rounded-xl border bg-muted/40 px-3 py-2 text-xs text-muted-foreground">
                            <span className="flex items-center gap-1.5">
                                {chat.isCollaborationSession && <Eye className="size-4 shrink-0 text-primary" aria-hidden="true" />}
                                {t(chat.isCollaborationSession ? 'pages.aiAgent.history.collabReadOnly' : 'pages.aiAgent.history.readOnlyNotice')}
                            </span>
                            <div className="flex items-center gap-1.5">
                                <Button type="button" variant="ghost" size="sm" onClick={() => chat.refreshSnapshot()}>
                                    <RefreshCw className="mr-1.5 size-3.5" aria-hidden="true" />
                                    {t('pages.aiAgent.history.refresh')}
                                </Button>
                                {onBackToCollaboration && chat.isCollaborationSession && (
                                    <Button type="button" variant="outline" size="sm" onClick={onBackToCollaboration}>
                                        {t('pages.aiAgent.history.backToCollaboration')}
                                    </Button>
                                )}
                                <Button type="button" variant="outline" size="sm" onClick={() => resetConversation()}>
                                    {t('pages.aiAgent.newConversation')}
                                </Button>
                            </div>
                        </div>
                    ) : (
                    <form onSubmit={submit} className="agent-composer mx-auto w-full max-w-[840px] shrink-0 space-y-2 rounded-xl border bg-background p-3 shadow-sm transition-colors data-[drag-over=true]:border-primary data-[drag-over=true]:ring-2 data-[drag-over=true]:ring-primary/30"
                        data-drag-over={dragOverFiles || undefined}
                        onDragOver={event => {
                            if (composerDisabled || !Array.from(event.dataTransfer?.types ?? []).includes('Files')) return;
                            event.preventDefault();
                            setDragOverFiles(true);
                        }}
                        onDragLeave={event => {
                            if (!event.currentTarget.contains(event.relatedTarget as Node | null)) {
                                setDragOverFiles(false);
                            }
                        }}
                        onDrop={event => {
                            setDragOverFiles(false);
                            if (composerDisabled || !event.dataTransfer?.files?.length) return;
                            event.preventDefault();
                            addRoutedFiles(event.dataTransfer.files);
                        }}
                    >
                        <input
                            ref={fileInputRef}
                            type="file"
                            multiple
                            className="hidden"
                            data-testid="agent-upload-input"
                            onChange={event => {
                                if (event.target.files?.length) addRoutedFiles(event.target.files);
                                event.target.value = '';
                            }}
                        />
                        <input
                            ref={deviceFileInputRef}
                            type="file"
                            multiple
                            className="hidden"
                            data-testid="agent-device-upload-input"
                            onChange={event => {
                                if (event.target.files?.length && activeDeviceUploadTarget) {
                                    deviceUploads.addFiles(
                                        event.target.files,
                                        activeDeviceUploadTarget.id,
                                        activeDeviceUploadTarget.name,
                                    );
                                }
                                event.target.value = '';
                            }}
                        />
                        {dragOverFiles && (
                            <p role="status" className="text-xs font-medium text-primary">
                                {t('pages.aiAgent.uploads.dropHere')}
                            </p>
                        )}


                        {chat.checkingInputs && <AgentDeliveryCheck retrying={chat.retryingLookup} onCancel={chat.stopCheckingInputs} />}
                        {!startGoal && inputMode.disabled && <p role="status" className="text-sm text-muted-foreground">
                            {t(inputMode.stale ? 'pages.aiAgent.staleSteer' : 'pages.aiAgent.noSteer')}
                        </p>}
                        {chat.steerTarget && chat.subagents.subagents.some(child => child.unfinished_tasks > 0)
                            && <p className="text-sm text-muted-foreground">{t('pages.aiAgent.steerMainOnly')}</p>}
                        {chat.deliveryState === 'sending' && <p role="status" className="text-sm">
                            {t('pages.aiAgent.deliverySending')}
                        </p>}
                        {startGoal && !offPageReminderAvailable && (
                            <p className="text-xs text-amber-700 dark:text-amber-300">{t('pages.aiAgent.goalNoOffPageReminder')}</p>
                        )}
                        {startGoal && previousCompletedGoalId && (
                            <p className="text-xs text-muted-foreground">
                                {t('pages.aiAgent.goalContinuesPrevious', { goalId: previousCompletedGoalId })}
                            </p>
                        )}
                        <AgentSubagentApprovalNotice agents={subagents} />
                        {chat.mainStopped && <Button type="button" variant="outline" size="sm"
                            disabled={chat.resumingQueue} onClick={() => void chat.resumeQueue()}>
                            {t('pages.aiAgent.resumeQueue')}
                        </Button>}
                        <AgentFailedRequests failed={chat.failedRequests} waitingIds={chat.waitingRequestIds} />
                        {hasExternalReadiness ? (
                            !externalReadiness.isPending && !externalReadiness.ready && externalReadiness.message && (
                                <p role="status" className="text-sm text-muted-foreground">
                                    {externalReadiness.message}
                                    {externalReadiness.action && (
                                        <>
                                            {' '}
                                            <Link to={externalReadiness.action.to} {...newTab} className="text-primary underline-offset-4 hover:underline">
                                                {externalReadiness.action.label}
                                            </Link>
                                        </>
                                    )}
                                </p>
                            )
                        ) : (
                            provider.isSuccess && modelMissing && (
                                <p role="status" className="text-sm text-muted-foreground">
                                    {t('pages.aiAgent.modelNotConfigured')}{' '}
                                    <Link to="/system/ai-model" {...newTab} className="text-primary underline-offset-4 hover:underline">
                                        {t('pages.aiAgent.configureModel')}
                                    </Link>
                                </p>
                            )
                        )}
                        <AgentComposerUploads items={uploads.items} limitError={uploads.limitError} onRemove={uploads.removeFile} />
                        <AgentComposerDeviceUploads
                            items={deviceUploads.items}
                            limitError={deviceUploads.limitError}
                            onCancel={deviceUploads.cancelFile}
                            onRetry={deviceUploads.retryFile}
                            onRemove={deviceUploads.removeFile}
                        />
                        <AgentSlashSkillPopover
                            skills={slashCandidates}
                            activeIndex={slashActiveIndex}
                            onHover={setSlashActiveIndex}
                            onSelect={selectSlashSkill}
                        />
                        <AgentSelectedSkillChips
                            items={selectedSkills}
                            disabled={composerDisabled}
                            onChangeArguments={(skillRef, value) => setSelectedSkills(current =>
                                current.map(item => item.skill.skillRef === skillRef ? { ...item, arguments: value } : item),
                            )}
                            onRemove={skillRef => setSelectedSkills(current =>
                                current.filter(item => item.skill.skillRef !== skillRef),
                            )}
                        />
                        <div className="agent-composer-controls">
                            <AgentComposerInput
                                ref={goalReplyRef}
                                sendDisabled={sendDisabled}
                                value={question}
                                onCompositionStart={() => inputMode.setComposing(true)}
                                onCompositionEnd={() => inputMode.setComposing(false)}
                                secretKeys={secretKeys}
                                onChange={(event) => { setSlashDismissedFor(null); setQuestion(event.target.value); }}
                                onPaste={(event) => {
                                    if (composerDisabled) return;
                                    const pastedImages: File[] = [];
                                    for (const item of Array.from(event.clipboardData?.items ?? [])) {
                                        if (item.kind !== 'file') continue;
                                        const file = item.getAsFile();
                                        if (file && isImageFile(file)) pastedImages.push(file);
                                    }
                                    if (!pastedImages.length) {
                                        for (const file of Array.from(event.clipboardData?.files ?? [])) {
                                            if (isImageFile(file)) pastedImages.push(file);
                                        }
                                    }
                                    if (!pastedImages.length) return;
                                    if (!event.clipboardData?.getData('text/plain')) event.preventDefault();
                                    uploads.addFiles(pastedImages);
                                }}
                                onKeyDown={(event) => {
                                    if (!slashMatch || !slashCandidates.length) return;
                                    const visibleCount = Math.min(8, slashCandidates.length);
                                    if (event.key === 'ArrowDown') {
                                        event.preventDefault();
                                        setSlashActiveIndex(index => (index + 1) % visibleCount);
                                    } else if (event.key === 'ArrowUp') {
                                        event.preventDefault();
                                        setSlashActiveIndex(index => (index - 1 + visibleCount) % visibleCount);
                                    } else if (event.key === 'Escape') {
                                        event.preventDefault();
                                        setSlashDismissedFor(question);
                                    } else if ((event.key === 'Enter' || event.key === 'Tab') && !event.shiftKey && !event.ctrlKey && !event.metaKey) {
                                        event.preventDefault();
                                        const picked = slashCandidates[Math.min(slashActiveIndex, visibleCount - 1)];
                                        if (picked) selectSlashSkill(picked);
                                    }
                                }}
                                placeholder={t('pages.aiAgent.questionPlaceholder')}
                                disabled={composerDisabled}
                                className="min-h-16 max-h-40 w-full resize-y rounded-md border-0 bg-background px-3 py-2 shadow-sm outline-none placeholder:text-muted-foreground focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50"
                            />
                            <div className="agent-composer-tools flex min-w-0 flex-wrap items-center gap-1">
                                {terminal && (
                                    terminal.available && canIncludeOutput(chat.sessionTarget?.target_id)
                                        ? <Button type="button" size="sm" variant={terminal.included ? 'secondary' : 'outline'}
                                            aria-pressed={terminal.included} onClick={terminal.toggle}>
                                            {terminal.included && <Check aria-hidden="true" />}
                                            {t('pages.deskTerminal.agent.output')}
                                        </Button>
                                        : <span className="px-2 text-xs text-muted-foreground">
                                            {t('pages.deskTerminal.agent.outputUnavailable')}
                                        </span>
                                )}
                                <AgentComposerMenu
                                    key={`${permissionHistoryKey}:${subagents.selected?.subagent_id ?? 'main'}`}
                                    sections={menuSections}
                                    onUploadFiles={composerDisabled ? undefined : () => fileInputRef.current?.click()}
                                    onUploadDeviceFiles={composerDisabled || !activeDeviceUploadTarget
                                        ? undefined
                                        : () => deviceFileInputRef.current?.click()}
                                    onContext={hasDevice || issueSources ? () => setPanel('context') : undefined}
                                    goal={(hasDevice || personalScope) ? {
                                        checked: startGoal, disabled: !agentEnabled || chat.turnRunning || !!chat.deliveryState,
                                        onCheckedChange: checked => { setStartGoal(checked); setPreviousCompletedGoalId(null); },
                                        summary: startGoal && goalBudgetPolicy ? <GoalLimitsSummary policy={goalBudgetPolicy} /> : undefined,
                                    } : undefined}
                                />
                                {personalScope && deviceUploadTargets.length > 1 && (
                                    <DropdownMenu>
                                        <DropdownMenuTrigger asChild>
                                            <Button type="button" variant="outline" size="sm" className="min-w-0 max-w-44" disabled={composerDisabled}>
                                                <HardDriveUpload className="h-4 w-4 shrink-0" aria-hidden="true" />
                                                <span className="truncate">{activeDeviceUploadTarget?.name}</span>
                                            </Button>
                                        </DropdownMenuTrigger>
                                        <DropdownMenuContent align="start">
                                            {deviceUploadTargets.map(device => (
                                                <DropdownMenuItem
                                                    key={device.id}
                                                    onSelect={() => setDeviceUploadChoice(device.id)}
                                                >
                                                    <Check className={device.id === activeDeviceUploadTarget?.id ? 'text-primary' : 'invisible'} aria-hidden="true" />
                                                    {device.name}
                                                </DropdownMenuItem>
                                            ))}
                                        </DropdownMenuContent>
                                    </DropdownMenu>
                                )}
                                {secretsAvailable && <SecretInsertButton target={goalReplyRef} count={secretKeys.size} onInsert={insertSecret}
                                    disabled={!agentEnabled || !isConnected || chat.hydrating || chat.contextUpdating || modelMissing} />}
                                {startGoal && personalScope && <DropdownMenu>
                                    <DropdownMenuTrigger asChild><Button type="button" variant="outline" size="sm">
                                        {goalDevice?.name || t('pages.aiAgent.goalSelectDevice')}
                                    </Button></DropdownMenuTrigger>
                                    <DropdownMenuContent>
                                        {requestDevices.selected.map(device => <DropdownMenuItem key={device.id}
                                            onSelect={() => setGoalTargetRef(device.id)}>{device.name}</DropdownMenuItem>)}
                                    </DropdownMenuContent>
                                </DropdownMenu>}
                                {personalScope && <AgentRequestDevices selected={requestDevices.selected}
                                    disabled={!requestDevices.ready || chat.hydrating} onChange={requestDevices.update} />}
                                {personalScope && requestDevices.error && <Button type="button" variant="ghost" size="sm"
                                    aria-label={t(requestDevices.error)} onClick={requestDevices.reload}>
                                    <RefreshCw className="h-4 w-4" aria-hidden="true" />
                                </Button>}
                                {!hasDevice && selectedIssues.length > 0 && <Button type="button" variant="ghost" size="sm" onClick={() => setPanel('context')}>
                                    {t('pages.aiAgent.issueSources.selected', { count: selectedIssues.length })}
                                </Button>}
                                {(hasDevice || noReview || automaticApproval) && <AgentComposerStatus automaticApproval={automaticApproval} noReview={noReview}
                                    onApprovalSettings={() => setApprovalSettingsOpen(true)}
                                    contextCount={selectedContextCount} onContext={() => setPanel('context')} startGoal={startGoal}
                                    onClearGoal={() => { setStartGoal(false); setPreviousCompletedGoalId(null); }} />}
                            </div>
                            <div className="agent-composer-send flex flex-wrap items-center justify-end gap-1">
                                <AgentContextMeter usage={chat.contextUsage} draft={question} />
                                <AgentComposerActions turnRunning={chat.turnRunning} canStop={chat.canStop}
                                    stopping={chat.stopping} onStop={chat.stop}
                                    mode={canQueueInput && inputMode.visible ? inputMode.mode : undefined}
                                    canSteer={!!chat.steerTarget} onModeChange={inputMode.choose}
                                    allowQueue={canQueueInput}
                                    sendDisabled={sendDisabled} />
                            </div>
                        </div>
                    </form>
                    )}
                    </div>
                    <div role="tabpanel" id="agent-child-panel" hidden={!subagents.selected} aria-labelledby={subagents.selected ? `agent-tab-${subagents.selected.subagent_id}` : undefined}
                        className={subagents.selected ? 'flex min-h-0 flex-1 flex-col' : 'hidden'}>
                    <AgentSubagents key={subagents.selected?.subagent_id} agents={subagents} connected={isConnected}
                        panel={childPanel?.subagentId === subagents.selected?.subagent_id ? childPanel?.panel ?? null : null}
                        onPanelChange={setSelectedChildPanel} deskId={deskId}
                        defaultDeviceRef={defaultDeviceRef}
                        onOpenDeviceFile={filePreview.openDeviceFile}
                        onDeviceSettings={() => setDeviceSettingsOpen(true)}
                        onApprovalSettings={featureProfile.approval_delegation ? () => setApprovalSettingsOpen(true) : undefined}
                        sessionTargetId={chat.sessionTargetReady ? (chat.sessionTarget?.target_id ?? null) : undefined}
                        capabilityList={<AgentCapabilityList entries={capabilities.snapshot?.entries ?? []}
                            loading={capabilities.loading} error={Boolean(capabilities.error)}
                            refreshDisabled={!agentEnabled || !isConnected} onRefresh={capabilities.refresh} />}
                        exportBackup={exportSessionBackup}
                        viewChanges={canViewChanges ? viewSessionChanges : undefined}
                        canDecide={agentEnabled && featureProfile.permission_decision}
                        interactive={featureProfile.exec_pty ? { browserConnectionId: chat.browserConnectionId, deviceId: stableDeviceId } : undefined} />
                    </div>
                    <AgentConversationTabs agents={subagents}
                        mainNeedsApproval={pendingCount > 0 || Object.values(exec.entries).some(entry => entry.phase === 'awaiting')} />
                    <AgentStopConfirmation open={chat.stopConfirmation !== null} busy={chat.stopping}
                        onDismiss={chat.dismissStopConfirmation} onConfirm={chat.confirmStop} />
                    <AgentAttachments sessionId={chat.sessionId} open={attachmentsOpen}
                        onOpenChange={setAttachmentsOpen} showTrigger={false} />
                    <AgentSecrets sessionId={chat.sessionId} open={secretsOpen} onOpenChange={setSecretsOpen} />
                    <AgentFilePreviewHost {...filePreview.hostProps} />
                    <AgentDeviceUploadHost {...deviceUploads.hostProps} />
                    <Sheet open={goalDetailsOpen} onOpenChange={setGoalDetailsOpen}>
                        <SheetContent className="w-full overflow-y-auto sm:max-w-xl" onCloseAutoFocus={event => {
                            if (goalComposerRequested.current) {
                                event.preventDefault();
                                goalComposerRequested.current = false;
                                goalReplyRef.current?.focus();
                            }
                        }}>
                            <SheetHeader><SheetTitle>{t('pages.aiAgent.goalStart')}</SheetTitle></SheetHeader>
                    {chat.goal && (
                        <div data-testid="ai-agent-goal" className="rounded-md border bg-muted/30 px-3 py-2 text-xs">
                            <div className="flex items-center justify-between gap-2">
                                <span className="min-w-0 truncate font-medium" title={chat.goal.goalText}>{chat.goal.goalText}</span>
                                <Badge variant="outline">{t(`pages.aiAgent.goalStates.${chat.goal.state}`)}</Badge>
                            </div>
                            <p className="mt-1 text-muted-foreground">
                                {t('pages.aiAgent.goalUsage', {
                                    slices: chat.goal.usedSlices,
                                    sliceLimit: chat.goal.limits.slices === null ? t('pages.aiAgent.goalBudgetDisabled') : chat.goal.limits.slices,
                                    tokens: chat.goal.usedModelTokens,
                                    tokenLimit: chat.goal.limits.modelTokens === null ? t('pages.aiAgent.goalBudgetDisabled') : chat.goal.limits.modelTokens,
                                })}
                            </p>
                            <p className="mt-1 text-muted-foreground">
                                {t('pages.aiAgent.goalBudgetUsage', {
                                    modelCalls: chat.goal.usedModelCalls,
                                    modelCallLimit: chat.goal.limits.modelCalls === null ? t('pages.aiAgent.goalBudgetDisabled') : chat.goal.limits.modelCalls,
                                    toolCalls: chat.goal.usedToolCalls,
                                    toolCallLimit: chat.goal.limits.toolCalls === null ? t('pages.aiAgent.goalBudgetDisabled') : chat.goal.limits.toolCalls,
                                    activeMinutes: Math.floor(chat.goal.usedActiveTimeMs / 60_000),
                                    activeMinuteLimit: chat.goal.limits.activeTimeMs === null ? t('pages.aiAgent.goalBudgetDisabled') : Math.floor(chat.goal.limits.activeTimeMs / 60_000),
                                })}
                            </p>
                            <p className="mt-1 text-muted-foreground">
                                {t('pages.aiAgent.goalIdentity', {
                                    revision: chat.goal.goalRevision,
                                    device: chat.goal.deviceId,
                                    deadline: chat.goal.deadlineUnixMs === null ? t('pages.aiAgent.goalBudgetDisabled')
                                        : new Date(chat.goal.deadlineUnixMs).toLocaleString(),
                                })}
                            </p>
                            {chat.goal.checkpointSummary && <p className="mt-1 line-clamp-2">{t('pages.aiAgent.goalCheckpoint', { summary: chat.goal.checkpointSummary })}</p>}
                            {chat.goal.previousCompletedGoalId && <p className="mt-1 text-muted-foreground">
                                {t('pages.aiAgent.goalContinuesPrevious', { goalId: chat.goal.previousCompletedGoalId })}
                                {chat.goal.previousCompletionSummary && ` · ${chat.goal.previousCompletionSummary}`}
                            </p>}
                            {chat.goal.statusReason && <p className="mt-1 text-muted-foreground">{t(`pages.aiAgent.goalReasons.${chat.goal.statusReason}`, { defaultValue: chat.goal.statusReason })}</p>}
                            {chat.goal.nextAttemptUnixMs && <p className="mt-1 text-muted-foreground">
                                {t('pages.aiAgent.goalNextAttempt', { time: new Date(chat.goal.nextAttemptUnixMs).toLocaleString() })}
                            </p>}
                            {!subagents.selected && !['completed', 'failed', 'cancelled'].includes(chat.goal.state) && (
                                <div className="mt-2 flex flex-wrap gap-2">
                                    {chat.goal.state === 'waiting_user' && <Button size="sm" variant="outline"
                                        disabled={chat.goalUpdating || chat.turnRunning || !isConnected}
                                        onClick={focusGoalComposer}>
                                        {t('pages.aiAgent.goalReply')}</Button>}
                                    {goalPlanningAction(chat.goal) && <Button size="sm" variant="outline"
                                        disabled={chat.goalUpdating || chat.turnRunning || Boolean(chat.pendingGoalOpenRequest) || !isConnected}
                                        onClick={() => void chat.controlGoal(goalPlanningAction(chat.goal!)!)}>
                                        {t(chat.goal.state === 'paused' ? chat.goal.pauseReason === 'stalled' ? 'pages.aiAgent.goalRetry' : 'pages.aiAgent.goalResume' : 'pages.aiAgent.goalPause')}
                                    </Button>}
                                    <Button size="sm" variant="destructive" disabled={chat.goalUpdating || chat.turnRunning || !isConnected}
                                        onClick={() => void chat.controlGoal('cancel')}>{t('pages.aiAgent.goalCancel')}</Button>
                                </div>
                            )}
                            {!subagents.selected && chat.goal.state === 'completed' && !chat.pendingGoalOpenRequest && <Button type="button" size="sm" variant="outline" className="mt-2"
                                disabled={chat.turnRunning || !!chat.deliveryState}
                                onClick={() => { setGoalDetailsOpen(false); continueCompletedGoal(); }}>
                                {t('pages.aiAgent.goalStillIncomplete')}
                            </Button>}
                        </div>
                    )}
                        </SheetContent>
                    </Sheet>
                    <Sheet open={approvalSettingsOpen} onOpenChange={setApprovalSettingsOpen}>
                        <SheetContent className="w-full overflow-y-auto sm:max-w-xl">
                            <SheetHeader><SheetTitle>{t('pages.aiAgent.approvalMode.title')}</SheetTitle></SheetHeader>
                            {approvalSettingsOpen && approvalSettingsAvailable && (
                                <><AgentAutomaticApproval chat={chat} enabled={agentEnabled} connected={isConnected} initializeEmpty={!personalScope} />
                                {approvalAccess.allowed && <Button type="button" variant="outline" className="mt-3" onClick={() => { setApprovalSettingsOpen(false); if (subagents.selected) setSelectedChildPanel('permissions'); else setPermissionHistorySession(permissionHistoryKey); }}><ListTree className="mr-2 size-4"/>{t('approval.records')}</Button>}</>
                            )}
                        </SheetContent>
                    </Sheet>
                    <Sheet open={changesView !== null} onOpenChange={open => { if (!open) setChangesView(null); }}>
                        <SheetContent className="w-full overflow-y-auto sm:max-w-2xl">
                            <SheetHeader><SheetTitle>{t('pages.fileRecovery.viewChanges')}</SheetTitle></SheetHeader>
                            {changesView && recoveryConnection && <div className="mt-4">
                                <FileRecoveryRecordDetail key={`${changesView.session}:${changesView.id}`}
                                    requests={remoteRecordRequests({ connection: deskId, device_id: recoveryConnection.device_id },
                                        changesView.session, changesView.id)} />
                            </div>}
                        </SheetContent>
                    </Sheet>
                    <Sheet open={deviceSettingsOpen} onOpenChange={setDeviceSettingsOpen}>
                        <SheetContent className="w-full sm:max-w-md">
                            <SheetHeader><SheetTitle>{t('pages.aiAgent.workspace.deviceSettings')}</SheetTitle></SheetHeader>
                            <p className="mt-4 text-sm">{t(agentEnabled
                                ? 'pages.aiAgent.workspace.agentOnDeviceEnabled'
                                : 'pages.aiAgent.workspace.agentOnDeviceDisabled')}</p>
                            <p className="mt-2 text-sm text-muted-foreground">{t('pages.aiAgent.workspace.deviceSettingsOwnerOnly')}</p>
                        </SheetContent>
                    </Sheet>
                    <AgentSchedules key={permissionHistoryKey} sessionId={chat.sessionId ?? null} open={schedulesOpen} onOpenChange={setSchedulesOpen} deviceId={stableDeviceId} />
                </CardContent>
            </Card>
        </>
    );
}

function AiAgentLivePage({
    featureProfile: suppliedFeatureProfile,
    personalScope,
}: {
    featureProfile?: AiAgentFeatureProfile | null;
    personalScope?: string;
}) {
    const target = useOptionalDeviceTarget();
    const deskId = target?.connectionId;
    const [searchParams] = useSearchParams();
    const { t } = useTranslation();
    const serverInfo = useQueryServerInfo({ query: { enabled: suppliedFeatureProfile === undefined } });
    const featureProfile = suppliedFeatureProfile === undefined
        ? serverInfo.data?.data?.ai_agent ?? null
        : suppliedFeatureProfile;
    const restricted = useRestrictedSession(deskId);
    const connection = target?.connection;

    if (suppliedFeatureProfile === undefined && serverInfo.isLoading) {
        return <div className="p-6"><Skeleton className="h-64 w-full" /></div>;
    }

    if (!hasAiAgentBrowserEntry(featureProfile)) {
        return (
            <div className="mx-auto max-w-3xl p-6">
                <Alert>
                    <AlertTitle>{t('pages.aiAgent.unavailableTitle')}</AlertTitle>
                    <AlertDescription>
                        {t('pages.aiAgent.unavailableDescription')}
                    </AlertDescription>
                </Alert>
            </div>
        );
    }

    if (restricted.isRestricted) {
        return (
            <div className="mx-auto max-w-3xl p-6">
                <Alert variant="destructive">
                    <AlertTitle>{t('pages.aiAgent.ownerOnlyTitle')}</AlertTitle>
                    <AlertDescription>{t('pages.aiAgent.ownerOnly')}</AlertDescription>
                </Alert>
            </div>
        );
    }

    if (personalScope) {
        return <div className="absolute inset-0 flex min-w-0 flex-col gap-2 overflow-hidden">
            <AiAgentWorkspace key={personalScope} personalScope={personalScope}
                initialConversationId={searchParams.get('conversation')} backTo="/ai-agent/conversations"
                deskId="" stableDeviceId=""
                featureProfile={featureProfile} agentEnabled />
        </div>;
    }

    if (!deskId || !connection) {
        return (
            <div className="mx-auto max-w-3xl p-6">
                <Alert variant="destructive">
                    <AlertTitle>{t('pages.deskDashboard.notFound')}</AlertTitle>
                    <AlertDescription>{t('pages.deskDashboard.notFoundDesc')}</AlertDescription>
                </Alert>
            </div>
        );
    }

    return (
        <div className="absolute inset-0 flex min-w-0 flex-col gap-2 overflow-hidden">
            <AiAgentWorkspace
                backTo={target!.basePath}
                initialConversationId={searchParams.get('conversation')}
                deskId={deskId}
                stableDeviceId={connection.device_id ?? ''}
                featureProfile={featureProfile}
                agentEnabled={isAiAgentEnabled(connection.ai_agent_settings)}
            />
        </div>
    );
}

/** History is selected before mounting any live connection or approval hook. */
export default function AiAgentPage(props: { featureProfile?: AiAgentFeatureProfile | null; personalScope?: string }) {
    const [query] = useSearchParams();
    return query.has('source') ? <AgentConversationHistory sourceId={query.get('source') ?? ''}
        expectedRevision={query.has('revision') ? Number(query.get('revision')) : undefined} /> : <AiAgentLivePage {...props} />;
}

export function PersonalAiAgentPage({ enabled = true }: { enabled?: boolean }) {
    const user = useGetCurrentUser();
    const [query] = useSearchParams();
    if (query.has('source')) return <AiAgentPage />;
    if (enabled && user.isLoading) return <div className="p-6"><Skeleton className="h-64 w-full" /></div>;
    const account = user.data?.data;
    const personalScope = enabled && account && account.target_connection_id == null
        ? `personal:${account.user_id ?? 'owner'}` : undefined;
    return <AiAgentPage personalScope={personalScope} />;
}
