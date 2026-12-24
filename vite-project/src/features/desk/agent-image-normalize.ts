export const MAX_IMAGE_INPUT_BYTES = 25 * 1024 * 1024;
export const MAX_IMAGE_OUTPUT_BYTES = 400_000;
export const MAX_IMAGES_PER_MESSAGE = 4;

const PASSTHROUGH_IMAGE_TYPES = new Set(['image/jpeg', 'image/png', 'image/webp']);

const IMAGE_EXTENSION_TO_MIME: Readonly<Record<string, string>> = {
    jpg: 'image/jpeg',
    jpeg: 'image/jpeg',
    jpe: 'image/jpeg',
    jfif: 'image/jpeg',
    png: 'image/png',
    apng: 'image/apng',
    webp: 'image/webp',
    heic: 'image/heic',
    heif: 'image/heif',
    avif: 'image/avif',
    bmp: 'image/bmp',
    gif: 'image/gif',
    tif: 'image/tiff',
    tiff: 'image/tiff',
    ico: 'image/x-icon',
};

const EDGE_LADDER = [1920, 1600, 1280, 1024] as const;
const QUALITY_LADDER = [0.85, 0.75, 0.65, 0.55] as const;
const ENCODE_FORMATS = ['image/webp', 'image/jpeg'] as const;

export type ImageNormalizeErrorCode = 'too_large' | 'decode_failed';

export class ImageNormalizeError extends Error {
    readonly code: ImageNormalizeErrorCode;

    constructor(code: ImageNormalizeErrorCode, message: string) {
        super(message);
        this.name = 'ImageNormalizeError';
        this.code = code;
    }
}

export type NormalizedAgentImage = {
    file: File;
    mediaType: string;
    width?: number;
    height?: number;
};

function fileExtension(name: string): string {
    const dot = name.lastIndexOf('.');
    return dot >= 0 && dot < name.length - 1 ? name.slice(dot + 1).toLowerCase() : '';
}

export function isImageFile(file: Pick<File, 'name' | 'type'>): boolean {
    const mime = file.type?.toLowerCase() ?? '';
    if (mime.startsWith('image/')) return true;
    const ext = fileExtension(file.name);
    return ext !== '' && Object.hasOwn(IMAGE_EXTENSION_TO_MIME, ext);
}

function extensionForMime(mime: string): string {
    if (mime === 'image/webp') return 'webp';
    if (mime === 'image/png') return 'png';
    return 'jpg';
}

function replaceExtension(name: string, mime: string): string {
    const ext = extensionForMime(mime);
    const trimmed = name.trim();
    if (!trimmed) return `image.${ext}`;
    const dot = trimmed.lastIndexOf('.');
    const base = dot > 0 ? trimmed.slice(0, dot) : trimmed;
    return `${base}.${ext}`;
}

function fitWithin(width: number, height: number, maxEdge: number): { width: number; height: number } {
    const longest = Math.max(width, height);
    if (longest <= maxEdge) return { width, height };
    const scale = maxEdge / longest;
    return {
        width: Math.max(1, Math.round(width * scale)),
        height: Math.max(1, Math.round(height * scale)),
    };
}

async function encodeScaledBitmap(
    bitmap: ImageBitmap,
    width: number,
    height: number,
    mime: string,
    quality: number,
): Promise<Blob | null> {
    if (typeof OffscreenCanvas !== 'undefined') {
        const canvas = new OffscreenCanvas(width, height);
        const ctx = canvas.getContext('2d');
        if (!ctx) return null;
        if (mime === 'image/jpeg') {
            ctx.fillStyle = '#ffffff';
            ctx.fillRect(0, 0, width, height);
        }
        ctx.drawImage(bitmap, 0, 0, width, height);
        const blob = await canvas.convertToBlob({ type: mime, quality });
        return blob.type === mime ? blob : null;
    }
    if (typeof document === 'undefined') return null;
    const canvas = document.createElement('canvas');
    canvas.width = width;
    canvas.height = height;
    const ctx = canvas.getContext('2d');
    if (!ctx) return null;
    if (mime === 'image/jpeg') {
        ctx.fillStyle = '#ffffff';
        ctx.fillRect(0, 0, width, height);
    }
    ctx.drawImage(bitmap, 0, 0, width, height);
    return new Promise<Blob | null>((resolve) => {
        canvas.toBlob(
            (blob) => resolve(blob && blob.type === mime ? blob : null),
            mime,
            quality,
        );
    });
}

export async function normalizeAgentImage(file: File): Promise<NormalizedAgentImage> {
    if (file.size <= 0 || file.size > MAX_IMAGE_INPUT_BYTES) {
        throw new ImageNormalizeError('too_large', 'Image must be non-empty and at most 25 MiB before compression.');
    }
    const rawType = (file.type ?? '').toLowerCase();
    if (PASSTHROUGH_IMAGE_TYPES.has(rawType) && file.size <= MAX_IMAGE_OUTPUT_BYTES) {
        return { file, mediaType: rawType };
    }
    if (typeof createImageBitmap !== 'function') {
        throw new ImageNormalizeError('decode_failed', 'Browser cannot decode this image.');
    }
    let bitmap: ImageBitmap;
    try {
        bitmap = await createImageBitmap(file);
    } catch {
        throw new ImageNormalizeError('decode_failed', 'Image could not be decoded.');
    }
    try {
        if (!bitmap.width || !bitmap.height) {
            throw new ImageNormalizeError('decode_failed', 'Image has invalid dimensions.');
        }
        for (const maxEdge of EDGE_LADDER) {
            const { width, height } = fitWithin(bitmap.width, bitmap.height, maxEdge);
            for (const mime of ENCODE_FORMATS) {
                for (const quality of QUALITY_LADDER) {
                    let blob: Blob | null = null;
                    try {
                        blob = await encodeScaledBitmap(bitmap, width, height, mime, quality);
                    } catch {
                        blob = null;
                    }
                    if (!blob) break;
                    if (blob.size > 0 && blob.size <= MAX_IMAGE_OUTPUT_BYTES) {
                        return {
                            file: new File([blob], replaceExtension(file.name, blob.type), { type: blob.type }),
                            mediaType: blob.type,
                            width,
                            height,
                        };
                    }
                }
            }
        }
        throw new ImageNormalizeError('too_large', 'Image could not be compressed within 400,000 bytes.');
    } finally {
        bitmap.close?.();
    }
}
