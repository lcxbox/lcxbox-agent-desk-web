import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { crc32, deflateRawSync, inflateRawSync } from 'node:zlib';

const RUNTIME_ROOT_FILES = ['manifest.json'];
const RUNTIME_DIRS = ['_locales', 'src', 'icons'];
const CHROME_VERSION_RE = /^(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){0,3}$/;
const DOS_FIXED_TIME = 0x0000;
const DOS_FIXED_DATE = 0x0021; // 1980-01-01
const ZIP_UTF8_FLAG = 0x0800;
const ZIP_METHOD_STORE = 0;
const ZIP_METHOD_DEFLATE = 8;

const DEFAULT_SOURCE_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

function isValidChromeVersion(version) {
    if (typeof version !== 'string' || !CHROME_VERSION_RE.test(version)) {
        return false;
    }
    return version.split('.').every((part) => Number(part) <= 65535);
}

function collectRuntimeFiles(sourceDir) {
    const entries = new Map();

    const visitFile = (relPosix, absPath) => {
        const meta = fs.lstatSync(absPath);
        if (meta.isSymbolicLink() || !meta.isFile()) {
            throw new Error(`refusing non-regular file in extension package: ${relPosix}`);
        }
        entries.set(relPosix, fs.readFileSync(absPath));
    };

    const visitDir = (relPosix, absPath) => {
        const meta = fs.lstatSync(absPath);
        if (meta.isSymbolicLink() || !meta.isDirectory()) {
            throw new Error(`refusing non-directory in extension package: ${relPosix}`);
        }
        const children = fs.readdirSync(absPath).sort();
        for (const name of children) {
            if (name.startsWith('.')) {
                throw new Error(`unexpected dotfile in extension package: ${relPosix}/${name}`);
            }
            const childRel = `${relPosix}/${name}`;
            const childAbs = path.join(absPath, name);
            const childMeta = fs.lstatSync(childAbs);
            if (childMeta.isSymbolicLink()) {
                throw new Error(`refusing symlink in extension package: ${childRel}`);
            }
            if (childMeta.isDirectory()) {
                visitDir(childRel, childAbs);
            } else if (childMeta.isFile()) {
                visitFile(childRel, childAbs);
            } else {
                throw new Error(`refusing special file in extension package: ${childRel}`);
            }
        }
    };

    for (const file of RUNTIME_ROOT_FILES) {
        const abs = path.join(sourceDir, file);
        if (!fs.existsSync(abs)) {
            throw new Error(`missing required extension file: ${file}`);
        }
        visitFile(file, abs);
    }

    for (const dir of RUNTIME_DIRS) {
        const abs = path.join(sourceDir, dir);
        if (!fs.existsSync(abs)) {
            throw new Error(`missing required extension directory: ${dir}`);
        }
        visitDir(dir, abs);
    }

    return entries;
}

function validateManifestReferences(manifest, entries) {
    if (manifest?.manifest_version !== 3) {
        throw new Error(`expected manifest_version 3, got ${manifest?.manifest_version}`);
    }
    if (!isValidChromeVersion(manifest.version)) {
        throw new Error(`invalid Chrome extension version: ${manifest.version}`);
    }

    const requiredPaths = [];
    if (typeof manifest.background?.service_worker === 'string') {
        requiredPaths.push(manifest.background.service_worker);
    } else {
        throw new Error('manifest.background.service_worker must be a string');
    }
    if (typeof manifest.action?.default_popup === 'string') {
        requiredPaths.push(manifest.action.default_popup);
    }
    if (manifest.icons && typeof manifest.icons === 'object') {
        requiredPaths.push(...Object.values(manifest.icons));
    } else {
        throw new Error('manifest.icons must be declared');
    }
    if (manifest.action?.default_icon && typeof manifest.action.default_icon === 'object') {
        requiredPaths.push(...Object.values(manifest.action.default_icon));
    } else {
        throw new Error('manifest.action.default_icon must be declared');
    }
    for (const script of manifest.content_scripts ?? []) {
        for (const js of script.js ?? []) {
            requiredPaths.push(js);
        }
        for (const css of script.css ?? []) {
            requiredPaths.push(css);
        }
    }
    if (typeof manifest.default_locale === 'string') {
        requiredPaths.push(`_locales/${manifest.default_locale}/messages.json`);
    }

    for (const relPath of requiredPaths) {
        if (typeof relPath !== 'string' || relPath.startsWith('/') || relPath.includes('\\') || relPath.includes('..')) {
            throw new Error(`invalid manifest asset path: ${String(relPath)}`);
        }
        if (!entries.has(relPath)) {
            throw new Error(`manifest references missing asset: ${relPath}`);
        }
    }
}

