import { describe, expect, it } from 'vitest';
import {
    completeSnapshot, knownSectionsParam, requireCompleteSnapshot, reuseUnchangedCore, reuseUnchangedSections, sectionBaseOf,
} from './agent-snapshot-sections';

const digests = { messages: 'm1', commandTasks: 'c1', permissionRequests: 'p1', capabilityGrants: 'g1', skillProposals: 's1' };
const full = () => ({
    seq: 1, goal: { state: 'running' }, sectionDigests: { ...digests }, omittedSections: [] as string[],
    messages: [{ id: 'a' }], messagePage: { hasMore: false, limit: 100 },
    commandTasks: [{ id: 'task' }], permissionRequests: [], capabilityGrants: [], skillProposals: [],
});

describe('snapshot sections', () => {
    it('fills omitted sections from the held base and names every held section', () => {
        const base = sectionBaseOf(full())!;
        expect(knownSectionsParam(base)).toBe('messages:m1,commandTasks:c1,permissionRequests:p1,capabilityGrants:g1,skillProposals:s1');
        const { messages: _m, messagePage: _p, commandTasks: _c, ...partial } = full();
        const complete = completeSnapshot({ ...partial, seq: 2, omittedSections: ['messages', 'commandTasks'] }, base)!;
        expect(complete.seq).toBe(2);
        expect(complete.messages).toBe(base.fields.messages);
        expect(complete.messagePage).toBe(base.fields.messagePage);
        expect(complete.commandTasks).toBe(base.fields.commandTasks);
    });

    it('rejects a response that cannot be completed', () => {
        const base = sectionBaseOf(full())!;
        const { commandTasks: _c, ...withoutTasks } = full();
        // Omitted with a digest other than the one held.
        expect(completeSnapshot({ ...withoutTasks, omittedSections: ['commandTasks'],
            sectionDigests: { ...digests, commandTasks: 'c2' } }, base)).toBeNull();
        // Omitted without a held base.
        expect(completeSnapshot({ ...withoutTasks, omittedSections: ['commandTasks'] }, null)).toBeNull();
        // Left out but not listed as omitted.
        expect(completeSnapshot(withoutTasks, base)).toBeNull();
        expect(requireCompleteSnapshot(withoutTasks)).toBeNull();
        expect(requireCompleteSnapshot(full())).not.toBeNull();
        expect(completeSnapshot(null, base)).toBeNull();
    });

    it('keeps no base when a digest is missing', () => {
        const { sectionDigests: _d, ...noDigests } = full();
        expect(sectionBaseOf(noDigests)).toBeNull();
        expect(sectionBaseOf({ ...full(), sectionDigests: { messages: 'm1' } })).toBeNull();
    });

    it('keeps applied objects whose content did not change', () => {
        const applied = full();
        const base = sectionBaseOf(applied)!;
        const next = { ...full(), sectionDigests: { ...digests, commandTasks: 'c2' }, commandTasks: [{ id: 'other' }],
            goal: { state: 'running' } };
        const reused = reuseUnchangedCore(reuseUnchangedSections(next, base), applied);
        expect(reused.messages).toBe(applied.messages);
        expect(reused.commandTasks).toBe(next.commandTasks);
        expect(reused.goal).toBe(applied.goal);
        const changed = reuseUnchangedCore({ ...next, goal: { state: 'paused' } }, applied);
        expect(changed.goal).toEqual({ state: 'paused' });
    });
});
