import { describe, expect, it } from 'vitest';
import { deriveDefaultDeviceRef, extractKnownDeviceFiles, joinDevicePath } from './agent-device-files';
import type { AiAgentToolActivity } from './use-ai-agent-chat';

const scope = {
    revision: 1,
    directories: [
        {
            requestId: 'dir-a',
            deviceRef: 'dev-a',
            path: '/srv/app',
            canonicalPath: '/srv/app',
            mode: 'read_write' as const,
            state: 'approved' as const,
            createdAt: '2026-12-11T00:00:00Z',
        },
        {
            requestId: 'dir-win',
            deviceRef: 'dev-win',
            path: 'C:\\Work',
            canonicalPath: 'C:\\Work',
            mode: 'read_write' as const,
            state: 'pending' as const,
            createdAt: '2026-12-11T00:00:00Z',
        },
    ],
};

function tool(callId: string, name: string, args: unknown, output: unknown): AiAgentToolActivity {
    return {
        callId,
        name,
        status: 'completed',
        argumentsJson: JSON.stringify(args),
        output: JSON.stringify(output),
    };
}

describe('agent-device-files', () => {
    it('joins POSIX and Windows paths cleanly', () => {
        expect(joinDevicePath('/srv/app', './src/main.ts')).toBe('/srv/app/src/main.ts');
        expect(joinDevicePath('/', 'etc/hosts')).toBe('/etc/hosts');
        expect(joinDevicePath('C:\\Work', 'out\\report.csv')).toBe('C:\\Work\\out\\report.csv');
        expect(joinDevicePath('C:\\', 'boot.ini')).toBe('C:\\boot.ini');
    });

    it('derives defaultDeviceRef safely without picking an ambiguous default', () => {
        expect(deriveDefaultDeviceRef({ stableDeviceId: 'dev-1', selectedDeviceIds: ['dev-2'] })).toBe('dev-1');
        expect(deriveDefaultDeviceRef({ deviceAliases: { dev1: 'host-a' } })).toBe('host-a');
        expect(deriveDefaultDeviceRef({ deviceAliases: { dev1: 'host-a', dev2: 'host-b' } })).toBeNull();
        expect(deriveDefaultDeviceRef({ subagentDeviceRefs: ['host-b'] })).toBe('host-b');
        expect(deriveDefaultDeviceRef({ selectedDeviceIds: ['host-c'] })).toBe('host-c');
    });

    it('extracts previewable files from tools, drops deleted and unpreviewable entries, and suppresses conflicting relative paths', () => {
        const tools: AiAgentToolActivity[] = [
            tool(
                'inspect-1',
                'inspect_files',
                { directory_request_id: 'dir-a' },
                {
                    ReadContext: {
                        FileMetadataInspect: {
                            directory_entries: [
                                { exact_name: 'README.md', relative_path: 'docs/README.md', is_directory: false },
                                { exact_name: 'a.txt', relative_path: 'nested/a.txt', is_directory: false },
                                { exact_name: 'a.exe', relative_path: 'bin/a.exe', is_directory: false },
                                { exact_name: 'subdir', relative_path: 'subdir', is_directory: true },
                            ],
                        },
                    },
                },
            ),
            tool(
                'read-1',
                'read_text_file',
                { file_result_call_id: 'inspect-1', entry_name: 'README.md' },
                { ReadContext: { FileContentRead: { display_name: 'README.md', content: 'hi' } } },
            ),
            tool(
                'search-1',
                'search_text_files',
                { directory_request_id: 'dir-win' },
                {
                    ReadContext: {
                        FileContentSearch: {
                            files: [{ relative_path: 'nested\\a.txt', matches: [{ line: 4, start_line: 4, text: 'a' }] }],
                        },
                    },
                },
            ),
            tool(
                'exec-1',
                'exec_command',
                {},
                {
                    Exec: {
                        exit_code: 0,
                        duration_ms: 10,
                        streams: {
                            type: 'split',
                            stdout: '',
                            stderr: '',
                            stdout_truncated: false,
                            stderr_truncated: false,
                        },
                        file_changes: {
                            snapshot: { state: 'taken' },
                            started_at_unix_ms: 100,
                            finished_at_unix_ms: 200,
                            truncated: false,
                            recovery_id: 'b'.repeat(64),
                            roots: [
                                { root: { kind: 'grant', directory_request_id: 'dir-a' } },
                                { root: { kind: 'cwd', path: '/tmp/work' } },
                            ],
                            changes: [
                                { root: 0, path: 'docs/README.md', kind: 'deleted', size_bytes: 0, protected: false },
                                { root: 1, path: 'out/chart.png', kind: 'added', size_bytes: 120, protected: false },
                            ],
                        },
                    },
                },
            ),
            tool(
                'write-1',
                'create_text_file',
                { directory_request_id: 'dir-a', relative_path: 'reports/summary.md' },
                {
                    result: 'verified',
                    output: {
                        kind: 'text_create',
                        value: {
                            artifact: {
                                file_name: 'summary.md',
                                size_bytes: 512,
                                digest_sha256: 'a'.repeat(64),
                            },
                            recovery: {
                                recovery_id: 'c'.repeat(64),
                                created_at_unix_ms: 1,
                                expires_at_unix_ms: 2,
                                cleanup_pending: false,
                            },
                        },
                    },
                },
            ),
        ];

        const known = extractKnownDeviceFiles({
            fileScope: scope,
            tools,
            defaultDeviceRef: 'dev-a',
        });

        expect(known.map(item => [item.deviceRef, item.fullPath, item.uniqueRelativePath])).toEqual([
            ['dev-a', '/srv/app/nested/a.txt', undefined],
            ['dev-win', 'C:\\Work\\nested\\a.txt', undefined],
            ['dev-a', '/tmp/work/out/chart.png', 'out/chart.png'],
            ['dev-a', '/srv/app/reports/summary.md', 'reports/summary.md'],
        ]);
    });
});
