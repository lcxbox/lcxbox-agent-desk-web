import { fireEvent, render, screen } from '@testing-library/react';
import { useState } from 'react';
import { describe, expect, it, vi } from 'vitest';
import { AgentTranscript } from './agent-transcript';
import type { AiAgentMessage } from './use-ai-agent-chat';

const { renders } = vi.hoisted(() => ({ renders: { count: 0 } }));

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key, i18n: { language: 'en' } }) }));
vi.mock('./agent-images', () => ({
    AgentImages: () => {
        renders.count += 1;
        return null;
    },
}));

const first = [{ id: 'm1', role: 'assistant', text: 'hello' }] as unknown as AiAgentMessage[];
const second = [...first, { id: 'm2', role: 'assistant', text: 'again' }] as unknown as AiAgentMessage[];
const tools: never[] = [];

function Page() {
    const [draft, setDraft] = useState('');
    const [messages, setMessages] = useState(first);
    return <>
        <textarea aria-label="draft" value={draft} onChange={event => setDraft(event.target.value)} />
        <button type="button" onClick={() => setMessages(second)}>more</button>
        <AgentTranscript sessionId="session-1" messages={messages} tools={tools} running={false} />
    </>;
}

describe('agent transcript', () => {
    it('does not re-render while the owner types, only when its messages change', () => {
        render(<Page />);
        const initial = renders.count;
        for (const text of ['h', 'he', 'hel', 'hell', 'hello']) {
            fireEvent.change(screen.getByLabelText('draft'), { target: { value: text } });
        }
        expect(renders.count).toBe(initial);
        fireEvent.click(screen.getByRole('button', { name: 'more' }));
        expect(renders.count).toBeGreaterThan(initial);
    });
});
