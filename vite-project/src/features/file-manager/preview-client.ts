import type { PreviewCache } from './preview-cache';
import { v4 as uuid } from 'uuid';
import { deskErrorCodeEnum } from '@/services/types';
import type { BinaryChunk, FileTransferMessage } from './file-transfer-protocol';
import { TRANSFER_INACTIVITY_TIMEOUT_MS } from './transfer-registry';

export interface PreviewReader {
    signal: AbortSignal;
    size: number;
    read(offset: number, length: number, signal: AbortSignal): Promise<ArrayBuffer>;
    close(): void;
}

export class PreviewError extends Error {
    readonly code?: number;
    constructor(message: string, code?: number) { super(message); this.code = code; }
}

interface Pending {
    control(message: FileTransferMessage): void;
    chunk(chunk: BinaryChunk): void;
    reject(error: Error): void;
}

/** Owns preview requests on exactly one ordered file channel. */
export class PreviewClient {
    private readonly pending = new Map<string, Pending>();
    private readonly readers = new Map<string, AbortController>();

    readonly channel: RTCDataChannel;
    private readonly cacheScope?: string;
    constructor(channel: RTCDataChannel, cacheScope?: string) {
        this.channel = channel;
        this.cacheScope = cacheScope;
    }

    private send(message: FileTransferMessage) {
        this.channel.send(JSON.stringify(message));
    }

    private cancel(id: string) {
        if (this.channel.readyState === 'open') this.send({ type: 'transfer_cancel', transfer_id: id });
    }

    private request<T>(message: FileTransferMessage, signal: AbortSignal,
        handlers: (resolve: (value: T) => void) => Pick<Pending, 'control' | 'chunk'>): Promise<T> {
        const id = message.transfer_id;
        return new Promise((resolve, reject) => {
            signal.throwIfAborted();
            let timer: ReturnType<typeof setTimeout>;
            const finish = () => {
                clearTimeout(timer);
                signal.removeEventListener('abort', cancel);
                return this.pending.delete(id);
            };
            const fail = (error: Error) => { if (finish()) reject(error); };
            const cancel = () => {
                fail(new DOMException('Preview closed', 'AbortError'));
                this.cancel(id);
            };
            const touch = () => {
                clearTimeout(timer);
                timer = setTimeout(() => {
                    fail(new PreviewError('File transfer timed out', deskErrorCodeEnum.TIMEOUT));
                    this.cancel(id);
                }, TRANSFER_INACTIVITY_TIMEOUT_MS);
            };
            const receiver = handlers(value => { if (finish()) resolve(value); });
            this.pending.set(id, {
                control: msg => {
                    touch();
                    if (msg.type === 'transfer_error') fail(new PreviewError(msg.message, msg.error_code));
                    else receiver.control(msg);
                },
                chunk: chunk => { touch(); receiver.chunk(chunk); },
                reject: fail,
            });
            signal.addEventListener('abort', cancel, { once: true });
            touch();
            try { this.send(message); } catch (e) { fail(e as Error); }
        });
    }

    accept(message: FileTransferMessage | BinaryChunk): boolean {
        const binary = 'chunkData' in message;
        const id = binary ? message.transferId : message.transfer_id;
        const pending = this.pending.get(id);
        if (!pending) {
            if (!binary && message.type === 'transfer_error') {
                const reader = this.readers.get(id);
                if (reader) {
                    this.readers.delete(id);
                    reader.abort(new PreviewError(message.message, message.error_code));
                    return true;
                }
            }
            return false;
        }
        try {
            if (binary) pending.chunk(message);
            else pending.control(message);
        } catch (error) {
            pending.reject(error as Error);
            this.cancel(id);
        }
        return true;
    }

    dispose() {
        for (const pending of this.pending.values()) pending.reject(new Error('File channel closed'));
        for (const reader of this.readers.values()) reader.abort(new Error('File channel closed'));
        this.readers.clear();
    }

