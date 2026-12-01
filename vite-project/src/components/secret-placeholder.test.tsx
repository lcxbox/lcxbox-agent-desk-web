import { render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { MarkdownContent } from './markdown-content';
import { SecretText } from './secret-placeholder';
import { CommandConfirmationCard, type CommandReview } from '@/features/desk/ai-agent-command';
import { AgentCodeBlock } from '@/features/desk/agent-code-block';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

const REF = '<secret:abcdefghij234567>';

describe('secret placeholders', () => {
    it('renders stored placeholders and inserted markers in owner text as chips', () => {
        const { container } = render(<p><SecretText text={`token ${REF} and <secret:in1> and <secret:short>`} /></p>);
        const chips = screen.getAllByLabelText('Secret');
        expect(chips.map(chip => chip.getAttribute('data-secret-placeholder'))).toEqual([REF, '<secret:in1>']);
        expect(container.textContent).toContain('<secret:short>');
        expect(container.textContent).not.toContain(REF);
    });

    it('renders an AI message placeholder as a chip instead of an autolink', () => {
        render(<MarkdownContent disableLinks agentSources={[]}>{`Run with ${REF}.\n\n\`echo ${REF}\``}</MarkdownContent>);
        const chips = screen.getAllByLabelText('Secret');
        expect(chips).toHaveLength(2);
        expect(chips.every(chip => chip.getAttribute('data-secret-placeholder') === REF)).toBe(true);
        expect(screen.queryByText(`secret:${REF.slice(8, -1)}`)).toBeNull();
    });

    it('renders placeholders in command approval cards and code blocks', () => {
        const review = {
            command: `curl -H "Authorization: ${REF}" https://example.test`, shell: 'bash', targetDeviceId: 'device',
            targetSessionId: 'session', timeoutMs: 1000, maxStdoutBytes: 1, maxStderrBytes: 1,
            executionBasis: 'owner_blocklist_only', oneShot: true,
            sandbox: { mode: 'unrestricted', attention: 'neutral', writableRoots: [], implicitWritable: [] },
        } satisfies CommandReview;
        const card = render(<CommandConfirmationCard value={review} />);
        expect(card.getByTestId('command-confirmation').querySelector(`[data-secret-placeholder="${REF}"]`)).not.toBeNull();
        card.unmount();
        render(<AgentCodeBlock testId="code" text={JSON.stringify({ command: `echo "${REF}"` })} />);
        expect(screen.getByTestId('code').querySelector(`[data-secret-placeholder="${REF}"]`)).not.toBeNull();
    });
});
