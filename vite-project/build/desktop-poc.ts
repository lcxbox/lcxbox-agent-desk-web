import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, join } from 'node:path'
import type { Plugin } from 'vite'

const resolve = createRequire(import.meta.url).resolve

export function desktopPoc(): Plugin {
    const files = new Map<string, Buffer>()
    return {
        name: 'desktop-poc',
        apply: (_, env) => env.mode === 'desktop-poc',
        config(config) {
            const vad = dirname(resolve('@ricky0123/vad-web'))
            const ort = dirname(resolve('onnxruntime-web/wasm'))
            const version = (dir: string) => JSON.parse(readFileSync(join(dir, '../package.json'), 'utf8')).version
            const base = 'vad/' + version(vad) + '-' + version(ort) + '/'
            for (const name of ['silero_vad_v5.onnx', 'vad.worklet.bundle.min.js']) {
                files.set(base + name, readFileSync(join(vad, name)))
            }
            for (const ext of ['mjs', 'wasm']) {
                const name = 'ort-wasm-simd-threaded.' + ext
                files.set(base + name, readFileSync(join(ort, name)))
            }
            return {
                publicDir: false,
                define: { __DESKTOP_VAD_PATH__: JSON.stringify(base) },
                resolve: { conditions: ['onnxruntime-web-use-extern-wasm', 'module', 'browser', 'development|production'] },
                build: { outDir: config.build?.outDir ?? 'dist-desktop-poc' },
            }
        },
        transformIndexHtml: {
            order: 'pre',
            handler(html) {
                return html.replace('/src/main.tsx', '/src/desktop-poc.ts').replace(/<link rel="icon"[^>]*>/, '')
            },
        },
        generateBundle() {
            for (const [fileName, source] of files) this.emitFile({ type: 'asset', fileName, source })
        },
        configureServer(server) {
            server.middlewares.use((req, res, next) => {
                const path = req.url?.split('?')[0] ?? ''
                const data = path.startsWith(server.config.base) && files.get(path.slice(server.config.base.length))
                if (!data) return next()
                res.setHeader('Content-Type', path.endsWith('.wasm') ? 'application/wasm'
                    : path.endsWith('.onnx') ? 'application/octet-stream' : 'text/javascript')
                res.end(data)
            })
        },
    }
}
