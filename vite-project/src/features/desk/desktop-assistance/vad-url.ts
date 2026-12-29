/**
 * Resolve same-origin Silero VAD / ONNX Runtime Web asset paths for both OSS
 * (`/`) and Manager console (`/console/`). Fails closed if any path resolves
 * to an external origin or CDN URL.
 */
export function resolveVadAssetBase(baseUrl: string, vadDir: string): string {
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(vadDir) || vadDir.startsWith('//')) {
        throw new Error(`VAD asset directory must be relative: ${vadDir}`);
    }
    const normalizedBase = baseUrl.endsWith('/') ? baseUrl : `${baseUrl}/`;
    const cleanDir = vadDir.replace(/^\/+/, '');
    const resolved = `${normalizedBase}${cleanDir.endsWith('/') ? cleanDir : `${cleanDir}/`}`;
    assertSameOriginRelativePath(resolved);
    return resolved;
}

export function assertSameOriginRelativePath(path: string): void {
    if (!path.startsWith('/') || path.startsWith('//') || /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(path)) {
        throw new Error(`VAD asset path must be same-origin relative: ${path}`);
    }
}

export function vadAssetFiles(baseUrl: string, vadDir: string) {
    const base = resolveVadAssetBase(baseUrl, vadDir);
    return {
        baseAssetPath: base,
        onnxWASMBasePath: base,
        modelURL: `${base}silero_vad_v5.onnx`,
        workletURL: `${base}vad.worklet.bundle.min.js`,
        ortModuleURL: `${base}ort-wasm-simd-threaded.mjs`,
        ortWasmURL: `${base}ort-wasm-simd-threaded.wasm`,
    };
}
