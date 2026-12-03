import { describe, expect, it } from 'vitest';
import { formatLocalTime, formatRunDuration } from './local-time';

describe('local timestamp display', () => {
    it('treats offset-free backend values as UTC and projects across date boundaries', () => {
        const expected = new Date('2026-09-07T01:00:00Z').toLocaleString('en-US', { timeZone: 'America/Los_Angeles' });
        expect(formatLocalTime('2026-09-07T01:00:00', 'en-US', 'America/Los_Angeles')).toBe(expected);
        expect(formatLocalTime('2026-09-07T09:00:00+08:00', 'en-US', 'America/Los_Angeles')).toBe(expected);
        expect(formatLocalTime('2026-09-07T01:00:00Z', 'en-US', 'America/Los_Angeles')).toBe(expected);
    });
    it('does not display an invalid timestamp as raw protocol text', () => {
        expect(formatLocalTime('invalid')).toBe('—');
    });
    it('formats a run duration from a backend timestamp', () => {
        const start = Date.parse('2026-09-07T01:00:00Z');
        expect(formatRunDuration('2026-09-07T01:00:00', start + 65_000)).toBe('1:05');
        expect(formatRunDuration('2026-09-07T09:00:00+08:00', start + 3_725_000)).toBe('1:02:05');
        expect(formatRunDuration('2026-09-07T01:00:00Z', start - 5_000)).toBe('0:00');
        expect(formatRunDuration('invalid', start)).toBe('—');
    });
});
