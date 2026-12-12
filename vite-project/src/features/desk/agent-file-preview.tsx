import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { type DeviceFileLinkTarget } from '@/components/markdown-device-file-links';
import { usePreviewCache, type PreviewCache } from '@/features/file-manager/preview-cache';
import { FilePreview, type PreviewTarget } from '@/features/file-manager/file-preview';
import { useFileTransfer, type TransferProgress } from '@/features/file-manager/use-file-transfer';
import { SessionTargetDialog } from '@/features/desk/session-target-selection';
import { useToast } from '@/hooks/use-toast';
import { deskErrorMessage, type ErrorCodeKeyMap } from '@/lib/desk-error-i18n';
import { deskErrorCodeEnum } from '@/services/types';

export type ResolvedDevicePreviewTarget = {
    connectionId: string;
    orgId?: number;
    sessionTargetId?: string | null;
};

type SlotSpec = {
    key: string;
    connectionId: string;
    orgId?: number;
    sessionTargetId?: string | null;
};

type ActivePreview = {
    slotKey: string;
    target: PreviewTarget;
    trigger: HTMLElement | null;
};

const ACTIVE_STATUSES = new Set<TransferProgress['status']>([
    'connecting',
    'transferring',
    'awaiting_approval',
    'confirming',
]);

const TRANSFER_ERROR_CODE_TO_KEY: ErrorCodeKeyMap = {
    [deskErrorCodeEnum.PERMISSION_ERROR]: 'pages.fileError.transferDenied',
    [deskErrorCodeEnum.TIMEOUT]: 'pages.fileError.transferStalled',
    [deskErrorCodeEnum.NOT_IMPLEMENTED_YET]: 'pages.desk.fileUpload.unsupported',
};

function slotKeyOf(spec: ResolvedDevicePreviewTarget): string {
    const { connectionId, orgId, sessionTargetId } = spec;
    return JSON.stringify([connectionId, orgId, sessionTargetId === undefined, sessionTargetId]);
}

function AgentFilePreviewSlot({
    slot,
    cache,
    openTarget,
    trigger,
    onCloseModal,
    onRetire,
}: {
    slot: SlotSpec;
    cache: PreviewCache;
    openTarget: PreviewTarget | null;
    trigger: HTMLElement | null;
    onCloseModal: () => void;
    onRetire: (slotKey: string) => void;
}) {
    const { t } = useTranslation();
    const { toast } = useToast();
    const {
        transfers,
        preparePreview,
        downloadFile,
        closeConnection,
        sessionTargets,
        selectSessionTarget,
    } = useFileTransfer(slot.connectionId, slot.orgId, slot.sessionTargetId);

    const notified = useRef<Map<string, TransferProgress['status']>>(new Map());
    const used = useRef(false);

    useEffect(() => {
        if (openTarget || transfers.length > 0 || (sessionTargets != null && sessionTargets.length > 0)) {
            used.current = true;
        }
    }, [openTarget, transfers.length, sessionTargets]);

    useEffect(() => {
        for (const transfer of transfers) {
            if (notified.current.get(transfer.transferId) === transfer.status) continue;
            if (transfer.status === 'completed') {
                notified.current.set(transfer.transferId, transfer.status);
                toast({
                    description: t('pages.aiAgent.filePreview.downloadCompleted', { name: transfer.fileName }),
                });
            } else if (transfer.status === 'error') {
                notified.current.set(transfer.transferId, transfer.status);
                const reason = deskErrorMessage(
                    t,
                    TRANSFER_ERROR_CODE_TO_KEY,
                    transfer.errorCode,
                    transfer.errorMessage ?? null,
                    t('common.unknownError'),
                );
                toast({
                    variant: 'destructive',
                    description: t('pages.aiAgent.filePreview.downloadFailed', { name: transfer.fileName, reason }),
                });
            } else if (transfer.status === 'cancelled') {
                notified.current.set(transfer.transferId, transfer.status);
                toast({
                    description: t('pages.aiAgent.filePreview.downloadCancelled', { name: transfer.fileName }),
                });
            } else if (transfer.status === 'unconfirmed') {
                notified.current.set(transfer.transferId, transfer.status);
                toast({
                    variant: 'destructive',
                    description: t('pages.aiAgent.filePreview.downloadUnconfirmed', { name: transfer.fileName }),
                });
            }
        }
    }, [transfers, toast, t]);

    const hasActiveTransfer = transfers.some(transfer => ACTIVE_STATUSES.has(transfer.status))
        || (sessionTargets != null && sessionTargets.length > 0);

    useEffect(() => {
        if (!used.current || openTarget || hasActiveTransfer) return;
        closeConnection();
        onRetire(slot.key);
    }, [openTarget, hasActiveTransfer, closeConnection, onRetire, slot.key]);

    return (
        <>
            {openTarget && (
                <FilePreview
                    cache={cache}
                    file={openTarget}
                    prepare={preparePreview}
                    close={onCloseModal}
                    download={() => void downloadFile(openTarget.path, openTarget.name).catch(error => {
                        toast({
                            variant: 'destructive',
                            description: t('pages.aiAgent.filePreview.downloadFailed', {
                                name: openTarget.name,
                                reason: error instanceof Error && error.message ? error.message : t('common.unknownError'),
                            }),
                        });
                    })}
                    trigger={trigger}
                />
            )}
            <SessionTargetDialog targets={sessionTargets ?? []} onSelect={selectSessionTarget} />
        </>
    );
}

