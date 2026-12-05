import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import SubAgentPolicySettings from './subagent-policy-settings';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
const policy = (revision: number, subagents = 2, modelCalls = 1000, toolCalls = 2000) => ({
    schemaVersion: 3, revision,
    limits: { maxSubagentsPerRoot: subagents, activationModelCalls: modelCalls, activationToolCalls: toolCalls },
});
const response = (data: unknown) => ({ ok: true, json: async () => ({ success: true, data }) });
afterEach(() => vi.unstubAllGlobals());

describe('subagent policy settings', () => {
    it('saves the subagent limit and activation quotas with the loaded revision', async () => {
        const fetchMock = vi.fn().mockResolvedValueOnce(response(policy(4)))
            .mockResolvedValueOnce(response(policy(5, 8, 45, 60)));
        vi.stubGlobal('fetch', fetchMock);
        render(<SubAgentPolicySettings />);
        const unfinished = await screen.findByLabelText('pages.aiAgent.subagentPolicySubagents');
        await waitFor(() => expect(unfinished).toHaveValue(2));
        const modelCalls = screen.getByLabelText('pages.aiAgent.subagentPolicyModelCalls');
        const toolCalls = screen.getByLabelText('pages.aiAgent.subagentPolicyToolCalls');
        expect(modelCalls).toHaveValue(1000);
        expect(toolCalls).toHaveValue(2000);
        fireEvent.change(unfinished, { target: { value: '8' } });
        fireEvent.change(modelCalls, { target: { value: '45' } });
        fireEvent.change(toolCalls, { target: { value: '60' } });
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.goalBudgetSave' }));
        await screen.findByText('pages.aiAgent.subagentPolicySaved');
        expect(fetchMock.mock.calls[1][0]).toBe('/api/admin/system/subagent-policy');
        expect(JSON.parse(fetchMock.mock.calls[1][1].body)).toEqual({ expectedRevision: 4,
            limits: { maxSubagentsPerRoot: 8, activationModelCalls: 45, activationToolCalls: 60 } });
    });

    it('rejects zero, fractional and out-of-range values without submitting', async () => {
        const fetchMock = vi.fn().mockResolvedValue(response(policy(0)));
        vi.stubGlobal('fetch', fetchMock);
        render(<SubAgentPolicySettings />);
        const unfinished = await screen.findByLabelText('pages.aiAgent.subagentPolicySubagents');
        await waitFor(() => expect(unfinished).toHaveValue(2));
        const save = screen.getByRole('button', { name: 'pages.aiAgent.goalBudgetSave' });
        for (const value of ['0', '1.5', '33', '']) {
            fireEvent.change(unfinished, { target: { value } });
            expect(save).toBeDisabled();
        }
        fireEvent.change(unfinished, { target: { value: '32' } });
        const modelCalls = screen.getByLabelText('pages.aiAgent.subagentPolicyModelCalls');
        for (const value of ['0', '1.5', '10001', '']) {
            fireEvent.change(modelCalls, { target: { value } });
            expect(save).toBeDisabled();
        }
        fireEvent.change(modelCalls, { target: { value: '1' } });
        expect(save).toBeEnabled();
        expect(fetchMock).toHaveBeenCalledTimes(1);
    });

    it('requires reload after a revision conflict and retains the entered values', async () => {
        const fetchMock = vi.fn().mockResolvedValueOnce(response(policy(0)))
            .mockResolvedValueOnce({ ok: true, json: async () => ({ success: false, message: 'reload before retrying' }) })
            .mockResolvedValueOnce(response(policy(1, 6)));
        vi.stubGlobal('fetch', fetchMock);
        render(<SubAgentPolicySettings />);
        const unfinished = await screen.findByLabelText('pages.aiAgent.subagentPolicySubagents');
        await waitFor(() => expect(unfinished).toHaveValue(2));
        fireEvent.change(unfinished, { target: { value: '8' } });
        const save = screen.getByRole('button', { name: 'pages.aiAgent.goalBudgetSave' });
        fireEvent.click(save);
        expect(await screen.findByRole('alert')).toHaveTextContent('reload before retrying');
        expect(save).toBeDisabled();
        expect(unfinished).toHaveValue(8);
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.goalBudgetReload' }));
        await waitFor(() => expect(unfinished).toHaveValue(6));
    });
});
