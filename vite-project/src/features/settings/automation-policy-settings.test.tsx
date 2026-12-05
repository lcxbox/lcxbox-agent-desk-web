import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import AutomationPolicySettings from './automation-policy-settings';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
const policy = (revision: number, maxAutoTurnsPerChain = 20, autoTriggerEnabled = true) => (
    { schemaVersion: 1, revision, maxAutoTurnsPerChain, autoTriggerEnabled });
const response = (data: unknown) => ({ ok: true, json: async () => ({ success: true, data }) });
afterEach(() => vi.unstubAllGlobals());

describe('automation policy settings', () => {
    it('saves the per-request limit with the loaded revision', async () => {
        const fetchMock = vi.fn().mockResolvedValueOnce(response(policy(3)))
            .mockResolvedValueOnce(response(policy(4, 8)));
        vi.stubGlobal('fetch', fetchMock);
        render(<AutomationPolicySettings />);
        const limit = await screen.findByLabelText('pages.aiAgent.automationPolicyMaxTurns');
        await waitFor(() => expect(limit).toHaveValue(20));
        fireEvent.change(limit, { target: { value: '8' } });
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.goalBudgetSave' }));
        await screen.findByText('pages.aiAgent.automationPolicySaved');
        expect(fetchMock.mock.calls[1][0]).toBe('/api/admin/system/automation-policy');
        expect(JSON.parse(fetchMock.mock.calls[1][1].body))
            .toEqual({ expectedRevision: 3, maxAutoTurnsPerChain: 8, autoTriggerEnabled: true });
        expect(limit).toHaveValue(8);
    });

    it('saves the automatic continuation switch with the current limit', async () => {
        const fetchMock = vi.fn().mockResolvedValueOnce(response(policy(5, 12)))
            .mockResolvedValueOnce(response(policy(6, 12, false)));
        vi.stubGlobal('fetch', fetchMock);
        render(<AutomationPolicySettings />);
        const toggle = await screen.findByRole('switch', { name: 'pages.aiAgent.automationPolicyEnabled' });
        await waitFor(() => expect(toggle).toBeEnabled());
        expect(toggle).toBeChecked();
        const save = screen.getByRole('button', { name: 'pages.aiAgent.goalBudgetSave' });
        expect(save).toBeDisabled();
        fireEvent.click(toggle);
        expect(save).toBeEnabled();
        fireEvent.click(save);
        await screen.findByText('pages.aiAgent.automationPolicySaved');
        expect(JSON.parse(fetchMock.mock.calls[1][1].body))
            .toEqual({ expectedRevision: 5, maxAutoTurnsPerChain: 12, autoTriggerEnabled: false });
        expect(toggle).not.toBeChecked();
    });

    it('shows a stored off switch as off', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue(response(policy(2, 20, false))));
        render(<AutomationPolicySettings />);
        const toggle = await screen.findByRole('switch', { name: 'pages.aiAgent.automationPolicyEnabled' });
        await waitFor(() => expect(toggle).toBeEnabled());
        expect(toggle).not.toBeChecked();
    });

    it('rejects values outside one to five hundred without submitting', async () => {
        const fetchMock = vi.fn().mockResolvedValue(response(policy(0)));
        vi.stubGlobal('fetch', fetchMock);
        render(<AutomationPolicySettings />);
        const limit = await screen.findByLabelText('pages.aiAgent.automationPolicyMaxTurns');
        await waitFor(() => expect(limit).toHaveValue(20));
        const save = screen.getByRole('button', { name: 'pages.aiAgent.goalBudgetSave' });
        for (const value of ['0', '1.5', '501', '']) {
            fireEvent.change(limit, { target: { value } });
            expect(save).toBeDisabled();
        }
        fireEvent.change(limit, { target: { value: '500' } });
        expect(save).toBeEnabled();
        expect(fetchMock).toHaveBeenCalledTimes(1);
    });
});
