import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { RedactionRulesSettings } from './redaction-rules-settings';

const api = vi.hoisted(() => ({ getRedactionRules: vi.fn(), updateRedactionRules: vi.fn() }));
vi.mock('@/services/clients', () => api);
vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then((m) => m.reactI18nextMock()));
beforeEach(() => { vi.resetAllMocks(); });

describe('OSS credential rules page', () => {
    it('loads through the web client and saves the edited set with the revision', async () => {
        const rule = { kind: 'acme_key', matchType: 'field' as const, value: 'x-acme-key' };
        api.getRedactionRules.mockResolvedValue({ success: true, data: { revision: 2, rules: [rule] } });
        api.updateRedactionRules.mockResolvedValue({ success: true, data: { rules: { revision: 3, rules: [] } } });
        render(<RedactionRulesSettings />);
        fireEvent.click(await screen.findByRole('button', { name: 'Delete rule' }));
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));
        await waitFor(() => expect(api.updateRedactionRules).toHaveBeenCalledWith({ expectedRevision: 2, rules: [] }));
        expect(await screen.findByText('Saved.')).toBeInTheDocument();
    });
});
