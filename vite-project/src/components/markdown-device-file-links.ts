import { previewFormat, type PreviewFormat } from '@/features/file-manager/preview-format';

type MdNode = {
    type: string;
    value?: string;
    url?: string;
    children?: MdNode[];
    data?: { hProperties?: Record<string, unknown> };
};

export type KnownDeviceFile = {
    fullPath: string;
    relativePath?: string;
    uniqueRelativePath?: string;
    name: string;
    format: PreviewFormat;
    deviceRef: string;
};

export type DeviceFileLinkTarget = {
    path: string;
    name: string;
    format: PreviewFormat;
    deviceRef: string;
    trigger: HTMLElement;
};

export type RemarkDeviceFilesOptions = {
    deviceAliases?: Readonly<Record<string, string>>;
    defaultDeviceRef?: string | null;
    knownDeviceFiles?: readonly KnownDeviceFile[];
};

const SCHEME = 'device-file://';
const ALIAS_PATTERN = /^dev[1-9][0-9]*$/;
const WINDOWS_SLASH_DRIVE = /^\/[A-Za-z]:\//;
const LINE_SUFFIX = /^(?::\d+|#L\d+(?:-L\d+)?)$/;

export function fileBasename(path: string): string {
    const parts = path.split(/[\\/]/).filter(Boolean);
    return parts.at(-1) ?? '';
}

function hasControlChars(text: string): boolean {
    for (let index = 0; index < text.length; index += 1) {
        const charCode = text.charCodeAt(index);
        if (charCode <= 0x1f || charCode === 0x7f) return true;
    }
    return false;
}

/**
 * Normalize paths for fallback matching: unify Windows/POSIX slashes and
 * fold leading Windows drive letters while keeping the rest case-sensitive.
 */
export function normalizeMatchPath(path: string): string {
    const slash = path.replaceAll('\\', '/');
    return /^[A-Za-z]:\//.test(slash)
        ? `${slash[0].toLowerCase()}${slash.slice(1)}`
        : slash;
}

/**
 * Normalize prose for path substring matching while preserving 1:1 character offsets:
 * convert backslashes to slashes and fold Windows drive letters at boundary positions.
 */
function normalizeProseForPathMatch(text: string): string {
    return text
        .replaceAll('\\', '/')
        .replace(/(^|[^A-Za-z0-9_./:~-])([A-Z]):\//g, (_, prefix: string, drive: string) =>
            `${prefix}${drive.toLowerCase()}:/`,
        );
}

export function parseDeviceFileUri(
    rawUrl: string,
    options: Pick<RemarkDeviceFilesOptions, 'deviceAliases' | 'defaultDeviceRef'>,
): { path: string; name: string; format: PreviewFormat; deviceRef: string } | null {
    if (!rawUrl.startsWith(SCHEME)) return null;
    const withoutScheme = rawUrl.slice(SCHEME.length);
    const hashIndex = withoutScheme.indexOf('#');
    const body = hashIndex >= 0 ? withoutScheme.slice(0, hashIndex) : withoutScheme;
    if (!body) return null;

    let authority = '';
    let encodedPath = '';
    if (body.startsWith('/')) {
        encodedPath = body;
    } else {
        const slashIndex = body.indexOf('/');
        if (slashIndex <= 0) return null;
        authority = body.slice(0, slashIndex);
        encodedPath = body.slice(slashIndex);
    }

    let decodedPath: string;
    try {
        decodedPath = decodeURIComponent(encodedPath);
    } catch {
        return null;
    }
    if (!decodedPath || hasControlChars(decodedPath)) return null;

    const path = WINDOWS_SLASH_DRIVE.test(decodedPath) ? decodedPath.slice(1) : decodedPath;
    if (!path || path.endsWith('/') || path.endsWith('\\')) return null;

    let deviceRef: string | null = null;
    if (authority === '') {
        deviceRef = options.defaultDeviceRef || null;
    } else if (ALIAS_PATTERN.test(authority)) {
        deviceRef = options.deviceAliases?.[authority] ?? null;
    }
    if (!deviceRef) return null;

    const name = fileBasename(path);
    if (!name) return null;
    const format = previewFormat(name);
    if (!format) return null;

    return { path, name, format, deviceRef };
}

type MatchCandidate = {
    normalizedNeedle: string;
    file: KnownDeviceFile;
    allowRelativeSuffix?: false;
};

function buildFallbackCandidates(knownDeviceFiles: readonly KnownDeviceFile[] | undefined): MatchCandidate[] {
    if (!knownDeviceFiles?.length) return [];
    const byFullPath = new Map<string, KnownDeviceFile[]>();
    for (const file of knownDeviceFiles) {
        const normFull = normalizeMatchPath(file.fullPath);
        const list = byFullPath.get(normFull);
        if (list) list.push(file);
        else byFullPath.set(normFull, [file]);
    }
    const candidates: MatchCandidate[] = [];
    for (const [normFull, items] of byFullPath) {
        const uniqueDevices = new Set(items.map(item => item.deviceRef));
        if (uniqueDevices.size === 1) {
            candidates.push({ normalizedNeedle: normFull, file: items[0] });
        }
    }
    for (const file of knownDeviceFiles) {
        if (file.uniqueRelativePath && file.uniqueRelativePath.includes('/')) {
            candidates.push({
                normalizedNeedle: normalizeMatchPath(file.uniqueRelativePath),
                file,
            });
        }
    }
    candidates.sort((left, right) => right.normalizedNeedle.length - left.normalizedNeedle.length);
    return candidates;
}

function makeDeviceFileProperties(
    file: { path: string; name: string; deviceRef: string },
    inlineCode = false,
): Record<string, unknown> {
    return {
        'data-device-file-path': file.path,
        'data-device-file-name': file.name,
        'data-device-file-device': file.deviceRef,
        ...(inlineCode ? { 'data-device-file-inline-code': '1' } : {}),
    };
}

function isLeftBoundary(text: string, index: number): boolean {
    if (index === 0) return true;
    return !/[A-Za-z0-9_./\\:~-]/.test(text[index - 1]);
}

function isRightBoundary(text: string, end: number): boolean {
    if (end >= text.length) return true;
    const next = text[end];
    if (next === '.') {
        // Reject `.bak` / `.2` extensions, allow a trailing sentence period before whitespace or closing punctuation.
        return end + 1 >= text.length || /[\s)\]}'"，。；：、！？]/.test(text[end + 1]);
    }
    return !/[A-Za-z0-9_/\\~-]/.test(next);
}