export function useAgentFilePreview({
    resolveTarget,
}: {
    resolveTarget: (deviceRef: string) => ResolvedDevicePreviewTarget | null;
}) {
    const { t } = useTranslation();
    const { toast } = useToast();
    const [slots, setSlots] = useState<SlotSpec[]>([]);
    const [active, setActive] = useState<ActivePreview | null>(null);

    const openDeviceFile = useCallback((link: DeviceFileLinkTarget) => {
        const resolved = resolveTarget(link.deviceRef);
        if (!resolved?.connectionId) {
            toast({
                variant: 'destructive',
                description: t('pages.aiAgent.filePreview.deviceOffline', { name: link.name }),
            });
            return;
        }
        const slotKey = slotKeyOf(resolved);
        setSlots(previous => previous.some(item => item.key === slotKey)
            ? previous
            : [...previous, {
                key: slotKey,
                connectionId: resolved.connectionId,
                orgId: resolved.orgId,
                sessionTargetId: resolved.sessionTargetId,
            }]);
        setActive({
            slotKey,
            target: {
                path: link.path,
                name: link.name,
                format: link.format,
            },
            trigger: link.trigger,
        });
    }, [resolveTarget, toast, t]);

    const closeModal = useCallback(() => {
        setActive(null);
    }, []);

    const retireSlot = useCallback((slotKey: string) => {
        setSlots(previous => previous.filter(item => item.key !== slotKey));
    }, []);

    return {
        openDeviceFile,
        hostProps: {
            slots,
            active,
            onCloseModal: closeModal,
            onRetire: retireSlot,
        },
    };
}

export function AgentFilePreviewHost({
    slots,
    active,
    onCloseModal,
    onRetire,
}: {
    slots: readonly SlotSpec[];
    active: ActivePreview | null;
    onCloseModal: () => void;
    onRetire: (slotKey: string) => void;
}) {
    const cache = usePreviewCache();
    if (slots.length === 0) return null;
    return (
        <>
            {slots.map(slot => (
                <AgentFilePreviewSlot
                    key={slot.key}
                    cache={cache}
                    slot={slot}
                    openTarget={active?.slotKey === slot.key ? active.target : null}
                    trigger={active?.slotKey === slot.key ? active.trigger : null}
                    onCloseModal={onCloseModal}
                    onRetire={onRetire}
                />
            ))}
        </>
    );
}
