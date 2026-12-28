export type Field = { kind: string; label: string; required: boolean; options: string[] };
export type DisplayPart = {
    segment: number;
    position: number;
    kind: string;
    text: string;
    unit: string;
    series: string[];
    rows: { label: string; values: (string | null)[] }[];
    fields: Field[];
    action: string;
    target: number;
    sampled: boolean;
    truncated: boolean;
    device: string;
    device_ref: string;
    received_at?: number | null;
};
export type DisplayDelta = { is_start: boolean; part: DisplayPart };
export type Preview = { id: string; step: number; parts: DisplayPart[] };
export type Interaction = { id: string; targets: string[]; context: string; send: (question: string) => boolean };

export function updatePreview(
    old: Preview | null,
    id: string,
    step: number,
    { is_start, part }: DisplayDelta,
): Preview | null {
    if (!is_start && (!old || old.id !== id || old.step !== step)) return old;
    const parts = is_start || part.kind === 'reset' ? [] : [...old!.parts];
    const index = parts.findIndex((p) => p.segment === part.segment && p.position === part.position);
    if (part.kind === 'remove') {
        if (index >= 0) parts.splice(index, 1);
    } else if (part.kind !== 'reset') {
        if (index < 0) parts.push(part);
        else parts[index] = part.kind === 'markdown' ? { ...part, text: parts[index].text + part.text } : part;
    }
    return { id, step, parts };
}

export function formText(part: DisplayPart, values: string[][], zh: boolean): string | null {
    const lines: string[] = [];
    for (const [i, f] of part.fields.entries()) {
        const picked = values[i] ?? [];
        const choice = f.kind === 'single' || f.kind === 'multi';
        const text = picked[0]?.trim() ?? '';
        if (!text) {
            if (f.required) return null;
            continue;
        }
        if (choice && (picked.some((v) => !f.options.includes(v)) || (f.kind === 'single' && picked.length !== 1)))
            return null;
        if (f.kind === 'number' && (text.length > 20 || !/^-?\d+(?:\.\d+)?$/.test(text))) return null;
        if (Array.from(text).length > 500 || /[\r\n]/.test(text)) return null;
        lines.push(
            JSON.stringify(f.label) +
                ' = ' +
                JSON.stringify(choice ? f.options.filter((v) => picked.includes(v)) : text),
        );
    }
    return lines.length
        ? [
              zh ? '请根据以下信息继续分析' : 'Continue the analysis using these preferences',
              JSON.stringify(part.text),
              ...lines,
          ].join('\n')
        : null;
}
