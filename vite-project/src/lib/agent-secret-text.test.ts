import { describe, expect, it } from 'vitest';
import { nextSecretKey, referencedSecretValues, rememberedSecretValues, rememberSecretValues, secretKeysIn,
    serializeSecretTexts, splitSecretText, stripUnknownSecretMarkers, validSecretValue } from './agent-secret-text';

describe('owner secret text', () => {
    it('renumbers inserted markers in order of appearance and lists their values', () => {
        const values = new Map([[3, 'first pass'], [1, 'second pass']]);
        const result = serializeSecretTexts(['login <secret:in3> then <secret:in1> and <secret:in3> again'], values);
        expect(result.texts).toEqual(['login <secret:in1> then <secret:in2> and <secret:in1> again']);
        expect(result.secretInputs).toEqual(['first pass', 'second pass']);
    });

    it('shares one numbering across every text of an answer', () => {
        const values = new Map([[2, 'alpha'], [5, 'beta']]);
        const result = serializeSecretTexts(['use <secret:in5>', '', 'and <secret:in2> or <secret:in5>'], values);
        expect(result.texts).toEqual(['use <secret:in1>', '', 'and <secret:in2> or <secret:in1>']);
        expect(result.secretInputs).toEqual(['beta', 'alpha']);
    });

    it('drops typed markers without a value so they never bind another inserted value', () => {
        const result = serializeSecretTexts(['<secret:in1> <secret:in7>'], new Map([[7, 'kept']]));
        expect(result.texts).toEqual([' <secret:in1>']);
        expect(result.secretInputs).toEqual(['kept']);
        expect(serializeSecretTexts(['plain text'], new Map())).toEqual({ texts: ['plain text'], secretInputs: [] });
    });

    it('strips markers whose value was lost and keeps stored placeholders', () => {
        const text = 'a <secret:in1> b <secret:in2> c <secret:abcdefghijklmnop>';
        expect(stripUnknownSecretMarkers(text, new Map([[2, 'x']]))).toBe('a  b <secret:in2> c <secret:abcdefghijklmnop>');
    });

    it('tracks referenced keys and picks the smallest free key', () => {
        const values = new Map([[1, 'one'], [2, 'two']]);
        expect([...secretKeysIn(['<secret:in2> <secret:in4>'], values)]).toEqual([2]);
        expect([...referencedSecretValues(['<secret:in2>'], values)]).toEqual([[2, 'two']]);
        expect(nextSecretKey(['<secret:in1> <secret:in3>'], new Map([[2, 'two']]))).toBe(4);
        expect(nextSecretKey([''], new Map())).toBe(1);
    });

    it('splits placeholders and markers for display', () => {
        expect(splitSecretText('curl -u "<secret:abcdefghijklmnop>" <secret:in1>!')).toEqual([
            'curl -u "', { secret: 'abcdefghijklmnop', text: '<secret:abcdefghijklmnop>' }, '" ',
            { secret: 'in1', text: '<secret:in1>' }, '!',
        ]);
        expect(splitSecretText('<secret:TOO-SHORT>')).toEqual(['<secret:TOO-SHORT>']);
    });

    it('validates values like the host', () => {
        expect(validSecretValue('')).toBe(false);
        expect(validSecretValue('a\0b')).toBe(false);
        expect(validSecretValue('密'.repeat(1365))).toBe(true);
        expect(validSecretValue('密'.repeat(1366))).toBe(false);
    });

    it('remembers values per scope in memory only', () => {
        rememberSecretValues('scope', new Map([[1, 'v']]));
        expect([...rememberedSecretValues('scope')]).toEqual([[1, 'v']]);
        rememberSecretValues('scope', new Map());
        expect(rememberedSecretValues('scope').size).toBe(0);
        expect(JSON.stringify({ ...sessionStorage })).not.toContain('"v"');
    });
});
