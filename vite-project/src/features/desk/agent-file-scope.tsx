import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu';
import { RemoteDirectoryPicker } from '@/features/file-manager/remote-directory-picker';
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from '@/components/ui/sheet';
import type { DecisionPauseDto } from '@/services/types';

export type AgentFileScopeView = {
    revision: number;
    inputReports?: {
        inputSeq: number;
        state: string;
        startedAtMs?: number | null;
        finishedAtMs?: number | null;
        truncated: boolean;
        files: { path: string; kind: string; protected: boolean; restorable: boolean }[];
    }[];
    directories: {
        requestId: string;
        deviceRef?: string | null;
        canonicalPath: string;
        purpose: string;
        state: string;
        source: string;
        referenceExpiresAt: string;
        decisionActor?: string | null;
        decisionReason?: string | null;
        reviewId?: string | null;
    }[];
};

export type AgentDirectoryOperation =
    | { kind: 'select_directory'; path: string; purpose: string; expected_revision: number }
    | { kind: 'decide_directory'; directory_request_id: string; approve: boolean; expected_revision: number }
    | { kind: 'revoke_directory'; directory_request_id: string; expected_revision: number };

export function AgentFileScope({ scope, open, onOpenChange, disabled, onUpdate, deskId, sessionTargetId, devices, connectionFor,
    showPendingActions = true, onPendingJump, selectionDisabled = false, automaticApproval = false, decisionPause }: {
    deskId?: string;
    devices?: readonly { id: string; name: string }[];
    /** The live signaling connection of a listed device; browsing targets the connection, not the device id. */
    connectionFor?: (id: string) => string | undefined;
    // undefined: unresolved; null: selected anonymous in-process worker.
    sessionTargetId?: string | null;
    scope: AgentFileScopeView;
    open: boolean;
    onOpenChange: (open: boolean) => void;
    disabled: boolean;
    selectionDisabled?: boolean;
    onUpdate: (operation: AgentDirectoryOperation, timeoutMessage: string, deviceRef?: string) => boolean;
    showPendingActions?: boolean;
    automaticApproval?: boolean;
    /** The request the conversation paused on; it is the owner's when `awaitingOwner` is set. */
    decisionPause?: DecisionPauseDto | null;
    onPendingJump?: (requestId: string) => void;
}) {
    const { t } = useTranslation();
    const [browsing, setBrowsing] = useState(false);
    const [selectedDevice, setSelectedDevice] = useState<string>();
    const name = (id: string) => devices?.find(item => item.id === id)?.name ?? id;
    const browsingDevice = deskId || (selectedDevice && devices?.some(device => device.id === selectedDevice) ? selectedDevice
        : devices?.length === 1 ? devices[0].id : undefined);
    const browsingConnection = deskId || (browsingDevice ? connectionFor?.(browsingDevice) : undefined);
    const canBrowse = !!browsingConnection && (!deskId || sessionTargetId !== undefined);
    const [unavailable, setUnavailable] = useState(false);
    // An action that cannot be sent says so instead of ignoring the click.
    const submit = (operation: AgentDirectoryOperation, deviceRef?: string) => {
        const sent = onUpdate(operation, t('pages.aiAgent.directories.timeout'), deviceRef);
        setUnavailable(!sent);
        return sent;
    };
    return <Sheet open={open} onOpenChange={onOpenChange}>
        <SheetContent className="flex w-full flex-col gap-4 overflow-y-auto sm:max-w-lg">
            <SheetHeader>
                <SheetTitle>{t('pages.aiAgent.directories.title')}</SheetTitle>
                <SheetDescription>{t('pages.aiAgent.directories.hint')}</SheetDescription>
            </SheetHeader>
            {unavailable && <p role="alert" className="px-4 text-sm text-destructive">{t('pages.aiAgent.directories.submitUnavailable')}</p>}
            <div className="space-y-2 px-4">
                {devices && devices.length > 1 && <DropdownMenu>
                    <DropdownMenuTrigger asChild><Button type="button" variant="outline" disabled={disabled || selectionDisabled}>
                        {browsingDevice ? name(browsingDevice) : t('pages.aiAgent.requestDevices')}
                    </Button></DropdownMenuTrigger>
                    <DropdownMenuContent>{devices.map(device => <DropdownMenuItem key={device.id} onSelect={() => setSelectedDevice(device.id)}>{device.name}</DropdownMenuItem>)}</DropdownMenuContent>
                </DropdownMenu>}
                <Button type="button" disabled={disabled || selectionDisabled || !canBrowse} onClick={() => setBrowsing(value => !value)}>
                    {t('pages.aiAgent.directories.add')}
                </Button>
                {open && browsing && canBrowse && browsingDevice && browsingConnection && <RemoteDirectoryPicker
                    key={`${browsingConnection}:${sessionTargetId}`} deskId={browsingConnection} sessionTargetId={sessionTargetId}
                    disabled={disabled || selectionDisabled} onSelect={path => submit({ kind: 'select_directory', path,
                        purpose: t('pages.aiAgent.directories.manualPurpose'), expected_revision: scope.revision }, browsingDevice)}
                    onCancel={() => setBrowsing(false)} />}
            </div>
            {!!scope.inputReports?.length && <section className="space-y-2 px-4 text-sm">
                <h3 className="font-medium">{t('pages.aiAgent.inputReport.title')}</h3>
                <p className="text-xs text-muted-foreground">{t('pages.aiAgent.inputReport.hint')}</p>
                {scope.inputReports.map((report, index) => <details key={index} className="border-b py-2">
                    <summary className="cursor-pointer">
                        {t('pages.aiAgent.inputReport.input', { seq: report.inputSeq })} · {t('pages.aiAgent.inputReport.' + report.state)}
                    </summary>
                    {report.startedAtMs != null && report.finishedAtMs != null && <p className="mt-1 text-xs text-muted-foreground">
                        {new Date(report.startedAtMs).toLocaleString()} – {new Date(report.finishedAtMs).toLocaleString()}
                    </p>}
                    <ul className="mt-2 max-h-56 space-y-1 overflow-auto">
                        {report.files.map(file => <li key={file.path} className="break-all">
                            <span className="font-mono">{file.path}</span> · {t('pages.aiAgent.inputReport.' + file.kind)}
                            {!file.restorable && <span className="text-muted-foreground"> · {t(file.protected
                                ? 'pages.aiAgent.inputReport.inspect' : 'pages.aiAgent.inputReport.unprotected')}</span>}
                        </li>)}
                    </ul>
                    {report.truncated && <p>{t('pages.aiAgent.inputReport.truncated')}</p>}
                </details>)}
            </section>}
            <div className="space-y-3 px-4 pb-4">
                {!scope.directories.length && <p className="text-sm text-muted-foreground">{t('pages.aiAgent.directories.empty')}</p>}
                {scope.directories.map(directory => {
                    const awaitingOwner = directory.state === 'pending' && decisionPause?.kind === 'directory'
                        && decisionPause.requestId === directory.requestId && decisionPause.awaitingOwner;
                    const aiReview = !awaitingOwner && automaticApproval && directory.source === 'model_proposal';
                    return <div key={directory.requestId} className="space-y-2 rounded-md border p-3">
                    {!deskId && directory.deviceRef && <p className="text-xs text-muted-foreground">{name(directory.deviceRef)}</p>}
                    <p className="break-all font-mono text-sm">{directory.canonicalPath}</p>
                    <p className="break-words text-xs text-muted-foreground">{directory.purpose}</p>
                    <p className="text-xs">{directory.state === 'pending' ? t(awaitingOwner ? 'pages.aiAgent.decision.review'
                        : aiReview ? 'pages.aiAgent.directories.pendingAi' : 'pages.aiAgent.directories.pending')
                        : directory.state === 'approved' ? t('pages.aiAgent.directories.approved')
                            : directory.state === 'rejected' ? t('pages.aiAgent.directories.rejected')
                                : directory.state === 'revoked' ? t('pages.aiAgent.directories.revoked') : directory.state}</p>
                    {directory.decisionActor && <p className="text-xs text-muted-foreground">{t(`pages.aiAgent.directories.actor.${directory.decisionActor}`)}</p>}
                    {directory.decisionReason && <p className="whitespace-pre-wrap text-xs">{directory.decisionReason}</p>}
                    <div className="flex gap-2">
                        {directory.state === 'pending' && aiReview ? null : directory.state === 'pending' && (showPendingActions || awaitingOwner) ? <>
                            <Button type="button" size="sm" disabled={disabled} onClick={() => {
                                submit({ kind: 'decide_directory', directory_request_id: directory.requestId, approve: true, expected_revision: scope.revision });
                            }}>{t('pages.aiAgent.directories.approve')}</Button>
                            <Button type="button" size="sm" variant="outline" disabled={disabled} onClick={() => submit({ kind: 'decide_directory', directory_request_id: directory.requestId, approve: false, expected_revision: scope.revision })}>{t('pages.aiAgent.directories.reject')}</Button>
                        </> : directory.state === 'pending' && onPendingJump ? <Button type="button" size="sm" variant="outline"
                            onClick={() => { onOpenChange(false); onPendingJump(directory.requestId); }}>
                            {t('pages.aiAgent.directories.returnToReview')}
                        </Button> : directory.state === 'approved' && <Button type="button" size="sm" variant="outline" disabled={disabled} onClick={() => submit({ kind: 'revoke_directory', directory_request_id: directory.requestId, expected_revision: scope.revision })}>{t('pages.aiAgent.directories.remove')}</Button>}
                    </div>
                </div>;
                })}
            </div>
        </SheetContent>
    </Sheet>;
}
