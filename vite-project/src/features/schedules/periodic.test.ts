import { describe, expect, it } from 'vitest';
import type { ScheduleView } from '@/services/types';
import { periodicEndReason, periodicReceipt, remainingRuns, taskActions } from './periodic';
import { intervalParts } from './time';

const base = { kind: 'conversation_resume', status: 'active', active_run_id: null, runs_started: 1, pause_reasons: [],
    spec: { schema_version: 1, rule: { kind: 'interval', every_seconds: 600, anchor_at: '2026-12-01T00:00:00Z' }, until: { max_runs: 3 } } } as unknown as ScheduleView;
const oneShot = { ...base, runs_started: null, spec: { schema_version: 1, rule: { kind: 'once', at: '2026-12-01T00:00:00Z' } } } as unknown as ScheduleView;

describe('periodic conversation resume actions', () => {
    it('offers only deleting, plus cancelling the current run while one is active', () => {
        expect([...taskActions(base)]).toEqual(['delete']);
        expect([...taskActions({ ...base, active_run_id: 'run' })].sort()).toEqual(['cancelRun', 'delete']);
        expect([...taskActions({ ...base, status: 'paused' })]).toEqual(['delete']);
    });
    it('keeps the owner edits of a one-shot resume', () => {
        expect([...taskActions(oneShot)].sort()).toEqual(['delete', 'editPrompt', 'failureThreshold', 'pause', 'rename', 'time']);
        expect([...taskActions({ ...oneShot, status: 'paused' })].sort()).toEqual(['delete', 'editPrompt', 'failureThreshold', 'rename', 'resume', 'time']);
        expect([...taskActions({ ...oneShot, status: 'completed' })].sort()).toEqual(['delete', 'rename']);
        expect([...taskActions({ ...oneShot, kind: 'fresh_task', status: 'pending_review' })]).toEqual(['delete']);
        expect(taskActions({ ...oneShot, kind: 'fresh_task' }).has('runNow')).toBe(true);
    });
    it('counts remaining runs and explains why a periodic resume ended', () => {
        expect(remainingRuns(base)).toBe(2);
        expect(remainingRuns({ ...base, runs_started: 5 })).toBe(0);
        expect(remainingRuns({ ...base, spec: { ...base.spec, until: { end_at: '2026-12-02T00:00:00Z' } } })).toBeNull();
        const ended = { ...base, status: 'completed', pause_reasons: ['consecutive_failures'] } as ScheduleView;
        expect(periodicEndReason(ended)).toBe('consecutive_failures');
        expect(periodicEndReason({ ...ended, pause_reasons: ['unknown_side_effect'] })).toBe('unknown_side_effect');
        expect(periodicEndReason({ ...ended, status: 'active' })).toBeNull();
        expect(periodicEndReason({ ...oneShot, status: 'completed', pause_reasons: ['consecutive_failures'] })).toBeNull();
    });
    it('reads an interval in its largest exact unit', () => {
        expect(intervalParts(60)).toEqual({ count: 1, unit: 'minutes' });
        expect(intervalParts(5400)).toEqual({ count: 90, unit: 'minutes' });
        expect(intervalParts(7200)).toEqual({ count: 2, unit: 'hours' });
        expect(intervalParts(172800)).toEqual({ count: 2, unit: 'days' });
        expect(intervalParts(90)).toEqual({ count: 90, unit: 'seconds' });
    });
});

describe('periodic resume receipt', () => {
    const id = '12345678-1234-1234-1234-123456789abc';
    const receipt = { schedule_id: id, kind: 'conversation_resume', state: 'active', awaiting_decision: false,
        rule: { kind: 'interval', every_seconds: 600, anchor_at: '2026-12-01T00:05:00Z' }, until: { max_runs: 3, end_at: '2026-12-02T00:00:00Z' },
        next_run_at_utc_ms: Date.parse('2026-12-01T00:05:00Z') };
    const tool = (output: unknown, status: 'ok' | 'failed' | 'running' = 'ok') => ({ callId: 'call', name: 'request_scheduled_task', status, argumentsJson: '{}', output: JSON.stringify(output) });
    it('reads the creation rule and first run from an enabled periodic receipt', () => {
        expect(periodicReceipt(tool(receipt))).toEqual({ scheduleId: id, everySeconds: 600,
            until: { max_runs: 3, end_at: '2026-12-02T00:00:00Z' }, firstRunAt: '2026-12-01T00:05:00.000Z' });
    });
    it('ignores one-shot, pending, failed and other tool results', () => {
        const { until: _, ...oneTime } = receipt;
        for (const output of [{ ...oneTime, rule: { kind: 'once', at: '2026-12-01T00:05:00Z' } }, { ...receipt, state: 'pending_review' },
            { ...receipt, kind: 'fresh_task' }, { ...receipt, until: {} }, { ...receipt, schedule_id: 'task' }])
            expect(periodicReceipt(tool(output))).toBeNull();
        expect(periodicReceipt(tool(receipt, 'failed'))).toBeNull();
        expect(periodicReceipt(tool(receipt, 'running'))).toBeNull();
        expect(periodicReceipt({ ...tool(receipt), name: 'list_scheduled_tasks' })).toBeNull();
        expect(periodicReceipt({ ...tool(receipt), output: 'not json' })).toBeNull();
    });
});
