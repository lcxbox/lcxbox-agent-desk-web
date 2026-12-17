import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { readClientBuild } from './client-build';

describe('readClientBuild', () => {
    it('prefers LCXBOX_BUILD_NUMBER and LCXBOX_COMMIT_HASH outside a git checkout', () => {
        const nonGitDir = mkdtempSync(join(tmpdir(), 'lcxbox-client-build-'));
        try {
            const build = readClientBuild(nonGitDir, {
                LCXBOX_BUILD_NUMBER: '4201',
                LCXBOX_COMMIT_HASH: '0123456789abcdef0123456789abcdef01234567',
            });
            expect(build).toEqual({
                number: 4201,
                commit: '0123456789abcdef0123456789abcdef01234567',
            });
        } finally {
            rmSync(nonGitDir, { recursive: true, force: true });
        }
    });

    it('accepts zero LCXBOX_BUILD_NUMBER and falls back to 0 outside git when unset', () => {
        const nonGitDir = mkdtempSync(join(tmpdir(), 'lcxbox-client-build-'));
        try {
            expect(readClientBuild(nonGitDir, { LCXBOX_BUILD_NUMBER: '0' })).toEqual({
                number: 0,
                commit: '',
            });
            expect(readClientBuild(nonGitDir, {})).toEqual({
                number: 0,
                commit: '',
            });
        } finally {
            rmSync(nonGitDir, { recursive: true, force: true });
        }
    });

    it('rejects non-numeric or overflowing LCXBOX_BUILD_NUMBER', () => {
        expect(() => readClientBuild('.', { LCXBOX_BUILD_NUMBER: '-1' })).toThrow();
        expect(() => readClientBuild('.', { LCXBOX_BUILD_NUMBER: 'abc' })).toThrow();
        expect(() => readClientBuild('.', { LCXBOX_BUILD_NUMBER: '99999999999' })).toThrow();
    });

    it('falls back to git commit count when LCXBOX_BUILD_NUMBER is empty', () => {
        const build = readClientBuild(import.meta.dirname, { LCXBOX_BUILD_NUMBER: '' });
        expect(build.number).toBeGreaterThan(0);
    }, 15_000);
});
