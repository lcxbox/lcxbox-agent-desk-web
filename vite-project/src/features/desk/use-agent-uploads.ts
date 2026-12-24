import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { AGENT_UPLOAD_ERROR_KEYS, deskErrorMessage } from '@/lib/desk-error-i18n';
import { deleteAgentUploads, uploadAgentFile } from '@/services/clients';
import type { AgentUploadDto } from '@/services/types';
import {
    ImageNormalizeError,
    isImageFile,
    MAX_IMAGE_INPUT_BYTES,
    MAX_IMAGES_PER_MESSAGE,
    normalizeAgentImage,
} from './agent-image-normalize';

export const MAX_RAW_UPLOAD_BYTES = 4 * 1024 * 1024;
export const MAX_UPLOADS_PER_MESSAGE = 8;

export type AgentComposerUploadItem = {
    localId: string;
    fileName: string;
    sizeBytes: number;
    kind: 'text' | 'image';
    status: 'uploading' | 'ready' | 'error';
    uploadId?: string;
    mediaType?: string;
    lineCount?: number | null;
    width?: number | null;
    height?: number | null;
    previewUrl?: string;
    error?: string;
};

export type AgentUploadAttachmentPreview = {
    attachmentId: string;
    fileName: string;
    kind?: string;
    mediaType: string;
    sizeBytes: number;
    lineCount?: number | null;
    width?: number | null;
    height?: number | null;
    previewUrl?: string;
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

function createPreviewUrl(file: File): string | undefined {
    if (typeof URL === 'undefined' || typeof URL.createObjectURL !== 'function') return undefined;
    try {
        return URL.createObjectURL(file);
    } catch {
        return undefined;
    }
}

function revokeObjectUrl(url?: string) {
    if (!url || typeof URL === 'undefined' || typeof URL.revokeObjectURL !== 'function') return;
    try {
        URL.revokeObjectURL(url);
    } catch {
        // Ignore teardown failures in non-browser environments.
    }
}

function toReadyItem(
    current: AgentComposerUploadItem,
    data: AgentUploadDto,
    fallbackDimensions?: { width?: number; height?: number },
): AgentComposerUploadItem {
    const kind = data.kind === 'image' || data.media_type.startsWith('image/') ? 'image' : 'text';
    return {
        localId: current.localId,
        fileName: data.file_name,
        sizeBytes: data.size_bytes,
        kind,
        status: 'ready',
        uploadId: data.upload_id,
        mediaType: data.media_type,
        ...(data.line_count != null ? { lineCount: data.line_count } : {}),
        ...(data.width != null ? { width: data.width } : fallbackDimensions?.width != null ? { width: fallbackDimensions.width } : {}),
        ...(data.height != null ? { height: data.height } : fallbackDimensions?.height != null ? { height: fallbackDimensions.height } : {}),
        ...(current.previewUrl ? { previewUrl: current.previewUrl } : {}),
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
    const activePreviewUrlsRef = useRef(new Map<string, string>());
    // Preview URLs handed off to sent optimistic messages stay alive until
    // replaced by the durable snapshot or unmounted.
    const handedOffPreviewUrlsRef = useRef(new Set<string>());

    useEffect(() => () => {
        epochRef.current += 1;
        for (const controller of inFlightControllers.current.values()) controller.abort();
        inFlightControllers.current.clear();
        for (const url of activePreviewUrlsRef.current.values()) revokeObjectUrl(url);
        activePreviewUrlsRef.current.clear();
        for (const url of handedOffPreviewUrlsRef.current) revokeObjectUrl(url);
        handedOffPreviewUrlsRef.current.clear();
    }, []);

    const releasePreviewUrls = useCallback((urls: Iterable<string>) => {
        for (const url of urls) {
            if (handedOffPreviewUrlsRef.current.delete(url)) {
                revokeObjectUrl(url);
            }
        }
    }, []);

    const syncHandedOffPreviews = useCallback((stillUsedUrls: ReadonlySet<string>) => {
        for (const url of [...handedOffPreviewUrlsRef.current]) {
            if (!stillUsedUrls.has(url)) {
                handedOffPreviewUrlsRef.current.delete(url);
                revokeObjectUrl(url);
            }
        }
    }, []);

    const uploadOne = useCallback(async (
        localId: string,
        originalFile: File,
        kind: 'text' | 'image',
        epoch: number,
    ) => {
        const controller = new AbortController();
        inFlightControllers.current.set(localId, controller);
        try {
            let fileToSend = originalFile;
            let fallbackDimensions: { width?: number; height?: number } | undefined;
            if (kind === 'image') {
                const normalized = await normalizeAgentImage(originalFile);
                if (epochRef.current !== epoch || removedIdsRef.current.has(localId)) return;
                fileToSend = normalized.file;
                fallbackDimensions = { width: normalized.width, height: normalized.height };
            }
            const bytes = await readFileBytes(fileToSend);
            if (epochRef.current !== epoch || removedIdsRef.current.has(localId)) return;
            const response = await uploadAgentFile(
                { file_name: fileToSend.name, content_base64: bytesToBase64(bytes) },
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
            setItems(current => current.map(item => item.localId === localId
                ? toReadyItem(item, uploaded, fallbackDimensions)
                : item));
        } catch (error) {
            if (epochRef.current !== epoch || removedIdsRef.current.has(localId) || controller.signal.aborted) return;
            const message = error instanceof ImageNormalizeError
                ? translate.current(error.code === 'too_large'
                    ? 'pages.aiAgent.uploads.imageTooLarge'
                    : 'pages.aiAgent.uploads.imageDecodeFailed')
                : translate.current('pages.aiAgent.uploads.uploadFailed');
            setItems(current => current.map(item => item.localId === localId
                ? { ...item, status: 'error', error: message } : item));
        } finally {
            inFlightControllers.current.delete(localId);
        }
    }, []);

    const addFiles = useCallback((files: FileList | File[]) => {
        const list = Array.from(files);
        if (!list.length) return;
        const activeItems = itemsRef.current.filter(item => item.status !== 'error');
        let remainingTotal = Math.max(0, MAX_UPLOADS_PER_MESSAGE - activeItems.length);
        let remainingImages = Math.max(
            0,
            MAX_IMAGES_PER_MESSAGE - activeItems.filter(item => item.kind === 'image').length,
        );
        let totalRejected = false;
        let imageRejected = false;

        const epoch = epochRef.current;
        const additions: AgentComposerUploadItem[] = [];
        const toUpload: Array<{ localId: string; file: File; kind: 'text' | 'image' }> = [];

        for (const file of list) {
            const isImage = isImageFile(file);
            if (remainingTotal <= 0) {
                totalRejected = true;
                continue;
            }
            if (isImage && remainingImages <= 0) {
                imageRejected = true;
                continue;
            }
            remainingTotal -= 1;
            if (isImage) remainingImages -= 1;

            const localId = `upload-${++nextLocalId.current}`;
            const maxBytes = isImage ? MAX_IMAGE_INPUT_BYTES : MAX_RAW_UPLOAD_BYTES;
            if (file.size <= 0 || file.size > maxBytes) {
                additions.push({
                    localId,
                    fileName: file.name,
                    sizeBytes: file.size,
                    kind: isImage ? 'image' : 'text',
                    status: 'error',
                    error: translate.current(isImage
                        ? 'pages.aiAgent.uploads.imageTooLarge'
                        : 'pages.aiAgent.uploads.fileTooLarge'),
                });
            } else {
                const previewUrl = isImage ? createPreviewUrl(file) : undefined;
                if (previewUrl) activePreviewUrlsRef.current.set(localId, previewUrl);
                additions.push({
                    localId,
                    fileName: file.name,
                    sizeBytes: file.size,
                    kind: isImage ? 'image' : 'text',
                    status: 'uploading',
                    ...(previewUrl ? { previewUrl } : {}),
                });
                toUpload.push({ localId, file, kind: isImage ? 'image' : 'text' });
            }
        }

        setLimitError(
            imageRejected
                ? translate.current('pages.aiAgent.uploads.tooManyImages')
                : totalRejected
                    ? translate.current('pages.aiAgent.uploads.tooManyPerMessage')
                    : null,
        );
        if (!additions.length) return;
        setItems(current => [...current, ...additions]);
        for (const entry of toUpload) {
            void uploadOne(entry.localId, entry.file, entry.kind, epoch);
        }
    }, [uploadOne]);

    const removeFile = useCallback((localId: string) => {
        const target = itemsRef.current.find(item => item.localId === localId);
        removedIdsRef.current.add(localId);
        inFlightControllers.current.get(localId)?.abort();
        inFlightControllers.current.delete(localId);
        const url = activePreviewUrlsRef.current.get(localId);
        if (url) {
            activePreviewUrlsRef.current.delete(localId);
            revokeObjectUrl(url);
        }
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
        // Defer revoking image preview URLs so optimistic transcript previews
        // stay rendered until the snapshot replaces them (or unmount).
        for (const url of activePreviewUrlsRef.current.values()) {
            handedOffPreviewUrlsRef.current.add(url);
        }
        activePreviewUrlsRef.current.clear();
        removedIdsRef.current.clear();
        setLimitError(null);
        setItems([]);
    }, []);

    const discardAll = useCallback(() => {
        const readyIds = itemsRef.current
            .map(item => item.uploadId)
            .filter((id): id is string => Boolean(id));
        epochRef.current += 1;
        for (const controller of inFlightControllers.current.values()) controller.abort();
        inFlightControllers.current.clear();
        for (const url of activePreviewUrlsRef.current.values()) revokeObjectUrl(url);
        activePreviewUrlsRef.current.clear();
        removedIdsRef.current.clear();
        setLimitError(null);
        setItems([]);
        if (readyIds.length) {
            void deleteAgentUploads({ upload_ids: readyIds }).catch(() => {});
        }
    }, []);

    const readyItems = useMemo(
        () => items.filter((item): item is AgentComposerUploadItem & {
            status: 'ready';
            uploadId: string;
            mediaType: string;
        } => item.status === 'ready' && Boolean(item.uploadId)),
        [items],
    );

    const uploadIds = useMemo(() => readyItems.map(item => item.uploadId), [readyItems]);
    const readyUploads = useMemo<AgentUploadAttachmentPreview[]>(
        () => readyItems.map(item => ({
            attachmentId: '',
            fileName: item.fileName,
            kind: item.kind,
            mediaType: item.mediaType,
            sizeBytes: item.sizeBytes,
            ...(item.lineCount != null ? { lineCount: item.lineCount } : {}),
            ...(item.width != null ? { width: item.width } : {}),
            ...(item.height != null ? { height: item.height } : {}),
            ...(item.previewUrl ? { previewUrl: item.previewUrl } : {}),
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
        releasePreviewUrls,
        syncHandedOffPreviews,
    };
}