function consumeLineSuffix(text: string, from: number): number {
    const rest = text.slice(from);
    const match = rest.match(/^(?::\d+|#L\d+(?:-L\d+)?)/);
    return match ? from + match[0].length : from;
}

function matchWholeInlineCode(value: string, candidates: readonly MatchCandidate[]): KnownDeviceFile | null {
    const trimmed = value.trim();
    if (!trimmed || trimmed !== value) return null;
    const suffixMatch = trimmed.match(/^([\s\S]+?)((?::\d+|#L\d+(?:-L\d+)?))$/);
    const base = suffixMatch && LINE_SUFFIX.test(suffixMatch[2]) ? suffixMatch[1] : trimmed;
    const normalized = normalizeMatchPath(base);
    return candidates.find(candidate => candidate.normalizedNeedle === normalized)?.file ?? null;
}

function splitTextMatches(value: string, candidates: readonly MatchCandidate[]): MdNode[] | null {
    if (!candidates.length || !value) return null;
    const normalizedText = normalizeProseForPathMatch(value);
    const matches: { start: number; end: number; file: KnownDeviceFile }[] = [];

    let cursor = 0;
    while (cursor < value.length) {
        let best: { start: number; end: number; file: KnownDeviceFile } | null = null;
        for (const candidate of candidates) {
            let searchFrom = cursor;
            while (searchFrom < value.length) {
                const foundAt = normalizedText.indexOf(candidate.normalizedNeedle, searchFrom);
                if (foundAt < 0) break;
                const pathEnd = foundAt + candidate.normalizedNeedle.length;
                const totalEnd = consumeLineSuffix(value, pathEnd);
                if (!isLeftBoundary(value, foundAt) || !isRightBoundary(value, totalEnd)) {
                    searchFrom = foundAt + 1;
                    continue;
                }
                if (
                    !best
                    || foundAt < best.start
                    || (foundAt === best.start && totalEnd > best.end)
                ) {
                    best = { start: foundAt, end: totalEnd, file: candidate.file };
                }
                break;
            }
        }
        if (!best) break;
        matches.push(best);
        cursor = best.end;
    }

    if (!matches.length) return null;
    const nodes: MdNode[] = [];
    let offset = 0;
    for (const match of matches) {
        if (match.start > offset) {
            nodes.push({ type: 'text', value: value.slice(offset, match.start) });
        }
        nodes.push({
            type: 'link',
            url: '#',
            data: {
                hProperties: makeDeviceFileProperties({
                    path: match.file.fullPath,
                    name: match.file.name,
                    deviceRef: match.file.deviceRef,
                }),
            },
            children: [{ type: 'text', value: value.slice(match.start, match.end) }],
        });
        offset = match.end;
    }
    if (offset < value.length) {
        nodes.push({ type: 'text', value: value.slice(offset) });
    }
    return nodes;
}

export function remarkDeviceFiles(options: RemarkDeviceFilesOptions) {
    const candidates = buildFallbackCandidates(options.knownDeviceFiles);
    return (tree: MdNode) => {
        const visit = (node: MdNode) => {
            if (!node.children || ['code', 'link', 'linkReference'].includes(node.type)) return;
            node.children = node.children.flatMap(child => {
                if (child.type === 'link') {
                    if (typeof child.url === 'string' && child.url.startsWith(SCHEME)) {
                        const parsed = parseDeviceFileUri(child.url, options);
                        if (parsed) {
                            child.url = '#';
                            child.data = {
                                ...child.data,
                                hProperties: {
                                    ...child.data?.hProperties,
                                    ...makeDeviceFileProperties({
                                        path: parsed.path,
                                        name: parsed.name,
                                        deviceRef: parsed.deviceRef,
                                    }),
                                },
                            };
                            return [child];
                        }
                        return child.children?.length ? child.children : [{ type: 'text', value: '' }];
                    }
                    return [child];
                }
                if (child.type === 'inlineCode' && typeof child.value === 'string') {
                    const matched = matchWholeInlineCode(child.value, candidates);
                    if (!matched) return [child];
                    return [{
                        type: 'link',
                        url: '#',
                        data: {
                            hProperties: makeDeviceFileProperties({
                                path: matched.fullPath,
                                name: matched.name,
                                deviceRef: matched.deviceRef,
                            }, true),
                        },
                        children: [child],
                    }];
                }
                if (child.type === 'text' && typeof child.value === 'string') {
                    return splitTextMatches(child.value, candidates) ?? [child];
                }
                visit(child);
                return [child];
            });
        };
        visit(tree);
    };
}
