import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AgentFrameTiming } from './agent-frame-timing';

vi.mock('react-i18next', () => ({ useTranslation: () => ({
    t: (key: string, values?: { age: number }) => values ? `${key}:${values.age}` : key,
}) }));
afterEach(cleanup);
describe('historical screenshot timing', () => {
    it('discloses lag concisely for latest observed frames without source time noise', () => {
        render(<AgentFrameTiming frame={{ received_at_unix_ms: 1000, receipt_age_ms: 42, freshness: 'latest_observed' }} />);
        expect(screen.getByText('pages.aiAgent.observation.latestObservedWithAge:42')).toBeTruthy();
        expect(screen.queryByText('pages.aiAgent.observation.sourceTimeUnavailable')).toBeNull();
        expect(screen.queryByText('pages.aiAgent.observation.freshFrame')).toBeNull();
    });
    it('omits age text when a latest observed frame reports zero lag', () => {
        render(<AgentFrameTiming frame={{ received_at_unix_ms: 1000, receipt_age_ms: 0, freshness: 'latest_observed' }} />);
        expect(screen.getByText('pages.aiAgent.observation.latestObserved')).toBeTruthy();
        expect(screen.queryByText(/latestObservedWithAge/)).toBeNull();
    });
    it('stays silent for valid fresh and unchanged frames regardless of source timestamp', () => {
        for (const freshness of ['fresh', 'unchanged_verified'] as const) {
            for (const source_timestamp_ns of [null, 123]) {
                const { container, unmount } = render(<AgentFrameTiming frame={{ received_at_unix_ms: 1000, receipt_age_ms: 0, source_timestamp_ns, freshness }} />);
                expect(container.textContent).toBe('');
                unmount();
            }
        }
    });
    it('does not infer freshness for evidence without timing', () => {
        const { container } = render(<AgentFrameTiming frame={undefined} />);
        expect(container.textContent).toBe('');
    });
    it('shows unavailable for invalid receipt age without leaking source timestamp noise', () => {
        render(<AgentFrameTiming frame={{ received_at_unix_ms: 1000, receipt_age_ms: -1, source_timestamp_ns: 1, freshness: 'fresh' }} />);
        expect(screen.queryByText(/latestObservedWithAge/)).toBeNull();
        expect(screen.queryByText('pages.aiAgent.observation.freshFrame')).toBeNull();
        expect(screen.getByText('pages.aiAgent.observation.unavailable')).toBeTruthy();
        expect(screen.queryByText('pages.aiAgent.observation.sourceTimeUnavailable')).toBeNull();
    });
    it.each([0, -1, Number.NaN, Number.MAX_SAFE_INTEGER + 1])('rejects invalid receipt clock %s', received => {
        render(<AgentFrameTiming frame={{ received_at_unix_ms: received, receipt_age_ms: 0, freshness: 'fresh' }} />);
        expect(screen.queryByText('pages.aiAgent.observation.freshFrame')).toBeNull();
        expect(screen.getByText('pages.aiAgent.observation.unavailable')).toBeTruthy();
    });
    it('does not promote a latest observation when a producer timestamp is present', () => {
        render(<AgentFrameTiming frame={{ received_at_unix_ms: 1000, receipt_age_ms: 20, source_timestamp_ns: 123, freshness: 'latest_observed' }} />);
        expect(screen.getByText('pages.aiAgent.observation.latestObservedWithAge:20')).toBeTruthy();
        expect(screen.queryByText('pages.aiAgent.observation.freshFrame')).toBeNull();
    });

});
