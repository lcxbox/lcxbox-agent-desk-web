import Papa from 'papaparse';
import { formatJson } from '@/lib/format-json';

export const MAX_TABLE_CELLS = 6000;
export const MAX_HIGHLIGHT_LENGTH = 256 * 1024;

export type TextPresentation =
    | { kind: 'json'; formatted: string }
    | { kind: 'markdown' }
    | { kind: 'table'; rows: string[][] }
    | { kind: 'source' }
    | { kind: 'literal' };

function tableRows(text: string, delimiter: string): string[][] | null {
    if (!text || text.length > MAX_HIGHLIGHT_LENGTH) return null;
    const rows: string[][] = [];
    let cells = 0;
    let invalid = false;
    Papa.parse<string[]>(text, {
        delimiter,
        step({ data, errors }, parser) {
            cells += data.length;
            if (errors.length || cells > MAX_TABLE_CELLS) {
                invalid = true;
                parser.abort();
            } else {
                rows.push(data);
            }
        },
    });
    // A terminal record separator does not start a new record.
    if (/[\r\n]$/.test(text) && rows.at(-1)?.length === 1 && rows.at(-1)?.[0] === '') rows.pop();
    return !invalid && rows.length ? rows : null;
}

export function textPresentation(ext: string, text: string): TextPresentation {
    switch (ext) {
        case 'json': {
            const formatted = text.length <= 64 * 1024 ? formatJson(text, 512 * 1024) : null;
            return formatted === null ? { kind: 'literal' } : { kind: 'json', formatted };
        }
        case 'md':
        case 'markdown':
            return text.length <= 128 * 1024 ? { kind: 'markdown' } : { kind: 'source' };
        case 'csv':
        case 'tsv': {
            const rows = tableRows(text, ext === 'tsv' ? '\t' : ',');
            return rows ? { kind: 'table', rows } : { kind: 'source' };
        }
        case 'jsonl':
        case 'ndjson':
        case 'svg':
            return { kind: 'literal' };
        default:
            return { kind: 'source' };
    }
}
