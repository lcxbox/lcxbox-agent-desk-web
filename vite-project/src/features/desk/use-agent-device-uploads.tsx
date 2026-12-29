import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useFileTransfer, type TransferProgress } from '@/features/file-manager/use-file-transfer';
import type { UploadProgress, UploadStatus, UploadTarget } from '@/features/file-manager/upload-controller';
import { SessionTargetDialog } from '@/features/desk/session-target-selection';
import { AGENT_UPLOAD_ERROR_KEYS, deskErrorMessage, type ErrorCodeKeyMap } from '@/lib/desk-error-i18n';
import { deskErrorCodeEnum } from '@/services/types';
import type { ResolvedDevicePreviewTarget } from './agent-file-preview';
import { joinDevicePath } from './agent-device-files';
import { isImageFile } from './agent-image-normalize';
import { MAX_RAW_UPLOAD_BYTES } from './use-agent-uploads';

export const MAX_DEVICE_UPLOADS_PER_MESSAGE = 16;

const BINARY_EXTENSIONS = new Set((
    'zip tar gz tgz bz2 xz 7z rar pdf doc docx xls xlsx ppt pptx ' +
    'mp4 m4v mov avi mkv webm mp3 wav flac ogg oga opus m4a aac ' +
    'exe msi dmg pkg deb rpm iso img bin db sqlite sqlite3 parquet feather arrow ' +
    'pickle pkl pt pth onnx safetensors gguf so dll dylib class jar war wasm pcap pcapng dmp'
).split(' '));

const BINARY_MIME_PREFIXES = ['video/', 'audio/', 'application/vnd.'] as const;
const BINARY_MIME_EXACT = new Set([
    'application/pdf',
    'application/zip',
    'application/octet-stream',
    'application/x-tar',
    'application/gzip',
    'application/x-gzip',
    'application/x-7z-compressed',
    'application/x-rar-compressed',
    'application/x-bzip2',
    'application/x-xz',
    'application/x-sqlite3',
    'application/msword',
]);

export function shouldRouteFileToDevice(file: Pick<File, 'name' | 'type' | 'size'>): boolean {
    if (isImageFile(file)) return false;
    if (file.size > MAX_RAW_UPLOAD_BYTES) return true;
    const mime = (file.type ?? '').toLowerCase();
    if (mime && (BINARY_MIME_EXACT.has(mime) || BINARY_MIME_PREFIXES.some(prefix => mime.startsWith(prefix)))) {
        return true;
    }
    const dot = file.name.lastIndexOf('.');
    const ext = dot >= 0 && dot < file.name.length - 1 ? file.name.slice(dot + 1).toLowerCase() : '';
    return ext !== '' && BINARY_EXTENSIONS.has(ext);
}

export type AgentDeviceUploadInput = {
    device_ref: string;
    file_name: string;
};

export type AgentDeviceUploadPreview = {
    uploadId: string;
    deviceRef: string;
    fileName: string;
    canonicalPath: string;
    sizeBytes: number;
};

export type AgentDeviceUploadItem = {
    localId: string;
    deviceRef: string;
    deviceName: string;
    fileName: string;
    sizeBytes: number;
    status: 'queued' | UploadStatus;
    progress: number;
    transferredBytes: number;
    speed: number;
    remainingSeconds: number;
    transferId?: string;
    resolvedTargetDir?: string;
    resolvedFileName?: string;
    error?: string;
    errorCode?: number;
};

type DeviceUploadSlotSpec = {
    key: string;
    connectionId: string;
    orgId?: number;
    sessionTargetId?: string | null;
};

type SlotHandle = {
    uploadFile: (target: string | UploadTarget, file: File) => Promise<UploadProgress | undefined>;
    cancelTransfer: (transferId: string) => void;
    closeConnection: () => void;
};

type PendingEntry = {
    localId: string;
    slotKey: string;
    sessionKey: string;
    file: File;
};

const ACTIVE_UPLOAD_STATUSES = new Set<AgentDeviceUploadItem['status']>([
    'queued',
    'connecting',
    'awaiting_approval',
    'transferring',
    'confirming',
]);

