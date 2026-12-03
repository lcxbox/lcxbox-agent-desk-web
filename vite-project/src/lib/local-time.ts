/** Backend timestamps without an offset are UTC, never browser-local input. */
function parseBackendTime(value: string): number {
    const normalized = /(?:Z|[+-]\d{2}:?\d{2})$/i.test(value) ? value : `${value}Z`;
    return new Date(normalized).getTime();
}

export function formatLocalTime(value: string, locale?: string, timeZone?: string): string {
    const time = parseBackendTime(value);
    if (!Number.isFinite(time)) return '—';
    return new Date(time).toLocaleString(locale, { timeZone });
}

/** How long something has run since a backend timestamp, as `m:ss` or `h:mm:ss`. */
export function formatRunDuration(since: string, nowMs: number): string {
    const start = parseBackendTime(since);
    if (!Number.isFinite(start)) return '—';
    const seconds = Math.max(0, Math.floor((nowMs - start) / 1000));
    const pad = (value: number) => String(value).padStart(2, '0');
    const hours = Math.floor(seconds / 3600), minutes = Math.floor(seconds / 60) % 60;
    return hours > 0 ? `${hours}:${pad(minutes)}:${pad(seconds % 60)}` : `${minutes}:${pad(seconds % 60)}`;
}
