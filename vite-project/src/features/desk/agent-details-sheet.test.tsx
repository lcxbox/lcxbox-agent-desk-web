import { useState } from 'react';
import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { AgentDetailsSheet, type AgentPanelId } from './agent-details-sheet';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));

const built: string[] = [];
const section = (text: string) => () => {
    built.push(text);
    return <p>{text}</p>;
};

function Fixture() {
    const [panel, setPanel] = useState<AgentPanelId | null>(null);
    return <><button onClick={() => setPanel('details')}>open</button><AgentDetailsSheet panel={panel} onPanelChange={setPanel}
        sections={{ details: section('activity-only'), capabilities: section('complete-inventory'), context: section('selection-only'), connection: section('local-settings'), observation: section('manual-observation') }} /></>;
}

describe('agent detail navigation', () => {
    it('does not mount auxiliary panels in the conversation and exposes the full inventory from details', () => {
        built.length = 0;
        render(<Fixture />);
        expect(screen.queryByRole('dialog')).toBeNull();
        // A closed sheet builds no panel content.
        expect(built).toEqual([]);
        expect(screen.queryByText('complete-inventory')).toBeNull();
        fireEvent.click(screen.getByText('open'));
        expect(screen.getByText('activity-only')).toBeTruthy();
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.workspace.capabilities' }));
        expect(screen.getByText('complete-inventory')).toBeTruthy();
        expect(screen.queryByText('selection-only')).toBeNull();
        expect(screen.queryByText('manual-observation')).toBeNull();
        // Only the panels that were open were ever built.
        expect([...new Set(built)].sort()).toEqual(['activity-only', 'complete-inventory']);
    });
});
