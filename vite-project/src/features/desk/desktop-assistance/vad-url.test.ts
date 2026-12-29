import { describe, expect, it } from 'vitest';
import { assertSameOriginRelativePath, resolveVadAssetBase, vadAssetFiles } from './vad-url';

describe('vad-url', () => {
    it('builds strictly same-origin paths for both OSS and Manager console bases', () => {
        const oss = vadAssetFiles('/', 'vad/0.0.31-1.22.0/');
        expect(oss.baseAssetPath).toBe('/vad/0.0.31-1.22.0/');
        expect(oss.modelURL).toBe('/vad/0.0.31-1.22.0/silero_vad_v5.onnx');
        expect(oss.workletURL).toBe('/vad/0.0.31-1.22.0/vad.worklet.bundle.min.js');
        expect(oss.ortWasmURL).toBe('/vad/0.0.31-1.22.0/ort-wasm-simd-threaded.wasm');

        const consoleAssets = vadAssetFiles('/console/', 'vad/0.0.31-1.22.0/');
        expect(consoleAssets.baseAssetPath).toBe('/console/vad/0.0.31-1.22.0/');
        expect(consoleAssets.onnxWASMBasePath).toBe('/console/vad/0.0.31-1.22.0/');

        for (const value of [...Object.values(oss), ...Object.values(consoleAssets)]) {
            expect(value).not.toMatch(/https?:\/\//i);
            expect(value).not.toMatch(/^\/\//);
            expect(() => assertSameOriginRelativePath(value)).not.toThrow();
        }
    });

    it('rejects external CDN or protocol-relative paths', () => {
        expect(() => resolveVadAssetBase('/', 'https://cdn.example.com/vad/')).toThrow();
        expect(() => resolveVadAssetBase('/', '//cdn.example.com/vad/')).toThrow();
        expect(() => assertSameOriginRelativePath('https://cdn.example.com/vad/')).toThrow();
        expect(() => assertSameOriginRelativePath('//cdn.example.com/vad/')).toThrow();
        expect(() => assertSameOriginRelativePath('vad/0.0.31-1.22.0/')).toThrow();
    });
});
