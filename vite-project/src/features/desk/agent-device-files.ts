import type { AgentFileScopeView } from './agent-file-scope';
import {
    fileBasename,
    normalizeMatchPath,
    type KnownDeviceFile,
} from '@/components/markdown-device-file-links';
import { previewFormat } from '@/features/file-manager/preview-format';
import { parseCommandRestoreReceipt, type FileChanges } from './agent-command-changes';
import { parseCommandReceipt } from './agent-command-result';
import { parseFileReceipt } from './agent-file-result';
import type { AiAgentToolActivity } from './use-ai-agent-chat';

type DirRecord = {
    requestId: string;
    deviceRef: string;
    canonicalPath: string;
};

type CallRecord = {
    deviceRef: string;
    rootPath: string;
    relativePath?: string;
    fullPath?: string;
    entriesByName?: Map<string, string>;
};

function isRecord(value: unknown): value is Record<string, unknown> {
    return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function parseJson(raw: string | null | undefined): Record<string, unknown> | null {
    if (!raw) return null;
    try {
        const value: unknown = JSON.parse(raw);
        return isRecord(value) ? value : null;
    } catch {
        return null;
    }
}

export function joinDevicePath(rootCanonicalPath: string, relativePath: string): string {
    const cleanRel = relativePath.replace(/^[./\\]+/, '').replaceAll('\\', '/');
    if (!cleanRel) return rootCanonicalPath;
    const usesBackslash = rootCanonicalPath.includes('\\') && !rootCanonicalPath.includes('/');
    const sep = usesBackslash ? '\\' : '/';
    const formattedRel = usesBackslash ? cleanRel.replaceAll('/', '\\') : cleanRel;
    if (rootCanonicalPath === '/' || /^[A-Za-z]:[\\/]?$/.test(rootCanonicalPath)) {
        const base = rootCanonicalPath.endsWith('/') || rootCanonicalPath.endsWith('\\')
            ? rootCanonicalPath
            : `${rootCanonicalPath}${sep}`;
        return `${base}${formattedRel}`;
    }
    const base = rootCanonicalPath.replace(/[\\/]+$/, '');
    return `${base}${sep}${formattedRel}`;
}

function joinRelative(base: string | undefined, child: string): string {
    const left = base?.replace(/^[./\\]+|[\\/]+$/g, '').replaceAll('\\', '/') ?? '';
    const right = child.replace(/^[./\\]+/, '').replaceAll('\\', '/');
    return left && right ? `${left}/${right}` : right || left;
}

export function deriveDefaultDeviceRef({
    stableDeviceId,
    deviceAliases,
    subagentDeviceRefs,
    selectedDeviceIds,
}: {
    stableDeviceId?: string | null;
    deviceAliases?: Readonly<Record<string, string>> | null;
    subagentDeviceRefs?: readonly string[] | null;
    selectedDeviceIds?: readonly string[] | null;
}): string | null {
    if (stableDeviceId) return stableDeviceId;
    const aliasValues = new Set(Object.values(deviceAliases ?? {}).filter(Boolean));
    if (aliasValues.size === 1) return [...aliasValues][0];
    if (aliasValues.size > 1) return null;
    const subagentRefs = new Set((subagentDeviceRefs ?? []).filter(Boolean));
    if (subagentRefs.size === 1) return [...subagentRefs][0];
    if (subagentRefs.size > 1) return null;
    const selectedRefs = new Set((selectedDeviceIds ?? []).filter(Boolean));
    if (selectedRefs.size === 1) return [...selectedRefs][0];
    return null;
}

function buildDirectoryIndex(fileScope?: AgentFileScopeView | null) {
    const byId = new Map<string, DirRecord>();
    const approved: DirRecord[] = [];
    for (const dir of fileScope?.directories ?? []) {
        if (!dir.canonicalPath || !dir.deviceRef) continue;
        const item = { requestId: dir.requestId, deviceRef: dir.deviceRef, canonicalPath: dir.canonicalPath };
        byId.set(dir.requestId, item);
        if (dir.state === 'approved') approved.push(item);
    }
    return {
        byId,
        uniqueApproved: approved.length === 1 ? approved[0] : null,
    };
}

function directoryIdFromArgs(args: Record<string, unknown> | null): string | null {
    if (!args) return null;
    if (typeof args.directory_request_id === 'string' && args.directory_request_id) {
        return args.directory_request_id;
    }
    if (isRecord(args.output) && typeof args.output.directory_request_id === 'string' && args.output.directory_request_id) {
        return args.output.directory_request_id;
    }
    return null;
}

export function extractKnownDeviceFiles({
    fileScope,
    tools,
    defaultDeviceRef,
}: {
    fileScope?: AgentFileScopeView | null;
    tools: readonly AiAgentToolActivity[];
    defaultDeviceRef?: string | null;
}): KnownDeviceFile[] {
    const { byId, uniqueApproved } = buildDirectoryIndex(fileScope);
    const callIndex = new Map<string, CallRecord>();
    const known = new Map<string, KnownDeviceFile>();

    const recordKey = (deviceRef: string, fullPath: string) =>
        `${deviceRef}\0${normalizeMatchPath(fullPath)}`;

    const upsert = (deviceRef: string, fullPath: string, relativePath?: string) => {
        known.set(recordKey(deviceRef, fullPath), {
            fullPath,
            relativePath: relativePath?.replaceAll('\\', '/'),
            name: fileBasename(fullPath),
            format: previewFormat(fileBasename(fullPath))!,
            deviceRef,
        });
    };

    const remove = (deviceRef: string, fullPath: string) => {
        known.delete(recordKey(deviceRef, fullPath));
    };

    const upsertIfPreviewable = (deviceRef: string, fullPath: string, relativePath?: string) => {
        const name = fileBasename(fullPath);
        if (!name || !previewFormat(name)) return;
        upsert(deviceRef, fullPath, relativePath);
    };

    const applyFileChanges = (changes: FileChanges) => {
        for (const change of changes.changes) {
            const root = changes.roots[change.root];
            if (!root) continue;
            let deviceRef: string | null = null;
            let rootPath: string | null = null;
            if (root.kind === 'grant') {
                const dir = byId.get(root.label);
                if (!dir) continue;
                deviceRef = dir.deviceRef;
                rootPath = dir.canonicalPath;
            } else if (root.kind === 'cwd') {
                if (!defaultDeviceRef) continue;
                deviceRef = defaultDeviceRef;
                rootPath = root.label;
            }
            if (!deviceRef || !rootPath) continue;
            const fullPath = joinDevicePath(rootPath, change.path);
            if (change.kind === 'deleted') {
                remove(deviceRef, fullPath);
            } else {
                upsertIfPreviewable(deviceRef, fullPath, change.path);
            }
        }
    };

    for (const tool of tools) {
        if (!tool.output) continue;
        const args = parseJson(tool.argumentsJson);
        const dirId = directoryIdFromArgs(args);
        const explicitDir = dirId ? byId.get(dirId) ?? null : null;
        const callSourceId = args && typeof args.file_result_call_id === 'string'
            ? args.file_result_call_id
            : null;
        const sourceCall = callSourceId ? callIndex.get(callSourceId) ?? null : null;
        const output = parseJson(tool.output);

        if (tool.name === 'inspect_files') {
            const dir = explicitDir ?? uniqueApproved;
            const inspect = output && isRecord(output.ReadContext) ? output.ReadContext.FileMetadataInspect : null;
            if (!dir || !isRecord(inspect) || !Array.isArray(inspect.directory_entries)) continue;
            const baseRel = args && typeof args.relative_path === 'string' ? args.relative_path : undefined;
            const entriesByName = new Map<string, string>();
            for (const entry of inspect.directory_entries) {
                if (!isRecord(entry) || entry.is_directory === true) continue;
                const entryRel = typeof entry.relative_path === 'string' && entry.relative_path
                    ? entry.relative_path
                    : typeof entry.exact_name === 'string' && entry.exact_name
                        ? joinRelative(baseRel, entry.exact_name)
                        : null;
                if (!entryRel) continue;
                const fullPath = joinDevicePath(dir.canonicalPath, entryRel);
                const exactName = typeof entry.exact_name === 'string' && entry.exact_name
                    ? entry.exact_name
                    : fileBasename(entryRel);
                if (exactName) entriesByName.set(exactName, entryRel);
                upsertIfPreviewable(dir.deviceRef, fullPath, entryRel);
            }
            callIndex.set(tool.callId, {
                deviceRef: dir.deviceRef,
                rootPath: dir.canonicalPath,
                entriesByName,
            });
            continue;
        }

        if (tool.name === 'search_text_files') {
            const dir = explicitDir ?? uniqueApproved;
            const search = output && isRecord(output.ReadContext) ? output.ReadContext.FileContentSearch : null;
            if (!dir || !isRecord(search) || !Array.isArray(search.matches)) continue;
            for (const match of search.matches) {
                if (!isRecord(match) || typeof match.relative_path !== 'string' || !match.relative_path) continue;
                upsertIfPreviewable(dir.deviceRef, joinDevicePath(dir.canonicalPath, match.relative_path), match.relative_path);
            }
            continue;
        }

        if (tool.name === 'read_text_file') {
            const read = output && isRecord(output.ReadContext) ? output.ReadContext.FileContentRead : null;
            if (!isRecord(read)) continue;
            const dir = explicitDir ?? (sourceCall ? { deviceRef: sourceCall.deviceRef, canonicalPath: sourceCall.rootPath } : uniqueApproved);
            if (!dir) continue;
            const entryName = args && typeof args.entry_name === 'string' ? args.entry_name : null;
            const rel = (args && typeof args.relative_path === 'string' && args.relative_path)
                || (entryName && sourceCall?.entriesByName?.get(entryName))
                || sourceCall?.relativePath
                || (typeof read.display_name === 'string' && read.display_name ? read.display_name : null);
            const fullPath = rel
                ? joinDevicePath(dir.canonicalPath, rel)
                : sourceCall?.fullPath ?? null;
            if (!fullPath) continue;
            upsertIfPreviewable(dir.deviceRef, fullPath, rel ?? undefined);
            callIndex.set(tool.callId, {
                deviceRef: dir.deviceRef,
                rootPath: dir.canonicalPath,
                relativePath: rel ?? undefined,
                fullPath,
            });
            continue;
        }

        if (tool.name === 'exec_command') {
            const command = parseCommandReceipt(tool.output);
            if (command?.fileChanges) applyFileChanges(command.fileChanges);
            continue;
        }

        if (tool.name === 'restore_changes') {
            const restored = parseCommandRestoreReceipt(tool.output);
            if (restored?.changes) applyFileChanges(restored.changes);
            continue;
        }

        const fileReceipt = parseFileReceipt(tool.output);
        if (fileReceipt) {
            const dir = explicitDir ?? (sourceCall ? { deviceRef: sourceCall.deviceRef, canonicalPath: sourceCall.rootPath } : uniqueApproved);
            if (!dir) continue;
            const entryName = args && typeof args.entry_name === 'string' ? args.entry_name : null;
            const argRelative = (args && typeof args.relative_path === 'string' && args.relative_path)
                || (args && typeof args.file_name === 'string' && args.file_name)
                || (args && isRecord(args.output) && typeof args.output.native_file_name === 'string' && args.output.native_file_name)
                || (entryName && sourceCall?.entriesByName?.get(entryName))
                || sourceCall?.relativePath
                || fileReceipt.fileName
                || null;
            const fullPath = argRelative
                ? joinDevicePath(dir.canonicalPath, argRelative)
                : sourceCall?.fullPath ?? null;
            if (!fullPath) continue;
            if (fileReceipt.operation === 'delete' && fileReceipt.verified) {
                remove(dir.deviceRef, fullPath);
            } else {
                upsertIfPreviewable(dir.deviceRef, fullPath, argRelative ?? undefined);
                callIndex.set(tool.callId, {
                    deviceRef: dir.deviceRef,
                    rootPath: dir.canonicalPath,
                    relativePath: argRelative ?? undefined,
                    fullPath,
                });
            }
        }
    }

    const items = [...known.values()];
    const relTargets = new Map<string, Set<string>>();
    for (const item of items) {
        if (!item.relativePath || !item.relativePath.includes('/')) continue;
        const normRel = normalizeMatchPath(item.relativePath);
        const set = relTargets.get(normRel) ?? new Set<string>();
        set.add(recordKey(item.deviceRef, item.fullPath));
        relTargets.set(normRel, set);
    }
    return items.map(item => {
        const normRel = item.relativePath ? normalizeMatchPath(item.relativePath) : '';
        const isUnique = Boolean(item.relativePath && item.relativePath.includes('/') && relTargets.get(normRel)?.size === 1);
        return isUnique ? { ...item, uniqueRelativePath: item.relativePath } : item;
    });
}
