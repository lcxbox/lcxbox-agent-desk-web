import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import type { Plugin } from 'vite';

export function filePreviewWorker(root: string): Plugin {
    const fileName = 'file-preview-sw.js';
    const source = () => readFileSync(resolve(root, 'src/features/file-manager/file-preview-sw.js'), 'utf8');
    return {
        name: 'file-preview-worker',
        generateBundle() {
            this.emitFile({ type: 'asset', fileName, source: source() });
        },
        configureServer(server) {
            server.middlewares.use((req, res, next) => {
                if (req.url?.split('?')[0] !== server.config.base + fileName) return next();
                res.setHeader('Content-Type', 'application/javascript');
                res.end(source());
            });
        },
    };
}
