// Owner secrets in typed text.
//
// An inserted secret is written into the draft as `<secret:inK>`, where K is a
// local key whose value lives only in page memory (never in browser storage).
// Sending renumbers the keys in order of appearance to the wire markers
// `<secret:in1>`, `<secret:in2>`... and lists their values in `secret_inputs`.
// The host replaces every marker with a stored `<secret:REF>` placeholder.

/** Most secrets one owner input may carry. */
export const MAX_SECRETS_PER_INPUT = 16;
/** Longest secret value in UTF-8 bytes. */
export const MAX_SECRET_VALUE_BYTES = 4096;

/** A local or wire input marker: one or two digits without a leading zero. */
const INPUT_MARKER = /<secret:in([1-9][0-9]?)>/g;
/** A stored placeholder (`<secret:REF>`) or an input marker. */
const DISPLAYED_SECRET = /<secret:([a-z2-7]{16}|in[1-9][0-9]?)>/g;

export type SecretValues = ReadonlyMap<number, string>;
export type SecretTextPart = string | { secret: string; text: string };

export function secretMarker(key: number): string {
    return `<secret:in${key}>`;
}

/** Whether `value` can be sent as an inserted secret. */
export function validSecretValue(value: string): boolean {
    return value.length > 0 && !value.includes('\0')
        && new TextEncoder().encode(value).length <= MAX_SECRET_VALUE_BYTES;
}

/** The local keys of the markers in `texts` that have a value. */
export function secretKeysIn(texts: readonly string[], values: SecretValues): Set<number> {
    const keys = new Set<number>();
    for (const text of texts) {
        for (const match of text.matchAll(INPUT_MARKER)) {
            const key = Number(match[1]);
            if (values.has(key)) keys.add(key);
        }
    }
    return keys;
}

/** The smallest key no marker in `texts` uses. */
export function nextSecretKey(texts: readonly string[], values: SecretValues): number {
    const used = new Set(values.keys());
    for (const text of texts) for (const match of text.matchAll(INPUT_MARKER)) used.add(Number(match[1]));
    let key = 1;
    while (used.has(key)) key += 1;
    return key;
}

/** Remove markers without a value, for example after a page reload lost them. */
export function stripUnknownSecretMarkers(text: string, values: SecretValues): string {
    return text.replace(INPUT_MARKER, (marker, key: string) => values.has(Number(key)) ? marker : '');
}

/** Keep only the values that `texts` still reference. */
export function referencedSecretValues(texts: readonly string[], values: SecretValues): Map<number, string> {
    const keys = secretKeysIn(texts, values);
    return new Map([...values].filter(([key]) => keys.has(key)));
}

/**
 * Convert drafts that share one numbering into the wire form: markers in order
 * of first appearance become `<secret:in1>`..., and their values form
 * `secretInputs`. Markers without a value are dropped so typed marker text can
 * never be bound to another inserted value.
 */
export function serializeSecretTexts(texts: readonly string[], values: SecretValues): { texts: string[]; secretInputs: string[] } {
    const order = new Map<number, number>();
    const secretInputs: string[] = [];
    const converted = texts.map(text => text.replace(INPUT_MARKER, (_marker, key: string) => {
        const local = Number(key);
        const value = values.get(local);
        if (value === undefined) return '';
        let wire = order.get(local);
        if (wire === undefined) {
            secretInputs.push(value);
            wire = secretInputs.length;
            order.set(local, wire);
        }
        return secretMarker(wire);
    }));
    return { texts: converted, secretInputs };
}

/** Split text into plain runs and secret placeholders or markers. */
export function splitSecretText(text: string): SecretTextPart[] {
    if (!text.includes('<secret:')) return [text];
    const parts: SecretTextPart[] = [];
    let offset = 0;
    for (const match of text.matchAll(DISPLAYED_SECRET)) {
        if (match.index > offset) parts.push(text.slice(offset, match.index));
        parts.push({ secret: match[1], text: match[0] });
        offset = match.index + match[0].length;
    }
    if (offset < text.length) parts.push(text.slice(offset));
    return parts;
}

// Inserted values survive a remount of the page (the device target is looked
// up again after a reconnect), but only in memory: a reload loses them.
const memory = new Map<string, Map<number, string>>();

export function rememberedSecretValues(scope: string): Map<number, string> {
    return new Map(memory.get(scope) ?? []);
}

export function rememberSecretValues(scope: string, values: SecretValues): void {
    if (values.size) memory.set(scope, new Map(values));
    else memory.delete(scope);
}
