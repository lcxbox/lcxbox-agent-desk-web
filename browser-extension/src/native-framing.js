import { MAX_MESSAGE_BYTES, SCHEMA_VERSION } from "./protocol.js";

export const NATIVE_HOST_NAME = "com.lcxbox.agent_desk";
const MAX_CHUNKS_PER_MESSAGE = 1024;

function decodeBase64Bytes(encoded) {
    if (
        typeof encoded !== "string"
        || encoded.length === 0
        || encoded.length % 4 !== 0
        || !/^[A-Za-z0-9+/]+={0,2}$/u.test(encoded)
    ) {
        throw new Error("invalid_chunk_base64");
    }
    const binary = atob(encoded);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) {
        bytes[i] = binary.charCodeAt(i);
    }
    return bytes;
}

export function createChunkAssembler({
    schemaVersion = SCHEMA_VERSION,
    maxMessageBytes = MAX_MESSAGE_BYTES,
} = {}) {
    let active = null;
    const decoder = new TextDecoder("utf-8", { fatal: true });

    function reset() {
        active = null;
    }

    function push(message) {
        if (!message || typeof message !== "object" || Array.isArray(message)) {
            reset();
            throw new Error("invalid_native_message");
        }
        if (message.type !== "chunk") {
            if (active !== null) {
                reset();
                throw new Error("incomplete_chunk_stream");
            }
            const text = JSON.stringify(message);
            if (new TextEncoder().encode(text).length > maxMessageBytes) {
                throw new Error("message_too_large");
            }
            return { message, text };
        }

        if (
            message.schema_version !== schemaVersion
            || typeof message.stream_id !== "string"
            || message.stream_id.length === 0
            || message.stream_id.length > 256
            || !Number.isInteger(message.total)
            || message.total < 1
            || message.total > MAX_CHUNKS_PER_MESSAGE
            || !Number.isInteger(message.index)
            || message.index < 0
            || message.index >= message.total
        ) {
            reset();
            throw new Error("invalid_chunk_envelope");
        }

        if (active === null) {
            if (message.index !== 0) {
                throw new Error("unexpected_chunk_index");
            }
            active = {
                streamId: message.stream_id,
                expectedIndex: 0,
                total: message.total,
                chunks: [],
                totalBytes: 0,
            };
        } else if (
            message.stream_id !== active.streamId
            || message.total !== active.total
            || message.index !== active.expectedIndex
        ) {
            reset();
            throw new Error("chunk_sequence_mismatch");
        }

        let bytes;
        try {
            bytes = decodeBase64Bytes(message.data_base64);
        } catch (error) {
            reset();
            throw error;
        }
        if (active.totalBytes + bytes.length > maxMessageBytes) {
            reset();
            throw new Error("message_too_large");
        }

        active.chunks.push(bytes);
        active.totalBytes += bytes.length;
        active.expectedIndex += 1;

        if (active.expectedIndex < active.total) {
            return null;
        }

        const combined = new Uint8Array(active.totalBytes);
        let offset = 0;
        for (const chunk of active.chunks) {
            combined.set(chunk, offset);
            offset += chunk.length;
        }
        reset();

        const text = decoder.decode(combined);
        const assembled = JSON.parse(text);
        if (!assembled || typeof assembled !== "object" || Array.isArray(assembled) || assembled.type === "chunk") {
            throw new Error("invalid_assembled_message");
        }
        return { message: assembled, text };
    }

    return { push, reset };
}
