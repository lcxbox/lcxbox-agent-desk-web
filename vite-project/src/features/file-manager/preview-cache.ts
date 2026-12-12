import { useEffect, useState } from 'react';
import { onPageFrozen } from '@/lib/page-lifecycle';

interface Entry {
    blob: Blob;
    sha256: string;
}

const MAX_BYTES = 24 * 1024 * 1024;
const MAX_FILES = 8;

// A candidate is checked out until the device confirms the current bytes.
// Rejection, cancellation and invalid responses never put it back.
export class PreviewCache {
    private readonly entries = new Map<string, Entry>();

    take(key: string) {
        const entry = this.entries.get(key);
        this.entries.delete(key);
        return entry;
    }

    put(key: string, entry: Entry) {
        this.entries.delete(key);
        this.entries.set(key, entry);
        let size = 0;
        for (const item of this.entries.values()) size += item.blob.size;
        for (const [oldest, item] of this.entries) {
            if (size <= MAX_BYTES && this.entries.size <= MAX_FILES) break;
            this.entries.delete(oldest);
            size -= item.blob.size;
        }
    }

    clear() {
        this.entries.clear();
    }
}

export function usePreviewCache() {
    const [cache] = useState(() => new PreviewCache());
    useEffect(() => {
        const off = onPageFrozen(() => cache.clear());
        return () => { off(); cache.clear(); };
    }, [cache]);
    return cache;
}
