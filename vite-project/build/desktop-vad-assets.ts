import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, join } from 'node:path'
import type { Plugin } from 'vite'

const resolve = createRequire(import.meta.url).resolve

/**
 * Production Vite plugin that emits versioned Silero VAD and ONNX Runtime Web
 * assets under `vad/<vad-version>-<ort-version>/` so speech dictation loads
 * strictly from the same host (`/vad/...` or `/console/vad/...`) without CDNs.
 *
 * Unlike the PoC plugin, this never replaces `index.html` and runs in normal
 * development and production builds.
 */
export function desktopVadAssets(): Plugin {
    const files = new Map<string, Buffer>()
    let basePath = ''

    return {
        name: 'desktop-vad-assets',
        config() {
            const vadDir = dirname(resolve('@ricky0123/vad-web'))
            const ortDir = dirname(resolve('onnxruntime-web/wasm'))
            const readVersion = (dir: string) =>
                JSON.parse(readFileSync(join(dir, '../package.json'), 'utf8')).version as string
            basePath = `vad/${readVersion(vadDir)}-${readVersion(ortDir)}/`
            files.clear()
            for (const name of ['silero_vad_v5.onnx', 'vad.worklet.bundle.min.js']) {
                files.set(basePath + name, readFileSync(join(vadDir, name)))
            }
            for (const ext of ['mjs', 'wasm']) {
                const name = `ort-wasm-simd-threaded.${ext}`
                files.set(basePath + name, readFileSync(join(ortDir, name)))
            }
            return {
                define: {
                    __DESKTOP_VAD_PATH__: JSON.stringify(basePath),
                },
                resolve: {
                    conditions: [
                        'onnxruntime-web-use-extern-wasm',
                        'module',
                        'browser',
                        'development|production',
                    ],
                },
            }
        },
        generateBundle() {
            for (const [fileName, source] of files) {
                this.emitFile({ type: 'asset', fileName, source })
            }
        },
        configureServer(server) {
            server.middlewares.use((req, res, next) => {
                const urlPath = req.url?.split('?')[0] ?? ''
                if (!urlPath.startsWith(server.config.base)) return next()
                const rel = urlPath.slice(server.config.base.length)
                const data = files.get(rel)
                if (!data) {
                    // Mirror production behavior: missing VAD assets return 404, not SPA index.
                    if (rel === 'vad' || rel.startsWith('vad/')) {
                        res.statusCode = 404
                        res.end('404 Not Found')
                        return
                    }
                    return next()
                }
                res.setHeader(
                    'Content-Type',
                    urlPath.endsWith('.wasm')
                        ? 'application/wasm'
                        : urlPath.endsWith('.onnx')
                            ? 'application/octet-stream'
                            : 'text/javascript',
                )
                res.end(data)
            })
        },
    }
}