const TRANSFER_ERROR_KEYS: ErrorCodeKeyMap = {
    ...AGENT_UPLOAD_ERROR_KEYS,
    [deskErrorCodeEnum.PERMISSION_ERROR]: 'pages.fileError.transferDenied',
    [deskErrorCodeEnum.TIMEOUT]: 'pages.fileError.transferStalled',
    [deskErrorCodeEnum.NOT_IMPLEMENTED_YET]: 'pages.desk.fileUpload.unsupported',
};

function slotKeyOf(spec: ResolvedDevicePreviewTarget): string {
    const { connectionId, orgId, sessionTargetId } = spec;
    return JSON.stringify([connectionId, orgId, sessionTargetId === undefined, sessionTargetId]);
}

function AgentDeviceUploadSlot({
    slot,
    hasPendingForSlot,
    onRegister,
    onUnregister,
    onTransfersChange,
    onRetire,
}: {
    slot: DeviceUploadSlotSpec;
    hasPendingForSlot: boolean;
    onRegister: (slotKey: string, handle: SlotHandle) => void;
    onUnregister: (slotKey: string) => void;
    onTransfersChange: (slotKey: string, transfers: readonly TransferProgress[]) => void;
    onRetire: (slotKey: string) => void;
}) {
    const {
        transfers,
        uploadFile,
        cancelTransfer,
        closeConnection,
        sessionTargets,
        selectSessionTarget,
    } = useFileTransfer(slot.connectionId, slot.orgId, slot.sessionTargetId);

    const used = useRef(false);

    useEffect(() => {
        onRegister(slot.key, { uploadFile, cancelTransfer, closeConnection });
        return () => onUnregister(slot.key);
    }, [slot.key, uploadFile, cancelTransfer, closeConnection, onRegister, onUnregister]);

    useEffect(() => {
        if (hasPendingForSlot || transfers.length > 0 || sessionTargets.length > 0) {
            used.current = true;
        }
        onTransfersChange(slot.key, transfers);
    }, [slot.key, hasPendingForSlot, transfers, sessionTargets.length, onTransfersChange]);

    const hasActiveTransfer = transfers.some(transfer => ACTIVE_UPLOAD_STATUSES.has(transfer.status))
        || sessionTargets.length > 0;

    useEffect(() => {
        if (!used.current || hasPendingForSlot || hasActiveTransfer) return;
        closeConnection();
        onRetire(slot.key);
    }, [hasPendingForSlot, hasActiveTransfer, closeConnection, onRetire, slot.key]);

    return <SessionTargetDialog targets={sessionTargets} onSelect={selectSessionTarget} />;
}

export function AgentDeviceUploadHost({
    slots,
    pendingSlotKeys,
    onRegister,
    onUnregister,
    onTransfersChange,
    onRetire,
}: {
    slots: readonly DeviceUploadSlotSpec[];
    pendingSlotKeys: ReadonlySet<string>;
    onRegister: (slotKey: string, handle: SlotHandle) => void;
    onUnregister: (slotKey: string) => void;
    onTransfersChange: (slotKey: string, transfers: readonly TransferProgress[]) => void;
    onRetire: (slotKey: string) => void;
}) {
    if (slots.length === 0) return null;
    return (
        <>
            {slots.map(slot => (
                <AgentDeviceUploadSlot
                    key={slot.key}
                    slot={slot}
                    hasPendingForSlot={pendingSlotKeys.has(slot.key)}
                    onRegister={onRegister}
                    onUnregister={onUnregister}
                    onTransfersChange={onTransfersChange}
                    onRetire={onRetire}
                />
            ))}
        </>
    );
}

