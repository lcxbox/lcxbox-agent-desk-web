import { describe, expect, it } from 'vitest';
import { uiTree } from './agent-ui-tree';

describe('UI observation hierarchy', () => {
    it('retains order across non-contiguous siblings and does not infer links from labels', () => {
        const { roots } = uiTree({ nodes: [
            { name: 'a' }, { name: 'b' },
            { parent_index: 0, name: 'same' }, { parent_index: 1, name: 'same' },
            { parent_index: 0, name: 'other', focused: true },
            { parent_index: 99, ancestor_path: ['a'] }, { parent_index: 6 }, { parent_index: -1 },
        ] });
        expect(roots.map(item => item.index)).toEqual([0, 1, 5, 6, 7]);
        expect(roots[0].children.map(item => item.index)).toEqual([2, 4]);
        expect(roots[1].children.map(item => item.index)).toEqual([3]);
        expect(roots.filter(item => item.hasFocus).map(item => item.index)).toEqual([0]);
    });

    it('keeps an unmatched focus in its real branch without moving ordinary matches', () => {
        const { roots, count } = uiTree({ nodes: [{}, {}, { parent_index: 1 }],
            focus_node: { focused: true },
            context_ancestors: [{ role: 'AXPopover' }, { role: 'AXList' }],
            context_edges: [
                { child: { ancestor: 0 }, parent: { node: 1 } },
                { child: { ancestor: 1 }, parent: { ancestor: 0 } },
                { child: 'focus', parent: { ancestor: 1 } },
                { child: { node: 2 }, parent: { ancestor: 1 } },
            ],
        });
        expect(count).toBe(3);
        expect(roots.map(item => item.index)).toEqual([0, 1]);
        expect(roots[1].children[0].children[0].children.map(item => item.kind)).toEqual(['focus', 'match']);
        expect(roots[1].hasFocus).toBe(true);
    });

    it('supports a focused container and breaks malformed cycles', () => {
        const { roots } = uiTree({ nodes: [{}, {}, {}], focus_node: { focused: true }, context_edges: [
            { child: { node: 0 }, parent: 'focus' },
            { child: { node: 1 }, parent: { node: 2 } },
            { child: { node: 2 }, parent: { node: 1 } },
        ] });
        expect(roots[0].kind).toBe('focus');
        expect(roots[0].children.map(item => item.index)).toEqual([0]);
        expect(roots[1].children).toHaveLength(1);
        expect(roots[1].children[0].children).toHaveLength(0);
    });
});
