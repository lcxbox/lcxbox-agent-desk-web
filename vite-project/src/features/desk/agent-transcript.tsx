import { Bot, Paperclip } from 'lucide-react';
import { Fragment, memo, useEffect, useMemo, useRef, useState, type ComponentProps } from 'react';
import { matchesAgentMessage, type AgentMessageFocus } from './agent-message-history';
import { useTranslation } from 'react-i18next';
import { MarkdownContent } from '@/components/markdown-content';
import type { DeviceFileLinkTarget } from '@/components/markdown-device-file-links';
import { SecretText } from '@/components/secret-placeholder';
import { Button } from '@/components/ui/button';
import { formatBytes } from '@/lib/utils';
import { agentCitations } from './agent-data-api';
import { extractKnownDeviceFiles } from './agent-device-files';
import type { AgentFileScopeView } from './agent-file-scope';
import type { ContextNoticeDto } from '@/services/types';
import type { AiAgentMessage, AiAgentToolActivity } from './use-ai-agent-chat';
import { AgentImages } from './agent-images';
import { AgentReasoning } from './agent-reasoning';
import { AgentToolGroup } from './agent-tool-group';
import { AgentToolCall } from './agent-tool-call';
import { AgentCommandResult } from './agent-command-result';
import { AgentAttachments, AgentResultAttachments } from './agent-attachments';
import { AgentContextNotices, noticeMessageId, type ContextSummarySourceNavigation } from './agent-context-notices';

const EMPTY_NOTICES: ContextNoticeDto[] = [];

