import { AgentOpenUI } from './agent-openui';
import { Bot, Download, Square, Volume2, HardDriveUpload, Paperclip, Trash2 } from 'lucide-react';
import { Fragment, memo, useEffect, useMemo, useRef, useState, type ComponentProps } from 'react';
import { matchesAgentMessage, type AgentMessageFocus } from './agent-message-history';
import { useTranslation } from 'react-i18next';
import { MarkdownContent } from '@/components/markdown-content';
import type { DeviceFileLinkTarget } from '@/components/markdown-device-file-links';
import { SecretText } from '@/components/secret-placeholder';
import { useConfirm } from '@/components/confirm-dialog';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogTitle } from '@/components/ui/dialog';
import { previewFormat } from '@/features/file-manager/preview-format';
import { formatBytes } from '@/lib/utils';
import { deleteAgentImage, getAgentAttachment, getAgentImage } from '@/services/clients';
import { agentCitations } from './agent-data-api';
import { extractKnownDeviceFiles } from './agent-device-files';
import type { AgentFileScopeView } from './agent-file-scope';
import type { ContextNoticeDto } from '@/services/types';
import type { AgentUploadAttachmentPreview } from './use-agent-uploads';
import type { AiAgentMessage, AiAgentToolActivity } from './use-ai-agent-chat';
import { AgentImages } from './agent-images';
import { AgentReasoning } from './agent-reasoning';
import { AgentToolGroup } from './agent-tool-group';
import { AgentToolCall } from './agent-tool-call';
import { AgentCommandResult } from './agent-command-result';
import { AgentAttachments, AgentResultAttachments } from './agent-attachments';
import { AgentContextNotices, noticeMessageId, type ContextSummarySourceNavigation } from './agent-context-notices';

const EMPTY_NOTICES: ContextNoticeDto[] = [];

function imageExtensionForMime(mediaType?: string): string {
    if (mediaType === 'image/jpeg') return 'jpg';
    if (mediaType === 'image/webp') return 'webp';
    return 'png';
}

function isUploadedImage(upload: AgentUploadAttachmentPreview): boolean {
    return upload.kind === 'image' || upload.mediaType?.startsWith('image/') === true;
}

