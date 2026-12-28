import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { AgentReasoning, StreamingReasoningPreview } from './agent-reasoning';
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));

describe('agent reasoning', () => {
    it('is folded by default and can be expanded without changing the text', () => {
        const { container } = render(<AgentReasoning text="Model supplied reasoning" />);
        const details = container.querySelector('[data-slot="disclosure"]')!;
        expect(details.getAttribute('data-state') === 'open').toBe(false);
        fireEvent.click(screen.getByText('pages.aiAgent.reasoning'));
        expect(details.getAttribute('data-state') === 'open').toBe(true);
        expect(screen.getByText('Model supplied reasoning')).toBeTruthy();
    });
    it('does not create an empty thinking section', () => {
        const { container, rerender } = render(<AgentReasoning text={undefined} />);
        expect(container.innerHTML).toBe('');
        rerender(<AgentReasoning text={' \n'} />);
        expect(container.innerHTML).toBe('');
    });
});

describe('streaming reasoning preview', () => {
    it('expands while streaming and collapses when streaming finishes if user has not interacted', () => {
        const { container, rerender } = render(<StreamingReasoningPreview text="Thinking..." streaming />);
        const details = container.querySelector('[data-slot="disclosure"]')!;
        expect(details.getAttribute('data-state')).toBe('open');
        expect(screen.getByText('pages.aiAgent.reasoningStreaming')).toBeTruthy();

        rerender(<StreamingReasoningPreview text="Thinking complete." streaming={false} />);
        expect(details.getAttribute('data-state')).toBe('closed');
        expect(screen.getByText('pages.aiAgent.reasoning')).toBeTruthy();
    });

    it('preserves user toggle choice across text appends and streaming transitions', () => {
        const { container, rerender } = render(<StreamingReasoningPreview text="Step 1" streaming />);
        const details = container.querySelector('[data-slot="disclosure"]')!;
        expect(details.getAttribute('data-state')).toBe('open');

        fireEvent.click(screen.getByText('pages.aiAgent.reasoningStreaming'));
        expect(details.getAttribute('data-state')).toBe('closed');

        rerender(<StreamingReasoningPreview text="Step 1, Step 2" streaming />);
        expect(details.getAttribute('data-state')).toBe('closed');

        fireEvent.click(screen.getByText('pages.aiAgent.reasoningStreaming'));
        expect(details.getAttribute('data-state')).toBe('open');

        rerender(<StreamingReasoningPreview text="Step 1, Step 2, done" streaming={false} />);
        expect(details.getAttribute('data-state')).toBe('open');
    });
});