export function createZipBuffer(entries) {
    const sortedNames = [...entries.keys()].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
    const localChunks = [];
    const centralChunks = [];
    let offset = 0;

    for (const name of sortedNames) {
        if (name.includes('\\') || name.startsWith('/') || name.includes('..')) {
            throw new Error(`invalid zip entry name: ${name}`);
        }
        const nameBuf = Buffer.from(name, 'utf8');
        const raw = Buffer.from(entries.get(name));
        const checksum = crc32(raw) >>> 0;
        const deflated = deflateRawSync(raw, { level: 9 });
        const useDeflate = deflated.length < raw.length;
        const method = useDeflate ? ZIP_METHOD_DEFLATE : ZIP_METHOD_STORE;
        const payload = useDeflate ? deflated : raw;

        const localHeader = Buffer.alloc(30);
        localHeader.writeUInt32LE(0x04034b50, 0); // local file header signature
        localHeader.writeUInt16LE(20, 4); // version needed to extract (2.0)
        localHeader.writeUInt16LE(ZIP_UTF8_FLAG, 6);
        localHeader.writeUInt16LE(method, 8);
        localHeader.writeUInt16LE(DOS_FIXED_TIME, 10);
        localHeader.writeUInt16LE(DOS_FIXED_DATE, 12);
        localHeader.writeUInt32LE(checksum, 14);
        localHeader.writeUInt32LE(payload.length, 18);
        localHeader.writeUInt32LE(raw.length, 22);
        localHeader.writeUInt16LE(nameBuf.length, 26);
        localHeader.writeUInt16LE(0, 28); // extra field length

        localChunks.push(localHeader, nameBuf, payload);

        const centralHeader = Buffer.alloc(46);
        centralHeader.writeUInt32LE(0x02014b50, 0); // central directory file header signature
        centralHeader.writeUInt16LE(20, 4); // version made by
        centralHeader.writeUInt16LE(20, 6); // version needed to extract
        centralHeader.writeUInt16LE(ZIP_UTF8_FLAG, 8);
        centralHeader.writeUInt16LE(method, 10);
        centralHeader.writeUInt16LE(DOS_FIXED_TIME, 12);
        centralHeader.writeUInt16LE(DOS_FIXED_DATE, 14);
        centralHeader.writeUInt32LE(checksum, 16);
        centralHeader.writeUInt32LE(payload.length, 20);
        centralHeader.writeUInt32LE(raw.length, 24);
        centralHeader.writeUInt16LE(nameBuf.length, 28);
        centralHeader.writeUInt16LE(0, 30); // extra length
        centralHeader.writeUInt16LE(0, 32); // comment length
        centralHeader.writeUInt16LE(0, 34); // disk number start
        centralHeader.writeUInt16LE(0, 36); // internal file attrs
        centralHeader.writeUInt32LE(0, 38); // external file attrs
        centralHeader.writeUInt32LE(offset, 42);

        centralChunks.push(centralHeader, nameBuf);
        offset += localHeader.length + nameBuf.length + payload.length;
    }

    const centralDirSize = centralChunks.reduce((sum, chunk) => sum + chunk.length, 0);
    const eocd = Buffer.alloc(22);
    eocd.writeUInt32LE(0x06054b50, 0); // end of central directory signature
    eocd.writeUInt16LE(0, 4); // disk number
    eocd.writeUInt16LE(0, 6); // start disk
    eocd.writeUInt16LE(sortedNames.length, 8);
    eocd.writeUInt16LE(sortedNames.length, 10);
    eocd.writeUInt32LE(centralDirSize, 12);
    eocd.writeUInt32LE(offset, 16);
    eocd.writeUInt16LE(0, 20); // comment length

    return Buffer.concat([...localChunks, ...centralChunks, eocd]);
}