function OwnerUploadedImage({
    sessionId,
    upload,
    readOnly,
}: {
    sessionId?: string;
    upload: AgentUploadAttachmentPreview;
    readOnly: boolean;
}) {
    const { t } = useTranslation();
    const { confirm, dialog } = useConfirm();
    const [url, setUrl] = useState<string | null>(null);
    const [failed, setFailed] = useState(false);
    const [open, setOpen] = useState(false);
    const [deleting, setDeleting] = useState(false);
    const [deleted, setDeleted] = useState(false);
    const [downloading, setDownloading] = useState(false);

    const durable = Boolean(sessionId && upload.attachmentId);

    useEffect(() => {
        if (!durable || deleted) return;
        const controller = new AbortController();
        let objectUrl: string | null = null;
        setFailed(false);
        void getAgentImage(
            { session: sessionId!, attachment: upload.attachmentId },
            { responseType: 'blob', signal: controller.signal },
        ).then((data) => {
            if (controller.signal.aborted) return;
            if (!(data instanceof Blob) || !data.type.startsWith('image/')) throw new Error('Invalid image');
            objectUrl = URL.createObjectURL(data);
            setUrl(objectUrl);
        }).catch(() => {
            if (!controller.signal.aborted) setFailed(true);
        });
        return () => {
            controller.abort();
            if (objectUrl) URL.revokeObjectURL(objectUrl);
        };
    }, [durable, deleted, sessionId, upload.attachmentId]);

    if (deleted) return null;
    const source = url ?? upload.previewUrl ?? null;

    const download = async () => {
        if (!durable || downloading) return;
        setDownloading(true);
        try {
            const data: unknown = await getAgentAttachment(
                { session: sessionId!, attachment: upload.attachmentId },
                { responseType: 'blob' },
            );
            if (!(data instanceof Blob) || data.type !== 'application/octet-stream') throw new Error('Attachment unavailable');
            const objectUrl = URL.createObjectURL(data);
            const anchor = document.createElement('a');
            anchor.href = objectUrl;
            anchor.download = upload.fileName || `image.${imageExtensionForMime(upload.mediaType)}`;
            anchor.click();
            URL.revokeObjectURL(objectUrl);
        } catch {
            setFailed(true);
        } finally {
            setDownloading(false);
        }
    };

    const remove = async () => {
        if (!durable || deleting) return;
        setDeleting(true);
        try {
            if (!await confirm({ title: t('pages.aiAgent.imageDeleteConfirm') })) return;
            await deleteAgentImage({ session: sessionId!, attachment: upload.attachmentId });
            setDeleted(true);
            setOpen(false);
        } catch {
            setFailed(true);
        } finally {
            setDeleting(false);
        }
    };

    return (
        <div className="overflow-hidden rounded-md border bg-background/80">
            {dialog}
            {source ? (
                <Button
                    variant="unstyled"
                    type="button"
                    className="block overflow-hidden"
                    aria-label={t('pages.aiAgent.imageOpen')}
                    onClick={() => setOpen(true)}
                >
                    <img
                        src={source}
                        alt={upload.fileName}
                        loading="lazy"
                        className="h-24 w-24 object-cover"
                    />
                </Button>
            ) : (
                <div className="flex h-24 w-24 items-center justify-center px-2 text-center text-[11px] text-muted-foreground">
                    {t(failed ? 'pages.aiAgent.imageUnavailable' : 'pages.aiAgent.imageLoading')}
                </div>
            )}
            <Dialog open={open} onOpenChange={setOpen}>
                <DialogContent className="max-w-[95vw] sm:max-w-[85vw]">
                    <DialogTitle className="truncate">{upload.fileName}</DialogTitle>
                    {source && (
                        <img
                            src={source}
                            alt={upload.fileName}
                            className="max-h-[75vh] w-full object-contain"
                        />
                    )}
                    <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground">
                        <span>
                            {formatBytes(upload.sizeBytes)}
                            {upload.width != null && upload.height != null ? ` · ${upload.width}×${upload.height}` : ''}
                        </span>
                        {durable && (
                            <div className="flex items-center gap-2">
                                <Button type="button" size="sm" variant="outline" disabled={downloading} onClick={() => void download()}>
                                    <Download className="h-3.5 w-3.5" aria-hidden="true" />
                                    {t('pages.aiAgent.attachments.download')}
                                </Button>
                                {!readOnly && (
                                    <Button type="button" size="sm" variant="ghost" disabled={deleting} onClick={() => void remove()}>
                                        <Trash2 className="h-3.5 w-3.5" aria-hidden="true" />
                                        {t('pages.aiAgent.imageDelete')}
                                    </Button>
                                )}
                            </div>
                        )}
                    </div>
                </DialogContent>
            </Dialog>
        </div>
    );
}