export function useAgentDeviceUploads({
    resolveTarget,
    ensureConversation,
}: {
    resolveTarget: (deviceRef: string) => ResolvedDevicePreviewTarget | null;
    ensureConversation: () => string;
}) {
    const { t } = useTranslation();
    const translate = useRef(t);
    translate.current = t;
    const [items, setItems] = useState<AgentDeviceUploadItem[]>([]);
    const [limitError, setLimitError] = useState<string | null>(null);
    const [slots, setSlots] = useState<DeviceUploadSlotSpec[]>([]);
    const itemsRef = useRef<AgentDeviceUploadItem[]>([]);
    itemsRef.current = items;
    const nextLocalId = useRef(0);
    const filesRef = useRef(new Map<string, { file: File; sessionKey: string }>());
    const slotHandlesRef = useRef(new Map<string, SlotHandle>());
    const pendingQueueRef = useRef<PendingEntry[]>([]);
    const cancelledIdsRef = useRef(new Set<string>());
    const transferToLocalRef = useRef(new Map<string, string>());
    const [slotVersion, setSlotVersion] = useState(0);

    const startEntry = useCallback(async (entry: PendingEntry, handle: SlotHandle) => {
        if (cancelledIdsRef.current.has(entry.localId)) return;
        setItems(current => current.map(item => item.localId === entry.localId
            ? { ...item, status: 'connecting', progress: 0, transferredBytes: 0, speed: 0, remainingSeconds: 0, error: undefined, errorCode: undefined }
            : item));
        const promise = handle.uploadFile(
            { target_location: 'agent_session', session_key: entry.sessionKey },
            entry.file,
        );
        const result = await promise;
        if (!result) return;
        if (result.transferId) {
            transferToLocalRef.current.set(result.transferId, entry.localId);
        }
        const cancelled = cancelledIdsRef.current.has(entry.localId) || result.status === 'cancelled';
        const errorText = cancelled
            ? undefined
            : (result.status === 'error' || result.status === 'unconfirmed')
                ? deskErrorMessage(
                    translate.current,
                    TRANSFER_ERROR_KEYS,
                    result.errorCode,
                    result.errorMessage ?? null,
                    translate.current('pages.aiAgent.deviceUploads.failed'),
                )
                : undefined;
        setItems(current => current.map(item => item.localId === entry.localId
            ? {
                ...item,
                transferId: result.transferId ?? item.transferId,
                status: cancelled ? 'cancelled' : result.status,
                progress: result.progress,
                transferredBytes: result.transferredBytes,
                speed: result.speed,
                remainingSeconds: result.remainingSeconds,
                resolvedTargetDir: result.resolvedTargetDir ?? item.resolvedTargetDir,
                resolvedFileName: result.resolvedFileName ?? item.resolvedFileName,
                error: errorText,
                errorCode: cancelled ? undefined : result.errorCode,
            }
            : item));
    }, []);

    const flushPending = useCallback(() => {
        const remaining: PendingEntry[] = [];
        for (const entry of pendingQueueRef.current) {
            if (cancelledIdsRef.current.has(entry.localId)) continue;
            const handle = slotHandlesRef.current.get(entry.slotKey);
            if (!handle) {
                remaining.push(entry);
                continue;
            }
            void startEntry(entry, handle);
        }
        pendingQueueRef.current = remaining;
    }, [startEntry]);

    useEffect(() => {
        flushPending();
    }, [slotVersion, flushPending]);

    const onRegister = useCallback((slotKey: string, handle: SlotHandle) => {
        slotHandlesRef.current.set(slotKey, handle);
        setSlotVersion(value => value + 1);
    }, []);

    const onUnregister = useCallback((slotKey: string) => {
        slotHandlesRef.current.delete(slotKey);
    }, []);

    const onRetire = useCallback((slotKey: string) => {
        setSlots(previous => previous.filter(item => item.key !== slotKey));
    }, []);

    const onTransfersChange = useCallback((slotKey: string, transfers: readonly TransferProgress[]) => {
        // Associate newly created upload rows on this slot with local items waiting for transferId.
        const matchingLocals = itemsRef.current.filter(
            item => item.status === 'connecting' && !item.transferId,
        );
        const mappedIds = new Set(transferToLocalRef.current.keys());
        for (const transfer of transfers) {
            if (transfer.direction !== 'upload') continue;
            if (!mappedIds.has(transfer.transferId)) {
                const candidate = matchingLocals.find(
                    item => item.fileName === transfer.fileName && item.sizeBytes === transfer.fileSize,
                );
                if (candidate) {
                    transferToLocalRef.current.set(transfer.transferId, candidate.localId);
                    const idx = matchingLocals.indexOf(candidate);
                    if (idx >= 0) matchingLocals.splice(idx, 1);
                }
            }
            const localId = transferToLocalRef.current.get(transfer.transferId);
            if (!localId) continue;
            const cancelled = cancelledIdsRef.current.has(localId) || transfer.status === 'cancelled';
            setItems(current => current.map(item => {
                if (item.localId !== localId) return item;
                if (cancelled && item.status === 'cancelled' && item.transferId === transfer.transferId) return item;
                const errorText = cancelled
                    ? undefined
                    : (transfer.status === 'error' || transfer.status === 'unconfirmed')
                        ? deskErrorMessage(
                            translate.current,
                            TRANSFER_ERROR_KEYS,
                            transfer.errorCode,
                            transfer.errorMessage ?? null,
                            translate.current('pages.aiAgent.deviceUploads.failed'),
                        )
                        : undefined;
                return {
                    ...item,
                    transferId: transfer.transferId,
                    status: cancelled ? 'cancelled' : transfer.status,
                    progress: transfer.progress,
                    transferredBytes: transfer.transferredBytes,
                    speed: transfer.speed,
                    remainingSeconds: transfer.remainingSeconds,
                    resolvedTargetDir: transfer.resolvedTargetDir ?? item.resolvedTargetDir,
                    resolvedFileName: transfer.resolvedFileName ?? item.resolvedFileName,
                    error: errorText,
                    errorCode: cancelled ? undefined : transfer.errorCode,
                };
            }));
        }
        // Keep lint happy if slotKey is only used for debugging/lifetime identity.
        void slotKey;
    }, []);

    const ensureSlot = useCallback((resolved: ResolvedDevicePreviewTarget): string => {
        const key = slotKeyOf(resolved);
        setSlots(previous => previous.some(item => item.key === key)
            ? previous
            : [...previous, {
                key,
                connectionId: resolved.connectionId,
                orgId: resolved.orgId,
                sessionTargetId: resolved.sessionTargetId,
            }]);
        return key;
    }, []);

    const enqueueOne = useCallback((
        localId: string,
        file: File,
        deviceRef: string,
        deviceName: string,
        sessionKey: string,
    ): AgentDeviceUploadItem => {
        const resolved = resolveTarget(deviceRef);
        if (!resolved?.connectionId) {
            return {
                localId,
                deviceRef,
                deviceName,
                fileName: file.name,
                sizeBytes: file.size,
                status: 'error',
                progress: 0,
                transferredBytes: 0,
                speed: 0,
                remainingSeconds: 0,
                error: translate.current('pages.aiAgent.filePreview.deviceOffline', { name: file.name }),
            };
        }
        const slotKey = ensureSlot(resolved);
        pendingQueueRef.current.push({ localId, slotKey, sessionKey, file });
        return {
            localId,
            deviceRef,
            deviceName,
            fileName: file.name,
            sizeBytes: file.size,
            status: 'queued',
            progress: 0,
            transferredBytes: 0,
            speed: 0,
            remainingSeconds: 0,
        };
    }, [resolveTarget, ensureSlot]);

    const addFiles = useCallback((files: FileList | File[], deviceRef: string, deviceName: string) => {
        const list = Array.from(files);
        if (!list.length) return;
        const activeCount = itemsRef.current.filter(
            item => item.status !== 'error' && item.status !== 'cancelled' && item.status !== 'unconfirmed',
        ).length;
        const remaining = Math.max(0, MAX_DEVICE_UPLOADS_PER_MESSAGE - activeCount);
        const accepted = list.slice(0, remaining);
        setLimitError(list.length > remaining
            ? translate.current('pages.aiAgent.deviceUploads.tooManyPerMessage')
            : null);
        if (!accepted.length) return;

        const sessionKey = ensureConversation();
        const additions: AgentDeviceUploadItem[] = [];
        for (const file of accepted) {
            const localId = `device-upload-${++nextLocalId.current}`;
            filesRef.current.set(localId, { file, sessionKey });
            additions.push(enqueueOne(localId, file, deviceRef, deviceName, sessionKey));
        }
        setItems(current => [...current, ...additions]);
        setSlotVersion(value => value + 1);
    }, [ensureConversation, enqueueOne]);

    const cancelFile = useCallback((localId: string) => {
        const target = itemsRef.current.find(item => item.localId === localId);
        if (!target) return;
        cancelledIdsRef.current.add(localId);
        pendingQueueRef.current = pendingQueueRef.current.filter(entry => entry.localId !== localId);
        if (target.transferId) {
            for (const handle of slotHandlesRef.current.values()) {
                handle.cancelTransfer(target.transferId);
            }
        }
        setItems(current => current.map(item => item.localId === localId
            ? { ...item, status: 'cancelled', error: undefined, errorCode: undefined }
            : item));
    }, []);

    const retryFile = useCallback((localId: string) => {
        const target = itemsRef.current.find(item => item.localId === localId);
        const stored = filesRef.current.get(localId);
        if (!target || !stored) return;
        cancelledIdsRef.current.delete(localId);
        if (target.transferId) transferToLocalRef.current.delete(target.transferId);
        const sessionKey = ensureConversation();
        filesRef.current.set(localId, { file: stored.file, sessionKey });
        const nextItem = enqueueOne(localId, stored.file, target.deviceRef, target.deviceName, sessionKey);
        setItems(current => current.map(item => item.localId === localId ? nextItem : item));
        setSlotVersion(value => value + 1);
    }, [ensureConversation, enqueueOne]);

    const removeFile = useCallback((localId: string) => {
        const target = itemsRef.current.find(item => item.localId === localId);
        if (target && ACTIVE_UPLOAD_STATUSES.has(target.status)) {
            cancelledIdsRef.current.add(localId);
            pendingQueueRef.current = pendingQueueRef.current.filter(entry => entry.localId !== localId);
            if (target.transferId) {
                for (const handle of slotHandlesRef.current.values()) {
                    handle.cancelTransfer(target.transferId);
                }
            }
        }
        if (target?.transferId) transferToLocalRef.current.delete(target.transferId);
        filesRef.current.delete(localId);
        setLimitError(null);
        setItems(current => current.filter(item => item.localId !== localId));
    }, []);

    const clear = useCallback(() => {
        for (const item of itemsRef.current) {
            if (item.transferId) {
                for (const handle of slotHandlesRef.current.values()) {
                    handle.cancelTransfer(item.transferId);
                }
            }
        }
        pendingQueueRef.current = [];
        cancelledIdsRef.current.clear();
        transferToLocalRef.current.clear();
        filesRef.current.clear();
        setLimitError(null);
        setItems([]);
    }, []);

    const inFlight = useMemo(
        () => items.some(item => ACTIVE_UPLOAD_STATUSES.has(item.status)),
        [items],
    );

    const readyItems = useMemo<AgentDeviceUploadInput[]>(
        () => items
            .filter(item => item.status === 'completed')
            .map(item => ({
                device_ref: item.deviceRef,
                file_name: item.resolvedFileName ?? item.fileName,
            })),
        [items],
    );

    const readyPreviews = useMemo<AgentDeviceUploadPreview[]>(
        () => items
            .filter(item => item.status === 'completed')
            .map(item => {
                const fileName = item.resolvedFileName ?? item.fileName;
                return {
                    uploadId: '',
                    deviceRef: item.deviceRef,
                    fileName,
                    canonicalPath: item.resolvedTargetDir
                        ? joinDevicePath(item.resolvedTargetDir, fileName)
                        : '',
                    sizeBytes: item.sizeBytes,
                };
            }),
        [items],
    );

    const pendingSlotKeys = useMemo(
        () => new Set(pendingQueueRef.current.map(entry => entry.slotKey)),
        // eslint-disable-next-line react-hooks/exhaustive-deps
        [items, slots, slotVersion],
    );

    return {
        items,
        limitError,
        inFlight,
        readyItems,
        readyPreviews,
        addFiles,
        cancelFile,
        retryFile,
        removeFile,
        clear,
        hostProps: {
            slots,
            pendingSlotKeys,
            onRegister,
            onUnregister,
            onTransfersChange,
            onRetire,
        },
    };
}