export function readZipEntries(zipBuffer) {
    const buf = Buffer.from(zipBuffer);
    let eocdOffset = -1;
    const minOffset = Math.max(0, buf.length - 65557);
    for (let i = buf.length - 22; i >= minOffset; i -= 1) {
        if (buf.readUInt32LE(i) === 0x06054b50) {
            eocdOffset = i;
            break;
        }
    }
    if (eocdOffset < 0) {
        throw new Error('invalid zip: EOCD signature not found');
    }

    const entryCount = buf.readUInt16LE(eocdOffset + 10);
    const centralDirOffset = buf.readUInt32LE(eocdOffset + 16);
    const entries = new Map();
    let cursor = centralDirOffset;

    for (let i = 0; i < entryCount; i += 1) {
        if (buf.readUInt32LE(cursor) !== 0x02014b50) {
            throw new Error(`invalid zip: central header mismatch at entry ${i}`);
        }
        const flags = buf.readUInt16LE(cursor + 8);
        const method = buf.readUInt16LE(cursor + 10);
        const expectedCrc = buf.readUInt32LE(cursor + 16);
        const compressedSize = buf.readUInt32LE(cursor + 20);
        const uncompressedSize = buf.readUInt32LE(cursor + 24);
        const nameLen = buf.readUInt16LE(cursor + 28);
        const extraLen = buf.readUInt16LE(cursor + 30);
        const commentLen = buf.readUInt16LE(cursor + 32);
        const localOffset = buf.readUInt32LE(cursor + 42);
        const name = buf.subarray(cursor + 46, cursor + 46 + nameLen).toString('utf8');
        cursor += 46 + nameLen + extraLen + commentLen;

        if (buf.readUInt32LE(localOffset) !== 0x04034b50) {
            throw new Error(`invalid zip: local header mismatch for ${name}`);
        }
        const localNameLen = buf.readUInt16LE(localOffset + 26);
        const localExtraLen = buf.readUInt16LE(localOffset + 28);
        const dataStart = localOffset + 30 + localNameLen + localExtraLen;
        const payload = buf.subarray(dataStart, dataStart + compressedSize);
        let data;
        if (method === ZIP_METHOD_STORE) {
            data = Buffer.from(payload);
        } else if (method === ZIP_METHOD_DEFLATE) {
            data = inflateRawSync(payload);
        } else {
            throw new Error(`unsupported zip compression method ${method} for ${name}`);
        }
        if (data.length !== uncompressedSize) {
            throw new Error(`zip size mismatch for ${name}`);
        }
        if ((crc32(data) >>> 0) !== expectedCrc) {
            throw new Error(`zip CRC32 mismatch for ${name}`);
        }
        entries.set(name, { data, flags, method });
    }

    return entries;
}

export function stageExtension({
    sourceDir = DEFAULT_SOURCE_DIR,
    outDir,
    zipPath,
    stripKey = false,
} = {}) {
    if (!outDir && !zipPath) {
        throw new Error('at least one of --out or --zip is required');
    }

    const entries = collectRuntimeFiles(sourceDir);
    const manifest = JSON.parse(entries.get('manifest.json').toString('utf8'));
    validateManifestReferences(manifest, entries);

    if (stripKey) {
        const nextManifest = { ...manifest };
        delete nextManifest.key;
        entries.set('manifest.json', Buffer.from(`${JSON.stringify(nextManifest, null, 4)}\n`, 'utf8'));
    }

    if (outDir) {
        const resolvedOut = path.resolve(outDir);
        fs.rmSync(resolvedOut, { recursive: true, force: true });
        fs.mkdirSync(resolvedOut, { recursive: true });
        const sortedNames = [...entries.keys()].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
        for (const relPosix of sortedNames) {
            const target = path.join(resolvedOut, ...relPosix.split('/'));
            fs.mkdirSync(path.dirname(target), { recursive: true });
            fs.writeFileSync(target, entries.get(relPosix));
        }
    }

    if (zipPath) {
        const resolvedZip = path.resolve(zipPath);
        fs.mkdirSync(path.dirname(resolvedZip), { recursive: true });
        fs.writeFileSync(resolvedZip, createZipBuffer(entries));
    }

    return {
        fileCount: entries.size,
        files: [...entries.keys()].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0)),
    };
}

function parseArgs(argv) {
    const options = {
        sourceDir: DEFAULT_SOURCE_DIR,
        outDir: undefined,
        zipPath: undefined,
        stripKey: false,
    };

    for (let i = 0; i < argv.length; i += 1) {
        const arg = argv[i];
        if (arg === '--out') {
            options.outDir = argv[++i];
            if (!options.outDir) throw new Error('missing value for --out');
        } else if (arg === '--zip') {
            options.zipPath = argv[++i];
            if (!options.zipPath) throw new Error('missing value for --zip');
        } else if (arg === '--source') {
            options.sourceDir = path.resolve(argv[++i] ?? '');
        } else if (arg === '--strip-key') {
            options.stripKey = true;
        } else {
            throw new Error(`unknown argument: ${arg}`);
        }
    }
    return options;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
    const options = parseArgs(process.argv.slice(2));
    const result = stageExtension(options);
    console.log(`Staged ${result.fileCount} extension files.`);
}
