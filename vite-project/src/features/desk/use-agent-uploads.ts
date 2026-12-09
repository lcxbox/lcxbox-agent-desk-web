import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { AGENT_UPLOAD_ERROR_KEYS, deskErrorMessage } from '@/lib/desk-error-i18n';
import { deleteAgentUploads, uploadAgentFile } from '@/services/clients';
import type { AgentUploadDto } from '@/services/types';

export const MAX_RAW_UPLOAD_BYTES = 4 * 1024 * 1024;
export const MAX_UPLOADS_PER_MESSAGE = 8;

export type AgentComposerUploadItem = {
    localId: string;
    fileName: string;
    sizeBytes: number;
    status: 'uploading' | 'ready' | 'error';
    uploadId?: string;
    mediaType?: string;
    lineCount?: number;
    error?: string;
};

export type AgentUploadAttachmentPreview = {
    attachmentId: string;
    fileName: string;
    mediaType: string;
    sizeBytes: number;
    lineCount: number;
};

async function readFileBytes(file: File): Promise<Uint8Array> {
    if (typeof file.arrayBuffer === 'function') {
        return new Uint8Array(await file.arrayBuffer());
    }
    const buffer = await new Promise<ArrayBuffer>((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result as ArrayBuffer);
        reader.onerror = () => reject(reader.error ?? new Error('Read failed'));
        reader.readAsArrayBuffer(file);
    });
    return new Uint8Array(buffer);
}

function bytesToBase64(bytes: Uint8Array): string {
    const chunk = 0x8000;
    const parts: string[] = [];
    for (let offset = 0; offset < bytes.length; offset += chunk) {
        parts.push(String.fromCharCode(...bytes.subarray(offset, offset + chunk)));
    }
    return btoa(parts.join(''));
}

function toReadyItem(current: AgentComposerUploadItem, data: AgentUploadDto): AgentComposerUploadItem {
    return {
        localId: current.localId,
        fileName: data.file_name,
        sizeBytes: data.size_bytes,
        status: 'ready',
        uploadId: data.upload_id,
        mediaType: data.media_type,
        lineCount: data.line_count,
    };
}