/** Main and delegated sessions share presentation, never their input authority. */
/** Memoized: typing in the composer re-renders the page, not the transcript. */
export const AgentTranscript = memo(function AgentTranscript({
    sessionId,
    messages,
    tools,
    running,
    evidence = [],
    notices = [],
    displayNameForTool,
    exportBackup,
    viewChanges,
    focus: requestedFocus,
    readOnly = false,
    revealSource,
    deviceAliases,
    fileScope,
    defaultDeviceRef,
    onOpenDeviceFile,
}: {
    focus?: AgentMessageFocus; readOnly?: boolean;
    /** Loads earlier history until a summarized source is present. */
    revealSource?: (messageId: string) => Promise<boolean>;
    sessionId?: string; messages: AiAgentMessage[]; tools: AiAgentToolActivity[]; running: boolean;
    evidence?: ComponentProps<typeof AgentImages>['evidence']; notices?: ContextNoticeDto[]; displayNameForTool?: (name: string) => string;
    exportBackup?: (id: string) => Promise<void>;
    /** Opens a device backup record of this session. */
    viewChanges?: (id: string) => void;
    deviceAliases?: Readonly<Record<string, string>>;
    fileScope?: AgentFileScopeView;
    defaultDeviceRef?: string | null;
    onOpenDeviceFile?: (target: DeviceFileLinkTarget) => void;
}) {
    const { t } = useTranslation();
    const interactiveDeviceFiles = !readOnly && Boolean(onOpenDeviceFile);
    const knownDeviceFiles = useMemo(
        () => (interactiveDeviceFiles
            ? extractKnownDeviceFiles({ fileScope, tools, defaultDeviceRef })
            : undefined),
        [interactiveDeviceFiles, fileScope, tools, defaultDeviceRef],
    );
    // A summary source jump temporarily takes over the requested focus.
    const [sourceFocus, setSourceFocus] = useState<AgentMessageFocus>();
    const [selectedUploadId, setSelectedUploadId] = useState<string | null>(null);
    useEffect(() => {
        setSourceFocus(undefined);
        setSelectedUploadId(null);
    }, [requestedFocus?.messageId, sessionId]);
    const focus = sourceFocus ?? requestedFocus;
    const loaded = (id: string) => messages.some(message => matchesAgentMessage(message, id));
    const sources: ContextSummarySourceNavigation = {
        available: id => !!revealSource || loaded(id),
        open: id => {
            if (loaded(id) || !revealSource) setSourceFocus({ messageId: id });
            else void revealSource(id).then(found => { if (found) setSourceFocus({ messageId: id }); });
        },
    };
    const focusedId = messages.find(message => message.id === focus?.messageId)?.id
        ?? messages.find(message => matchesAgentMessage(message, focus?.messageId))?.id;
    const target = useRef<HTMLDivElement | null>(null);
    useEffect(() => {
        if (focus?.scroll === false) return;
        target.current?.scrollIntoView?.({ block: 'center' });
        target.current?.focus({ preventScroll: true });
    }, [focus?.messageId, focus?.scroll, focusedId]);
    const toolByCallId = useMemo(
        () => new Map(tools.map(tool => [tool.callId, tool])),
        [tools],
    );
    const { noticesByMessageId, unmatchedNotices } = useMemo(() => {
        const grouped = new Map<string, ContextNoticeDto[]>();
        const unmatched: ContextNoticeDto[] = [];
        for (const notice of notices) {
            const id = noticeMessageId(notice, messages);
            if (!id) {
                unmatched.push(notice);
                continue;
            }
            const bucket = grouped.get(id);
            if (bucket) bucket.push(notice);
            else grouped.set(id, [notice]);
        }
        return {
            noticesByMessageId: grouped,
            unmatchedNotices: unmatched.length ? unmatched : EMPTY_NOTICES,
        };
    }, [messages, notices]);
    const callElementId = (id: string) => `agent-call-${sessionId ?? 'local'}-${id}`;
    const displayNameForCall = (id?: string) => {
        const name = id ? toolByCallId.get(id)?.name : undefined;
        return name && displayNameForTool ? displayNameForTool(name) : undefined;
    };
    const renderTranscriptMessage = (message: AiAgentMessage) => (
        <Fragment key={message.id}>
        {(message.role !== 'assistant' || message.text || message.reasoning) && <div
            key={message.id}
            id={message.role === 'tool_call' ? callElementId(message.toolCallId!) : undefined}
            tabIndex={message.id === focusedId || message.role === 'tool_call' ? -1 : undefined}
            ref={message.id === focusedId ? node => { target.current = node; } : undefined}
            data-source-anchor={message.id === focusedId || undefined}
            data-agent-message-id={message.id}
            className={`rounded-lg px-3 py-2 text-sm ${message.id === focusedId ? 'ring-2 ring-primary ring-offset-2' : ''} ${
                message.role === 'user'
                    ? 'ml-auto max-w-[90%] bg-muted'
                    : message.role === 'tool_result' ? 'w-full max-w-full border bg-muted/30 sm:max-w-[90%]' : 'w-full max-w-full bg-transparent sm:max-w-[90%]'
            }`}
        >
            {message.role === 'goal_decision' && message.goalDecision ? <div role="status" className="space-y-1 border-l-2 border-muted-foreground/40 pl-3">
                <p className="flex items-center gap-2 font-medium"><Bot className="h-4 w-4" aria-hidden="true" />
                    {t(message.goalDecision.reviewer === 'system' ? 'pages.aiAgent.goalAiReviewFailed'
                        : message.goalDecision.status === 'approved' ? 'pages.aiAgent.goalAiReviewApproved' : 'pages.aiAgent.goalAiReviewDenied')}</p>
                <p className="whitespace-pre-wrap text-muted-foreground"><SecretText text={message.text} /></p>
            </div> : message.role === 'tool_call' ? <AgentToolCall tool={message.toolCallId ? toolByCallId.get(message.toolCallId) : undefined} running={running}
                displayName={displayNameForCall(message.toolCallId)} initialOpen={message.id === focusedId} /> : message.role === 'tool_result' ? <>
                {message.permissionReason && <p className="mb-2 text-sm">{t('pages.aiAgent.permissionReasonLabel', { reason: message.permissionReason })}</p>}
                {message.toolCallId && toolByCallId.get(message.toolCallId)?.toolStatus === 'skipped' && <p className="mb-2 text-sm text-amber-700 dark:text-amber-300">{t('pages.aiAgent.historicalPermissionSkip')}</p>}
                <AgentCommandResult text={message.text} modelOutput={message.modelOutput} tool={message.toolCallId ? toolByCallId.get(message.toolCallId) : undefined} onLocateCall={message.toolCallId ? () => { const target = document.getElementById(callElementId(message.toolCallId!)); target?.scrollIntoView({ block: 'center', behavior: 'smooth' }); target?.focus({ preventScroll: true }); } : undefined} onExportBackup={exportBackup} onViewChanges={viewChanges} />
                <AgentResultAttachments sessionId={sessionId} text={message.text} />
            </> : message.role === 'assistant'
                ? <><AgentReasoning text={message.reasoning} />{message.text && <MarkdownContent
                    disableLinks
                    agentSources={agentCitations(message)}
                    deviceAliases={interactiveDeviceFiles ? deviceAliases : undefined}
                    defaultDeviceRef={interactiveDeviceFiles ? defaultDeviceRef : undefined}
                    knownDeviceFiles={knownDeviceFiles}
                    onOpenDeviceFile={interactiveDeviceFiles ? onOpenDeviceFile : undefined}
                >{message.text}</MarkdownContent>}
                    {message.citationsIncomplete && <p className="text-xs text-muted-foreground">{t('pages.aiAgent.memory.citationsIncomplete')}</p>}</>
                : <><p className="whitespace-pre-wrap">{message.id === focusedId && focus?.parts
                    ? <><SecretText text={focus.parts.before} /><mark className="bg-primary/20 text-foreground"><SecretText text={focus.parts.match} /></mark><SecretText text={focus.parts.after} /></> : <SecretText text={message.text} />}</p>
                    {message.uploads && message.uploads.length > 0 && (
                        <div className="mt-2 flex flex-wrap gap-1.5">
                            {message.uploads.map((upload, index) => (
                                <Button
                                    key={upload.attachmentId || `${message.id}-upload-${index}`}
                                    type="button"
                                    size="sm"
                                    variant="outline"
                                    className="h-7 gap-1.5 px-2 text-xs"
                                    disabled={!sessionId || !upload.attachmentId}
                                    onClick={() => upload.attachmentId && setSelectedUploadId(upload.attachmentId)}
                                >
                                    <Paperclip className="h-3 w-3 shrink-0" aria-hidden="true" />
                                    <span className="max-w-44 truncate">{upload.fileName}</span>
                                    <span className="text-muted-foreground">{formatBytes(upload.sizeBytes)}</span>
                                </Button>
                            ))}
                        </div>
                    )}
                </>}
        </div>}
        <AgentContextNotices sessionId={sessionId} sources={sources}
            notices={noticesByMessageId.get(message.id) ?? EMPTY_NOTICES} />
        </Fragment>
                        );

    return <div data-testid="agent-shared-transcript" className="min-h-48 space-y-5 py-4">
        <AgentContextNotices historical sessionId={sessionId} sources={sources}
            notices={unmatchedNotices} />
        <AgentImages key={sessionId} sessionId={sessionId} evidence={evidence} readOnly={readOnly} focusedMessageId={focusedId}
            messages={messages} toolByCallId={toolByCallId} renderMessage={renderTranscriptMessage}
            renderReasoning={message => <div className="w-full max-w-full text-sm sm:max-w-[90%]"><AgentReasoning text={message.reasoning} /></div>}
            renderToolGroup={group => <AgentToolGroup messages={group} tools={tools}
                renderMessage={renderTranscriptMessage} displayNameForTool={displayNameForTool}
                focused={group.some(message => message.id === focusedId)} />} />
        <AgentAttachments
            sessionId={sessionId}
            attachmentIds={selectedUploadId ? [selectedUploadId] : undefined}
            open={Boolean(sessionId && selectedUploadId)}
            onOpenChange={open => { if (!open) setSelectedUploadId(null); }}
            showTrigger={false}
        />
    </div>;
});
