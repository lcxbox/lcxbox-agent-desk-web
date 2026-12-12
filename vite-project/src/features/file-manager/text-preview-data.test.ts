import { expect, it } from 'vitest';
import { formatJson } from '@/lib/format-json';
import { textPresentation } from './text-preview-data';

it('changes only JSON whitespace, including when keys repeat or numbers exceed JS precision', () => {
    const raw = '{"id":9007199254740993,"id":1.30e+4,"a":["\\u0041",{},[]]}';
    expect(textPresentation('json', raw)).toEqual({
        kind: 'json',
        formatted: '{\n  "id": 9007199254740993,\n  "id": 1.30e+4,\n  "a": [\n    "\\u0041",\n    {},\n    []\n  ]\n}',
    });
    expect(formatJson(raw, 18)).toBeNull();
    expect(textPresentation('json', '['.repeat(3000) + '0' + ']'.repeat(3000)).kind).toBe('literal');
    expect(textPresentation('json', '{"incomplete":')).toEqual({ kind: 'literal' });
});

it('keeps cells as strings, including quotes, CRLF, empty fields and formulas', () => {
    expect(textPresentation('csv', 'id,notes,value\r\n007,"a,b ""OK""\r\nc",=2+3\r\n,,\r\n')).toEqual({
        kind: 'table', rows: [['id','notes','value'], ['007','a,b "OK"\r\nc','=2+3'], ['','','']],
    });
    expect(textPresentation('tsv', 'a\tb\n1\t"two\twords"')).toEqual({
        kind: 'table', rows: [['a','b'], ['1','two\twords']],
    });
});

it('falls back to source on invalid quotes and excessive document or cell counts', () => {
    expect(textPresentation('csv', 'x,y\n"invalid,1').kind).toBe('source');
    expect(textPresentation('tsv', 'a\tb\n'.repeat(3001)).kind).toBe('source');
    expect(textPresentation('md', 'a'.repeat(128 * 1024 + 1)).kind).toBe('source');
});
