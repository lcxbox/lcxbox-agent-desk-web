import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { readZipEntries } from '../scripts/stage-extension.mjs';

const EXTENSION_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const STAGE_SCRIPT = path.join(EXTENSION_ROOT, 'scripts', 'stage-extension.mjs');
const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

function readPngHeader(filePath) {
    const buf = fs.readFileSync(filePath);
    assert.ok(buf.length >= 26, `PNG file too short: ${filePath}`);
    assert.deepEqual(buf.subarray(0, 8), PNG_SIGNATURE, `invalid PNG signature: ${filePath}`);
    assert.equal(buf.subarray(12, 16).toString('ascii'), 'IHDR', `missing IHDR chunk: ${filePath}`);
    return {
        width: buf.readUInt32BE(16),
        height: buf.readUInt32BE(20),
        bitDepth: buf.readUInt8(24),
        colorType: buf.readUInt8(25),
    };
}

function listFilesRelative(rootDir) {
    const results = [];
    const walk = (dir) => {
        for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
            const full = path.join(dir, entry.name);
            if (entry.isDirectory()) {
                walk(full);
            } else {
                results.push(path.relative(rootDir, full).split(path.sep).join('/'));
            }
        }
    };
    walk(rootDir);
    return results.sort();
}

test('manifest declares expected icons and PNG headers match specifications', () => {
    const manifest = JSON.parse(fs.readFileSync(path.join(EXTENSION_ROOT, 'manifest.json'), 'utf8'));
    assert.equal(manifest.manifest_version, 3);
    assert.ok(typeof manifest.key === 'string' && manifest.key.length > 0);

    for (const size of ['16', '32', '48', '128']) {
        const iconRel = manifest.icons[size];
        assert.ok(iconRel, `missing manifest.icons["${size}"]`);
        const header = readPngHeader(path.join(EXTENSION_ROOT, iconRel));
        assert.equal(header.width, Number(size));
        assert.equal(header.height, Number(size));
        assert.equal(header.colorType, 6); // RGBA
    }

    for (const size of ['16', '32', '48']) {
        assert.equal(manifest.action.default_icon[size], manifest.icons[size]);
    }

    const promoPath = path.join(EXTENSION_ROOT, 'store-assets', 'promo-small-440x280.png');
    const promo = readPngHeader(promoPath);
    assert.equal(promo.width, 440);
    assert.equal(promo.height, 280);
    assert.equal(promo.colorType, 2); // 24-bit RGB without alpha channel
});

test('stage-extension writes allowlisted directory and matching POSIX zip archive', () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lcxbox-ext-stage-'));
    try {
        const outDir = path.join(tmp, 'dist');
        const zipPath = path.join(tmp, 'lcxbox-browser-extension.zip');
        execFileSync(process.execPath, [STAGE_SCRIPT, '--out', outDir, '--zip', zipPath], {
            stdio: 'pipe',
        });

        const dirFiles = listFilesRelative(outDir);
        assert.ok(dirFiles.includes('manifest.json'));
        assert.ok(dirFiles.includes('icons/icon-16.png'));
        assert.ok(dirFiles.includes('icons/icon-128.png'));
        assert.ok(dirFiles.includes('_locales/en/messages.json'));
        assert.ok(dirFiles.includes('_locales/zh_CN/messages.json'));
        assert.ok(dirFiles.includes('src/service-worker.js'));

        for (const forbidden of ['tests', 'store-assets', 'scripts', 'package.json', 'README.md']) {
            assert.ok(
                !dirFiles.some((file) => file === forbidden || file.startsWith(`${forbidden}/`)),
                `unexpected dev asset staged: ${forbidden}`,
            );
        }

        const zipEntries = readZipEntries(fs.readFileSync(zipPath));
        const zipNames = [...zipEntries.keys()].sort();
        assert.deepEqual(zipNames, dirFiles);
        for (const name of zipNames) {
            assert.ok(!name.includes('\\'), `zip entry must use POSIX separator: ${name}`);
            const entry = zipEntries.get(name);
            assert.equal(entry.flags & 0x0800, 0x0800, `missing UTF-8 flag for ${name}`);
            assert.deepEqual(entry.data, fs.readFileSync(path.join(outDir, ...name.split('/'))));
        }

        const stagedManifest = JSON.parse(fs.readFileSync(path.join(outDir, 'manifest.json'), 'utf8'));
        const sourceManifest = JSON.parse(fs.readFileSync(path.join(EXTENSION_ROOT, 'manifest.json'), 'utf8'));
        assert.equal(stagedManifest.key, sourceManifest.key);
    } finally {
        fs.rmSync(tmp, { recursive: true, force: true });
    }
});

test('stage-extension --strip-key removes key from output only', () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lcxbox-ext-cws-'));
    try {
        const zipPath = path.join(tmp, 'cws.zip');
        execFileSync(process.execPath, [STAGE_SCRIPT, '--zip', zipPath, '--strip-key'], {
            stdio: 'pipe',
        });

        const zipEntries = readZipEntries(fs.readFileSync(zipPath));
        const stagedManifest = JSON.parse(zipEntries.get('manifest.json').data.toString('utf8'));
        const sourceManifest = JSON.parse(fs.readFileSync(path.join(EXTENSION_ROOT, 'manifest.json'), 'utf8'));

        assert.equal('key' in stagedManifest, false);
        assert.equal(stagedManifest.version, sourceManifest.version);
        assert.deepEqual(stagedManifest.icons, sourceManifest.icons);
        assert.deepEqual(stagedManifest.permissions, sourceManifest.permissions);
        assert.ok(sourceManifest.key, 'source manifest.json must keep its pinned key');
    } finally {
        fs.rmSync(tmp, { recursive: true, force: true });
    }
});