export function useAgentUploads() {
    const { t } = useTranslation();
    const translate = useRef(t);
    translate.current = t;
    const [items, setItems] = useState<AgentComposerUploadItem[]>([]);
    const [limitError, setLimitError] = useState<string | null>(null);
    const itemsRef = useRef<AgentComposerUploadItem[]>([]);
    itemsRef.current = items;
    const nextLocalId = useRef(0);
    const epochRef = useRef(0);
    const removedIdsRef = useRef(new Set<string>());
    const inFlightControllers = useRef(new Map<string, AbortController>());

    useEffect(() => () => {
        epochRef.current += 1;
        for (const controller of inFlightControllers.current.values()) controller.abort();
        inFlightControllers.current.clear();
    }, []);

    const uploadOne = useCallback(async (localId: string, file: File, epoch: number) => {
        const controller = new AbortController();
        inFlightControllers.current.set(localId, controller);
        try {
            const bytes = await readFileBytes(file);
            if (epochRef.current !== epoch || removedIdsRef.current.has(localId)) return;
            const response = await uploadAgentFile(
                { file_name: file.name, content_base64: bytesToBase64(bytes) },
                { signal: controller.signal },
            );
            if (epochRef.current !== epoch || removedIdsRef.current.has(localId)) {
                if (response.success && response.data) {
                    void deleteAgentUploads({ upload_ids: [response.data.upload_id] }).catch(() => {});
                }
                return;
            }
            if (!response.success || !response.data) {
                const message = deskErrorMessage(
                    translate.current,
                    AGENT_UPLOAD_ERROR_KEYS,
                    response.code,
                    response.message,
                    translate.current('pages.aiAgent.uploads.uploadFailed'),
                );
                setItems(current => current.map(item => item.localId === localId
                    ? { ...item, status: 'error', error: message } : item));
                return;
            }
            const uploaded = response.data;
            setItems(current => current.map(item => item.localId === localId ? toReadyItem(item, uploaded) : item));
        } catch {
            if (epochRef.current !== epoch || removedIdsRef.current.has(localId) || controller.signal.aborted) return;
            setItems(current => current.map(item => item.localId === localId
                ? { ...item, status: 'error', error: translate.current('pages.aiAgent.uploads.uploadFailed') } : item));
        } finally {
            inFlightControllers.current.delete(localId);
        }
    }, []);

    const addFiles = useCallback((files: FileList | File[]) => {
        const list = Array.from(files);
        if (!list.length) return;
        const activeCount = itemsRef.current.filter(item => item.status !== 'error').length;
        const remainingSlots = Math.max(0, MAX_UPLOADS_PER_MESSAGE - activeCount);
        const accepted = list.slice(0, remainingSlots);
        setLimitError(list.length > remainingSlots
            ? translate.current('pages.aiAgent.uploads.tooManyPerMessage') : null);
        if (!accepted.length) return;

        const epoch = epochRef.current;
        const additions: AgentComposerUploadItem[] = [];
        const toUpload: Array<{ localId: string; file: File }> = [];

        for (const file of accepted) {
            const localId = `upload-${++nextLocalId.current}`;
            if (file.size <= 0 || file.size > MAX_RAW_UPLOAD_BYTES) {
                additions.push({
                    localId,
                    fileName: file.name,
                    sizeBytes: file.size,
                    status: 'error',
                    error: translate.current('pages.aiAgent.uploads.fileTooLarge'),
                });
            } else {
                additions.push({
                    localId,
                    fileName: file.name,
                    sizeBytes: file.size,
                    status: 'uploading',
                });
                toUpload.push({ localId, file });
            }
        }
        setItems(current => [...current, ...additions]);
        for (const entry of toUpload) {
            void uploadOne(entry.localId, entry.file, epoch);
        }
    }, [uploadOne]);

    const removeFile = useCallback((localId: string) => {
        const target = itemsRef.current.find(item => item.localId === localId);
        removedIdsRef.current.add(localId);
        inFlightControllers.current.get(localId)?.abort();
        inFlightControllers.current.delete(localId);
        setLimitError(null);
        setItems(current => current.filter(item => item.localId !== localId));
        if (target?.uploadId) {
            void deleteAgentUploads({ upload_ids: [target.uploadId] }).catch(() => {});
        }
    }, []);

    const clear = useCallback(() => {
        epochRef.current += 1;
        for (const controller of inFlightControllers.current.values()) controller.abort();
        inFlightControllers.current.clear();
        removedIdsRef.current.clear();
        setLimitError(null);
        setItems([]);
    }, []);

    const discardAll = useCallback(() => {
        const readyIds = itemsRef.current
            .map(item => item.uploadId)
            .filter((id): id is string => Boolean(id));
        clear();
        if (readyIds.length) {
            void deleteAgentUploads({ upload_ids: readyIds }).catch(() => {});
        }
    }, [clear]);

    const readyItems = useMemo(
        () => items.filter((item): item is AgentComposerUploadItem & {
            status: 'ready';
            uploadId: string;
            mediaType: string;
            lineCount: number;
        } => item.status === 'ready' && Boolean(item.uploadId)),
        [items],
    );

    const uploadIds = useMemo(() => readyItems.map(item => item.uploadId), [readyItems]);
    const readyUploads = useMemo<AgentUploadAttachmentPreview[]>(
        () => readyItems.map(item => ({
            attachmentId: '',
            fileName: item.fileName,
            mediaType: item.mediaType,
            sizeBytes: item.sizeBytes,
            lineCount: item.lineCount,
        })),
        [readyItems],
    );

    return {
        items,
        limitError,
        uploading: items.some(item => item.status === 'uploading'),
        uploadIds,
        readyUploads,
        addFiles,
        removeFile,
        clear,
        discardAll,
    };
}
