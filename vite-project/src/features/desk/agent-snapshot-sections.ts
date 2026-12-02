import type { AiAgentSessionSnapshotDto } from '@/services/types';

/**
 * Snapshot sections the server can leave out when the caller already holds
 * them (`known_sections`), and the JSON fields each one covers.
 */
export const SNAPSHOT_SECTIONS = {
    messages: ['messages', 'messagePage'],
    commandTasks: ['commandTasks'],
    permissionRequests: ['permissionRequests'],
    capabilityGrants: ['capabilityGrants'],
    skillProposals: ['skillProposals'],
} as const;

type SectionName = keyof typeof SNAPSHOT_SECTIONS;
type SectionField = (typeof SNAPSHOT_SECTIONS)[SectionName][number];
const SECTION_NAMES = Object.keys(SNAPSHOT_SECTIONS) as SectionName[];
const SECTION_FIELDS = new Set<string>(Object.values(SNAPSHOT_SECTIONS).flat());

/** A snapshot that carries every section. */
export type CompleteSnapshot<T> = T & Required<Pick<T, Extract<keyof T, SectionField>>>;
export type CompleteAiAgentSessionSnapshot = CompleteSnapshot<AiAgentSessionSnapshotDto>;

/** The sections of the last applied snapshot: their digests and raw values. */
export type SnapshotSectionBase = {
    digests: Record<string, string>;
    fields: Record<string, unknown>;
};

type WireSnapshot = Record<string, unknown> & {
    sectionDigests?: Record<string, string>;
    omittedSections?: string[];
};

export function knownSectionsParam(base: SnapshotSectionBase): string {
    return SECTION_NAMES
        .filter(name => typeof base.digests[name] === 'string')
        .map(name => `${name}:${base.digests[name]}`)
        .join(',');
}

/**
 * The complete snapshot of a response: omitted sections come from `base`,
 * the sections held when the request was sent. Null when the response is
 * not a complete snapshot after that, so the caller treats it as a failed
 * read.
 */
export function completeSnapshot(data: unknown, base: SnapshotSectionBase | null): WireSnapshot | null {
    if (!data || typeof data !== 'object' || Array.isArray(data)) return null;
    const wire = data as WireSnapshot;
    const omitted = new Set(Array.isArray(wire.omittedSections) ? wire.omittedSections : []);
    const complete: WireSnapshot = { ...wire };
    for (const name of SECTION_NAMES) {
        const fields = SNAPSHOT_SECTIONS[name];
        if (omitted.has(name)) {
            if (!base || base.digests[name] !== wire.sectionDigests?.[name]) return null;
            for (const field of fields) {
                if (!(field in base.fields)) return null;
                complete[field] = base.fields[field];
            }
        } else if (fields.some(field => !(field in wire))) {
            return null;
        }
    }
    return complete;
}

/**
 * The snapshot of a read sent without `known_sections`, which must carry
 * every section; null otherwise.
 */
export function requireCompleteSnapshot<T extends object>(data: T | null | undefined): CompleteSnapshot<T> | null {
    return completeSnapshot(data, null) ? data as CompleteSnapshot<T> : null;
}

/** The section base to keep after applying a complete snapshot. */
export function sectionBaseOf(snapshot: WireSnapshot): SnapshotSectionBase | null {
    const digests = snapshot.sectionDigests;
    if (!digests || SECTION_NAMES.some(name => typeof digests[name] !== 'string')) return null;
    const fields: Record<string, unknown> = {};
    for (const name of SECTION_NAMES) {
        for (const field of SNAPSHOT_SECTIONS[name]) fields[field] = snapshot[field];
    }
    return { digests: { ...digests }, fields };
}

/**
 * Keep the values the caller already applied for every section whose digest
 * did not change, so unchanged content keeps its object identity.
 */
export function reuseUnchangedSections(snapshot: WireSnapshot, current: SnapshotSectionBase | null): WireSnapshot {
    if (!current || !snapshot.sectionDigests) return snapshot;
    const reused: WireSnapshot = { ...snapshot };
    for (const name of SECTION_NAMES) {
        if (current.digests[name] !== snapshot.sectionDigests[name]) continue;
        for (const field of SNAPSHOT_SECTIONS[name]) {
            if (field in current.fields) reused[field] = current.fields[field];
        }
    }
    return reused;
}

/**
 * Keep the previously applied object for every other field whose value did
 * not change. These fields are small and sent on every read.
 */
export function reuseUnchangedCore(snapshot: WireSnapshot, previous: WireSnapshot | null): WireSnapshot {
    if (!previous) return snapshot;
    const reused: WireSnapshot = { ...snapshot };
    for (const [field, value] of Object.entries(snapshot)) {
        if (!SECTION_FIELDS.has(field) && value !== null && typeof value === 'object') {
            reused[field] = sameOrNext(previous[field], value);
        }
    }
    return reused;
}

/** `next`, or `previous` when both hold the same JSON value. */
export function sameOrNext<T>(previous: T, next: T): T {
    if (previous === next) return previous;
    return JSON.stringify(previous) === JSON.stringify(next) ? previous : next;
}
