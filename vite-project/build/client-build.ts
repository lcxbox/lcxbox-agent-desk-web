import { execFileSync } from 'node:child_process';

const MAX_I32 = 0x7fff_ffff;

function parseEnvBuildNumber(raw: string | undefined): number | null {
    const trimmed = raw?.trim();
    if (!trimmed) return null;
    if (!/^\d+$/.test(trimmed)) {
        throw new Error(`LCXBOX_BUILD_NUMBER must be a non-negative integer, got: ${trimmed}`);
    }
    const parsed = Number(trimmed);
    if (!Number.isSafeInteger(parsed) || parsed < 0 || parsed > MAX_I32) {
        throw new Error(`LCXBOX_BUILD_NUMBER must fit in non-negative int32, got: ${trimmed}`);
    }
    return parsed;
}

function parseEnvCommitHash(raw: string | undefined): string | null {
    const trimmed = raw?.trim();
    if (!trimmed || trimmed.toLowerCase() === 'unknown') return null;
    return /^[a-f0-9]{7,64}$/i.test(trimmed) ? trimmed.toLowerCase() : null;
}

/** Read this frontend's source revision without embedding a remote URL. */
export function readClientBuild(cwd: string, env: NodeJS.ProcessEnv = process.env) {
    const envBuildNumber = parseEnvBuildNumber(env.LCXBOX_BUILD_NUMBER);
    const envCommit = parseEnvCommitHash(env.LCXBOX_COMMIT_HASH);

    let number = envBuildNumber ?? 0;
    if (envBuildNumber === null) {
        try {
            const gitCount = Number(
                execFileSync('git', ['rev-list', '--count', 'HEAD'], { cwd, encoding: 'utf8' }).trim(),
            );
            number = Number.isSafeInteger(gitCount) && gitCount > 0 ? gitCount : 0;
        } catch {
            number = 0;
        }
    }

    let commit = envCommit ?? '';
    if (envCommit === null) {
        try {
            const gitCommit = execFileSync('git', ['rev-parse', 'HEAD'], { cwd, encoding: 'utf8' }).trim();
            commit = /^[a-f0-9]{40,64}$/.test(gitCommit) ? gitCommit : '';
        } catch {
            commit = '';
        }
    }

    return { number, commit };
}