/** Main and delegated sessions share presentation, never their input authority. */
/** Memoized: typing in the composer re-renders the page, not the transcript. */
export const AgentTranscript = memo(function AgentTranscript({
    interaction,
    onSpeak,
    playingId,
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
    onSpeak?: (message: AiAgentMessage) => void;
    playingId?: string;
    interaction?: import('./openui').Interaction;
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
        {(message.role !== 'assistant' || message.text || message.reasoning || !!message.displayParts?.length) && <div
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
                ? <><AgentReasoning text={message.reasoning} />{message.displayParts?.length ? <AgentOpenUI
                    parts={message.displayParts} action={!readOnly && interaction?.id === message.id ? interaction : undefined}
                    markdown={body => <MarkdownContent disableLinks agentSources={agentCitations(message)}
                        deviceAliases={interactiveDeviceFiles ? deviceAliases : undefined}
                        defaultDeviceRef={interactiveDeviceFiles ? defaultDeviceRef : undefined}
                        knownDeviceFiles={knownDeviceFiles}
                        onOpenDeviceFile={interactiveDeviceFiles ? onOpenDeviceFile : undefined}
                    >{body}</MarkdownContent>} /> : message.text && <MarkdownContent
                    disableLinks
                    agentSources={agentCitations(message)}
                    deviceAliases={interactiveDeviceFiles ? deviceAliases : undefined}
                    defaultDeviceRef={interactiveDeviceFiles ? defaultDeviceRef : undefined}
                    knownDeviceFiles={knownDeviceFiles}
                    onOpenDeviceFile={interactiveDeviceFiles ? onOpenDeviceFile : undefined}
                >{message.text}</MarkdownContent>}
                    {onSpeak && message.finalAnswer && !!message.text && <Button type="button" size="icon" variant="ghost" className="size-7"
                        aria-label={t(playingId === message.id ? 'pages.desktopAssist.stopRead' : 'pages.desktopAssist.read')}
                        onClick={() => onSpeak(message)}>
                        {playingId === message.id ? <Square className="size-4" /> : <Volume2 className="size-4" />}
                    </Button>}
                    {message.citationsIncomplete && <p className="text-xs text-muted-foreground">{t('pages.aiAgent.memory.citationsIncomplete')}</p>}</>
                : <><p className="whitespace-pre-wrap">{message.id === focusedId && focus?.parts
                    ? <><SecretText text={focus.parts.before} /><mark className="bg-primary/20 text-foreground"><SecretText text={focus.parts.match} /></mark><SecretText text={focus.parts.after} /></> : <SecretText text={message.text} />}</p>
                    {message.uploads && message.uploads.length > 0 && (() => {
                        const images = message.uploads.filter(isUploadedImage);
                        const files = message.uploads.filter(item => !isUploadedImage(item));
                        return (
                            <div className="mt-2 space-y-1.5">
                                {images.length > 0 && (
                                    <div className="flex flex-wrap gap-1.5">
                                        {images.map((upload, index) => (
                                            <OwnerUploadedImage
                                                key={upload.attachmentId || upload.previewUrl || `${message.id}-img-${index}`}
                                                sessionId={sessionId}
                                                upload={upload}
                                                readOnly={readOnly}
                                            />
                                        ))}
                                    </div>
                                )}
                                {files.length > 0 && (
                                    <div className="flex flex-wrap gap-1.5">
                                        {files.map((upload, index) => (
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
                            </div>
                        );
                    })()}
                    {message.deviceUploads && message.deviceUploads.length > 0 && (
                        <div className="mt-2 flex flex-wrap gap-1.5">
                            {message.deviceUploads.map((file, index) => {
                                const canOpen = interactiveDeviceFiles && Boolean(file.canonicalPath && file.deviceRef);
                                return (
                                    <Button
                                        key={file.uploadId || `${message.id}-dev-upload-${index}`}
                                        type="button"
                                        size="sm"
                                        variant="outline"
                                        className="h-7 gap-1.5 px-2 text-xs"
                                        disabled={!canOpen}
                                        onClick={event => {
                                            if (!canOpen || !onOpenDeviceFile) return;
                                            onOpenDeviceFile({
                                                path: file.canonicalPath,
                                                name: file.fileName,
                                                format: previewFormat(file.fileName) ?? { kind: 'text', mime: 'application/octet-stream' },
                                                deviceRef: file.deviceRef,
                                                trigger: event.currentTarget,
                                            });
                                        }}
                                    >
                                        <HardDriveUpload className="h-3 w-3 shrink-0" aria-hidden="true" />
                                        <span className="max-w-44 truncate">{file.fileName}</span>
                                        <span className="text-muted-foreground">{formatBytes(file.sizeBytes)}</span>
                                    </Button>
                                );
                            })}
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
