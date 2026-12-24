import { afterEach, describe, expect, it, vi } from 'vitest';
import {
    ImageNormalizeError,
    isImageFile,
    MAX_IMAGE_INPUT_BYTES,
    MAX_IMAGE_OUTPUT_BYTES,
    normalizeAgentImage,
} from './agent-image-normalize';

function makeImageFile(name: string, type: string, size: number) {
    const file = new File([new Uint8Array(Math.min(size, 64))], name, { type });
    if (size > 64) {
        Object.defineProperty(file, 'size', { value: size });
    }
    return file;
}

afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
});

describe('agent-image-normalize', () => {
    it('recognizes image MIME types and common image extensions', () => {
        expect(isImageFile(makeImageFile('photo.unknown', 'image/png', 10))).toBe(true);
        expect(isImageFile(makeImageFile('shot.WEBP', '', 10))).toBe(true);
        expect(isImageFile(makeImageFile('mobile.heic', '', 10))).toBe(true);
        expect(isImageFile(makeImageFile('notes.txt', 'text/plain', 10))).toBe(false);
        expect(isImageFile(makeImageFile('archive.zip', 'application/zip', 10))).toBe(false);
        expect(isImageFile(makeImageFile('Dockerfile', '', 10))).toBe(false);
    });

    it('passes through small JPEG/PNG/WebP images verbatim without re-encoding', async () => {
        const createBitmap = vi.fn();
        vi.stubGlobal('createImageBitmap', createBitmap);
        for (const [name, type] of [
            ['a.jpg', 'image/jpeg'],
            ['b.png', 'image/png'],
            ['c.webp', 'image/webp'],
        ] as const) {
            const file = makeImageFile(name, type, MAX_IMAGE_OUTPUT_BYTES);
            const result = await normalizeAgentImage(file);
            expect(result.file).toBe(file);
            expect(result.mediaType).toBe(type);
        }
        expect(createBitmap).not.toHaveBeenCalled();
    });

    it('rejects empty files and files exceeding 25 MiB pre-decode cap', async () => {
        await expect(normalizeAgentImage(makeImageFile('empty.png', 'image/png', 0)))
            .rejects.toMatchObject({ name: 'ImageNormalizeError', code: 'too_large' });
        await expect(normalizeAgentImage(makeImageFile('huge.png', 'image/png', MAX_IMAGE_INPUT_BYTES + 1)))
            .rejects.toMatchObject({ name: 'ImageNormalizeError', code: 'too_large' });
    });

    it('resizes and compresses oversized images to <= 400,000 bytes', async () => {
        const close = vi.fn();
        vi.stubGlobal('createImageBitmap', vi.fn().mockResolvedValue({ width: 4000, height: 3000, close }));
        const convertToBlob = vi.fn()
            .mockResolvedValueOnce(new Blob([new Uint8Array(600_000)], { type: 'image/webp' }))
            .mockResolvedValueOnce(new Blob([new Uint8Array(250_000)], { type: 'image/webp' }));
        const drawImage = vi.fn();
        const fillRect = vi.fn();
        vi.stubGlobal('OffscreenCanvas', class {
            width: number;
            height: number;
            constructor(width: number, height: number) {
                this.width = width;
                this.height = height;
            }
            getContext() {
                return { drawImage, fillRect, fillStyle: '' };
            }
            convertToBlob = convertToBlob;
        });

        const large = makeImageFile('camera.heic', 'image/heic', 6 * 1024 * 1024);
        const result = await normalizeAgentImage(large);

        expect(result.mediaType).toBe('image/webp');
        expect(result.file.name).toBe('camera.webp');
        expect(result.file.size).toBe(250_000);
        expect(result.width).toBe(1920);
        expect(result.height).toBe(1440);
        expect(close).toHaveBeenCalledTimes(1);
    });

    it('returns a decode_failed error for corrupt or undecodable images', async () => {
        vi.stubGlobal('createImageBitmap', vi.fn().mockRejectedValue(new Error('corrupt')));
        let caught: unknown;
        try {
            await normalizeAgentImage(makeImageFile('broken.jpg', 'image/jpeg', 600_000));
        } catch (error) {
            caught = error;
        }
        expect(caught).toBeInstanceOf(ImageNormalizeError);
        expect((caught as ImageNormalizeError).code).toBe('decode_failed');
    });
});
