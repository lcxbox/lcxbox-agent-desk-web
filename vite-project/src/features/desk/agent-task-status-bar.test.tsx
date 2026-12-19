import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { AgentTaskStatusBar } from './agent-task-status-bar';
import type { AiAgentTaskStatusProjection } from './use-ai-agent-chat';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

const baseProjection: AiAgentTaskStatusProjection = {
    schemaVersion: 1,
    revision: 4,
    updatedAt: '2026-12-18T00:00:00Z',
    items: [
        {
            itemId: 'item-1',
            description: 'Inspect disk usage',
            status: 'done',
            note: '12 GiB free',
            lastUpdatedStepId: 'step-1',
        },
        {
            itemId: 'item-2',
            description: 'Clean old cache files',
            status: 'in_progress',
            note: 'Checking /var/cache',
            lastUpdatedStepId: 'step-2',
        },
        {
            itemId: 'item-3',
            description: 'Verify free space',
            status: 'todo',
            note: null,
            lastUpdatedStepId: 'step-2',
        },
    ],
};

describe('AgentTaskStatusBar', () => {
    it('renders nothing when projection is missing or empty', () => {
        const { container, rerender } = render(<AgentTaskStatusBar projection={null} />);
        expect(container.firstChild).toBeNull();

        rerender(<AgentTaskStatusBar projection={{ ...baseProjection, items: [] }} />);
        expect(container.firstChild).toBeNull();
    });

    it('defaults to a single collapsed line showing active item, progress, and no rev label', () => {
        render(<AgentTaskStatusBar projection={baseProjection} />);
        const bar = screen.getByTestId('ai-agent-task-status');
        expect(bar).toHaveTextContent('Clean old cache files');
        expect(bar).toHaveTextContent('1/3');
        expect(bar.textContent).not.toContain('rev 4');
        expect(bar.querySelector('button')).toHaveAttribute('aria-expanded', 'false');
        expect(screen.queryByTestId('ai-agent-task-status-list')).toBeNull();
    });

    it('expands into a bounded scrollable list and shows blocked badge when present', () => {
        const blockedProjection: AiAgentTaskStatusProjection = {
            ...baseProjection,
            items: [
                ...baseProjection.items,
                {
                    itemId: 'item-4',
                    description: 'Restart daemon',
                    status: 'blocked',
                    note: 'Waiting for maintenance window\nSecond line',
                    lastUpdatedStepId: 'step-3',
                },
            ],
        };
        render(<AgentTaskStatusBar projection={blockedProjection} />);
        const bar = screen.getByTestId('ai-agent-task-status');
        expect(bar).toHaveTextContent('1 blocked');
        expect(bar).toHaveTextContent('1/4');

        const toggle = bar.querySelector('button')!;
        fireEvent.click(toggle);
        expect(toggle).toHaveAttribute('aria-expanded', 'true');

        const list = screen.getByTestId('ai-agent-task-status-list');
        expect(list.className).toContain('max-h-[40vh]');
        expect(list.className).toContain('overflow-y-auto');
        expect(list).toHaveTextContent('Inspect disk usage');
        expect(list).toHaveTextContent('Waiting for maintenance window');
        expect(list).toHaveTextContent('12 GiB free');
    });

    it('shows terminal summary when all items are done or skipped', () => {
        render(
            <AgentTaskStatusBar
                projection={{
                    ...baseProjection,
                    items: [
                        { ...baseProjection.items[0], status: 'done' },
                        { ...baseProjection.items[1], status: 'skipped' },
                    ],
                }}
            />,
        );
        const bar = screen.getByTestId('ai-agent-task-status');
        expect(bar).toHaveTextContent('2/2');
        expect(bar).toHaveTextContent('All tasks done');
    });
});