    blob(path: string, mime: string, limit: number, signal: AbortSignal, progress: (bytes: number) => void,
        awaitingApproval?: () => void, cache?: PreviewCache) {
        const key = this.cacheScope && JSON.stringify([this.cacheScope, path]);
        const candidate = key ? cache?.take(key) : undefined;
        const id = uuid();
        let bytes: Uint8Array<ArrayBuffer> | undefined;
        let totalChunks = 0;
        let nextChunk = 0;
        let received = 0;
        return this.request<Blob>({
            type: 'download_request', transfer_id: id, file_path: path,
            preview_limit: limit, if_preview_sha256: candidate?.sha256,
        }, signal, resolve => ({
            control(msg) {
                if (msg.type === 'file_read_state_changed') awaitingApproval?.();
                if (msg.type === 'download_response') {
                    if (!Number.isSafeInteger(msg.file_size) || msg.file_size < 0 || msg.file_size > limit)
                        throw new RangeError('Preview size limit');
                    if (bytes) throw new Error('Duplicate file metadata');
                    bytes = new Uint8Array(msg.file_size);
                    totalChunks = msg.total_chunks;
                } else if (msg.type === 'transfer_complete') {
                    const sha256 = msg.preview_sha256;
                    if (typeof sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(sha256)) throw new Error('Missing preview version');
                    let blob: Blob;
                    if (msg.preview_unchanged) {
                        if (bytes || candidate?.sha256 !== sha256) throw new Error('Invalid preview confirmation');
                        blob = candidate.blob;
                    } else {
                        if (!bytes || received !== bytes.length || nextChunk !== totalChunks) throw new Error('Incomplete file');
                        blob = new Blob([bytes], { type: mime });
                    }
                    if (key) cache?.put(key, { blob, sha256 });
                    resolve(blob);
                }
            },
            chunk({ chunkIndex, chunkData }) {
                if (!bytes || chunkIndex !== nextChunk || nextChunk >= totalChunks || !chunkData.length ||
                    received + chunkData.length > bytes.length) throw new Error('Invalid file data');
                bytes.set(chunkData, received);
                nextChunk++;
                received += chunkData.length;
                progress(received);
            },
        }));
    }

    async open(path: string, signal: AbortSignal, awaitingApproval?: () => void): Promise<PreviewReader> {
        const id = uuid();
        const size = await this.request<number>({ type: 'open_file_read', transfer_id: id, file_path: path }, signal, resolve => ({
            control(msg) {
                if (msg.type === 'file_read_state_changed') awaitingApproval?.();
                if (msg.type === 'file_read_opened') {
                    if (!Number.isSafeInteger(msg.file_size) || msg.file_size < 0) throw new RangeError('Invalid file size');
                    resolve(msg.file_size);
                }
            },
            chunk() { throw new Error('Unexpected file data'); },
        }));
        const lifetime = new AbortController();
        this.readers.set(id, lifetime);
        const close = () => {
            signal.removeEventListener('abort', close);
            if (!this.readers.delete(id)) return;
            lifetime.abort();
            if (this.channel.readyState === 'open') this.send({ type: 'close_file_read', transfer_id: id });
        };
        signal.addEventListener('abort', close, { once: true });
        if (signal.aborted) { close(); signal.throwIfAborted(); }
        return {
            size, close, signal: lifetime.signal,
            read: (offset, length, requestSignal) => {
                lifetime.signal.throwIfAborted();
                return this.request<ArrayBuffer>({
                    type: 'read_file_range', transfer_id: uuid(), read_id: id, offset, length,
                }, AbortSignal.any([lifetime.signal, requestSignal]), resolve => ({
                    control() {},
                    chunk({ chunkIndex, chunkData }) {
                        if (chunkIndex !== 0 || chunkData.length !== length) throw new Error('Incomplete range');
                        resolve(chunkData.slice().buffer);
                    },
                }));
            },
        };
    }
}
