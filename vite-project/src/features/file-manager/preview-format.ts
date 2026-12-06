export type PreviewFormat = { kind: 'text' | 'image' | 'pdf' | 'video' | 'audio'; mime: string };
const extensions: Record<string, string> = {
    jpg: 'image/jpeg', jpeg: 'image/jpeg', jfif: 'image/jpeg', png: 'image/png', apng: 'image/apng',
    gif: 'image/gif', webp: 'image/webp', bmp: 'image/bmp', ico: 'image/x-icon', avif: 'image/avif', heic: 'image/heic',
    pdf: 'application/pdf', mp4: 'video/mp4', m4v: 'video/mp4', webm: 'video/webm', mov: 'video/quicktime',
    mp3: 'audio/mpeg', m4a: 'audio/mp4', aac: 'audio/aac', wav: 'audio/wav', flac: 'audio/flac',
    oga: 'audio/ogg', ogg: 'audio/ogg', opus: 'audio/ogg',
};
const textExtensions = new Set(('txt text log md markdown csv tsv json jsonl ndjson yaml yml toml ini conf cfg properties ' +
    'sql srt vtt diff patch html htm xml svg css scss js jsx mjs cjs ts tsx py rs go java kt swift c h cpp hpp cs ' +
    'sh bash zsh ps1 rb php lua dart vue svelte gradle cmake gitignore editorconfig').split(' '));
const textNames = new Set(['readme', 'dockerfile', 'makefile', 'license', 'changelog', 'cmakelists.txt']);

export function previewFormat(name: string): PreviewFormat | null {
    const lower = name.toLowerCase();
    const ext = lower.includes('.') ? lower.slice(lower.lastIndexOf('.') + 1) : '';
    if (textNames.has(lower) || textExtensions.has(ext)) return { kind: 'text', mime: 'text/plain' };
    const mime = Object.hasOwn(extensions, ext) ? extensions[ext] : undefined;
    if (!mime) return null;
    const kind = ext === 'pdf' ? 'pdf' : mime.startsWith('image/') ? 'image' : mime.startsWith('video/') ? 'video' : 'audio';
    return { kind, mime };
}

export function decodePreviewText(buffer: ArrayBuffer) {
    const bytes = new Uint8Array(buffer);
    const encoding = bytes[0] === 0xff && bytes[1] === 0xfe ? 'utf-16le'
        : bytes[0] === 0xfe && bytes[1] === 0xff ? 'utf-16be' : 'utf-8';
    return new TextDecoder(encoding, { fatal: true }).decode(bytes);
}

export function previewLimit(kind: PreviewFormat['kind']) {
    return (kind === 'text' ? 1 : 16) * 1024 * 1024;
}
