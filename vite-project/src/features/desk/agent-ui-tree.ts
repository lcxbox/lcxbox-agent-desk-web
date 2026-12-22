export type UiRecord = Record<string, unknown>;

export function record(value: unknown): UiRecord {
    return value !== null && typeof value === 'object' && !Array.isArray(value)
        ? value as UiRecord : {};
}

export type UiBranch = {
    node: UiRecord;
    index: number;
    kind: 'match' | 'focus' | 'scope';
    hasFocus: boolean;
    children: UiBranch[];
};

function records(value: unknown) {
    return Array.isArray(value) ? value.map(record) : [];
}

/** Only indices in this observation establish hierarchy. Ancestor labels are display text. */
export function uiTree(ui: UiRecord) {
    const nodes = records(ui.nodes);
    const ancestors = records(ui.context_ancestors);
    const focus = record(ui.focus_node);
    const branches: UiBranch[] = [];
    const parents: (UiBranch | undefined)[] = [];
    function append(node: UiRecord, kind: UiBranch['kind']) {
        const index = branches.length;
        branches.push({ node, index, kind, hasFocus: kind !== 'scope' && node.focused === true, children: [] });
        const parent = node.parent_index;
        if (kind === 'match' && typeof parent === 'number' && parent >= 0 && parent < index) {
            parents[index] = branches[parent];
        }
    }
    nodes.forEach(node => append(node, 'match'));
    ancestors.forEach(node => append(node, 'scope'));
    const extra = focus.focused === true ? branches.length : undefined;
    if (extra !== undefined) append(focus, 'focus');
    function resolve(value: unknown): UiBranch | undefined {
        if (value === 'focus') return extra === undefined ? undefined : branches[extra];
        const { node, ancestor } = record(value);
        if (typeof node === 'number' && node >= 0 && node < nodes.length) return branches[node];
        if (typeof ancestor === 'number' && ancestor >= 0 && ancestor < ancestors.length) {
            return branches[nodes.length + ancestor];
        }
    }
    for (const edge of records(ui.context_edges)) {
        const child = resolve(edge.child);
        const parent = resolve(edge.parent);
        if (child && parent && parent !== child) parents[child.index] = parent;
    }

    // Attach each branch once, in first-result order. Skip unreferenced ranges.
    const roots: UiBranch[] = [];
    const attached = new Set<UiBranch>();
    const order: UiBranch[] = [];
    function attach(start: UiBranch) {
        const chain: UiBranch[] = [];
        let item: UiBranch | undefined = start;
        while (item && !attached.has(item)) {
            attached.add(item);
            chain.push(item);
            item = parents[item.index];
        }
        if (item && chain.includes(item)) item = undefined;
        while (chain.length > 0) {
            const next = chain.pop()!;
            const siblings = item?.children ?? roots;
            if (next.kind === 'focus') siblings.unshift(next);
            else siblings.push(next);
            order.push(next);
            item = next;
        }
    }
    for (let i = 0; i < nodes.length; i++) attach(branches[i]);
    if (extra !== undefined) attach(branches[extra]);
    for (const item of order.reverse()) {
        item.hasFocus ||= item.children.some(child => child.hasFocus);
    }
    return { roots, count: nodes.length };
}
