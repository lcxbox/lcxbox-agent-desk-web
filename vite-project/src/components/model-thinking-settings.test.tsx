import { useState } from 'react';
import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { updateThinkingOption, type ReasoningContract } from '@/lib/model-protocol-options';
import { ModelThinkingSettings } from './model-thinking-settings';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

function Editor({ initial }: { initial: string }) {
    const [value, setValue] = useState(initial);
    return <><ModelThinkingSettings protocol="anthropic_messages" contract="anthropic_messages" prefixBinding={false}
        value={value} onChange={setValue} onContractChange={() => {}} onPrefixBindingChange={() => {}} />
        <output data-testid="options">{value}</output></>;
}

describe('model thinking settings', () => {
    it('edits the same JSON without losing cache options or unrelated thinking settings', () => {
        const initial = JSON.stringify({ prompt_cache: { mode: 'anthropic_explicit', cache_history: false }, thinking: { type: 'adaptive', display: 'omitted' } });
        render(<Editor initial={initial} />);
        fireEvent.click(screen.getByRole('switch', { name: 'Enable provider thinking clearing' }));
        expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual({
            prompt_cache: { mode: 'anthropic_explicit', cache_history: false }, thinking: { type: 'adaptive', display: 'omitted' },
            context_management: { edits: [{ type: 'clear_thinking_20251015', keep: { type: 'thinking_turns', value: 1 } }] },
        });
        fireEvent.change(screen.getByRole('spinbutton', { name: 'Number of turns' }), { target: { value: '3' } });
        expect(JSON.parse(screen.getByTestId('options').textContent!).context_management.edits[0].keep.value).toBe(3);
        fireEvent.click(screen.getByRole('switch', { name: 'Enable provider thinking clearing' }));
        expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual(JSON.parse(initial));
    });
    it('does not replace malformed advanced JSON with defaults', () => {
        render(<Editor initial="{" />);
        expect(screen.getByText('Fix the invalid request-options JSON first.')).toBeInTheDocument();
        expect(screen.queryByRole('switch')).toBeNull();
        expect(screen.getByTestId('options')).toHaveTextContent('{');
    });
    it('rejects malformed objects and preserves the existing effort when changing clearing JSON', () => {
        expect(() => updateThinkingOption('[]', 'thinking', undefined)).toThrow();
        const result = updateThinkingOption('{"reasoning_effort":"max","thinking":{"type":"enabled"}}', 'thinking', { type: 'disabled' });
        expect(JSON.parse(result)).toEqual({ reasoning_effort: 'max', thinking: { type: 'disabled' } });
    });
});

it('sends explicit false and removes the optional OpenAI fields without changing thinking.type', async () => {
    function OpenAi() {
        const [value, setValue] = useState('{"thinking":{"type":"enabled"}}');
        return <><ModelThinkingSettings protocol="open_ai_chat_completions" contract="openai_chat" prefixBinding={false}
            value={value} onChange={setValue} onContractChange={() => {}} onPrefixBindingChange={() => {}} />
            <output data-testid="options">{value}</output></>;
    }
    render(<OpenAi />);
    const mode = screen.getByRole('combobox', { name: 'Thinking (enable_thinking)' });
    const budget = screen.getByRole('spinbutton', { name: 'Thinking budget (thinking_budget)' });
    fireEvent.click(mode);
    fireEvent.click(await screen.findByRole('option', { name: 'Off' }));
    fireEvent.change(budget, { target: { value: '300' } });
    expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual({
        thinking: { type: 'enabled' }, enable_thinking: false, thinking_budget: 300,
    });
    fireEvent.click(mode);
    fireEvent.click(await screen.findByRole('option', { name: 'Provider default' }));
    fireEvent.change(budget, { target: { value: '' } });
    expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual({ thinking: { type: 'enabled' } });
});

describe('openai responses reasoning summary settings', () => {
    function ResponsesEditor({ initial = '{}', initialContract = 'openai_responses' as ReasoningContract }: {
        initial?: string; initialContract?: ReasoningContract;
    }) {
        const [value, setValue] = useState(initial);
        const [contract, setContract] = useState<ReasoningContract>(initialContract);
        return <>
            <ModelThinkingSettings
                protocol="open_ai_responses"
                contract={contract}
                prefixBinding={false}
                value={value}
                onChange={setValue}
                onContractChange={setContract}
                onPrefixBindingChange={() => {}}
            />
            <output data-testid="options">{value}</output>
            <output data-testid="contract">{contract}</output>
        </>;
    }

    it('manages reasoning.effort and reasoning.summary independently and deletes empty reasoning object', async () => {
        render(<ResponsesEditor initial='{"reasoning":{"effort":"high"}}' />);
        const summary = screen.getByRole('combobox', { name: 'Reasoning summary' });
        fireEvent.click(summary);
        fireEvent.click(await screen.findByRole('option', { name: 'Detailed (detailed)' }));
        expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual({
            reasoning: { effort: 'high', summary: 'detailed' },
        });

        // Clearing effort keeps reasoning.summary intact.
        fireEvent.click(screen.getByRole('combobox', { name: 'Thinking effort' }));
        fireEvent.click(await screen.findByRole('option', { name: 'Provider default' }));
        expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual({
            reasoning: { summary: 'detailed' },
        });

        // Set effort again, then clear summary and verify effort stays.
        fireEvent.click(screen.getByRole('combobox', { name: 'Thinking effort' }));
        fireEvent.click(await screen.findByRole('option', { name: 'high' }));
        fireEvent.click(summary);
        fireEvent.click(await screen.findByRole('option', { name: 'Provider default' }));
        expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual({
            reasoning: { effort: 'high' },
        });

        // Re-add summary, clear both, and verify reasoning key is completely deleted.
        fireEvent.click(summary);
        fireEvent.click(await screen.findByRole('option', { name: 'Detailed (detailed)' }));
        fireEvent.click(screen.getByRole('combobox', { name: 'Thinking effort' }));
        fireEvent.click(await screen.findByRole('option', { name: 'Provider default' }));
        fireEvent.click(summary);
        fireEvent.click(await screen.findByRole('option', { name: 'Provider default' }));
        expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual({});
    });

    it('sanitizes summary and invalid effort on contract switch and hides summary outside openai_responses', async () => {
        const { unmount } = render(<ResponsesEditor initial='{"reasoning":{"effort":"high","summary":"detailed"}}' />);
        fireEvent.click(screen.getByRole('combobox', { name: 'Thinking replay contract' }));
        fireEvent.click(await screen.findByRole('option', { name: 'DeepSeek Responses (plain-text replay)' }));
        expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual({
            reasoning: { effort: 'high' },
        });
        expect(screen.queryByRole('combobox', { name: 'Reasoning summary' })).toBeNull();
        unmount();

        render(<ResponsesEditor initial='{"reasoning":{"effort":"medium","summary":"detailed"}}' />);
        fireEvent.click(screen.getByRole('combobox', { name: 'Thinking replay contract' }));
        fireEvent.click(await screen.findByRole('option', { name: 'Conservative (unknown gateway)' }));
        expect(JSON.parse(screen.getByTestId('options').textContent!)).toEqual({});
        expect(screen.queryByRole('combobox', { name: 'Reasoning summary' })).toBeNull();
    });
});
