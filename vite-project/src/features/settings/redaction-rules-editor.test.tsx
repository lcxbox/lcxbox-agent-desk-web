import { selectOption } from '@/test-utils/select-option';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { deskErrorCodeEnum } from '@/services/types';
import { RedactionRulesEditor } from './redaction-rules-editor';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then((m) => m.reactI18nextMock()));

const loaded = {
    revision: 3,
    rules: [
        { kind: 'acme_key', matchType: 'pattern' as const, value: 'acme_[A-Za-z0-9]{16}' },
        { kind: 'acme_header', matchType: 'field' as const, value: 'x-acme-key' },
    ],
};

/** A business failure shaped like the generated clients' `RestResponseError`. */
function restError(code: number, data: unknown) {
    return Object.assign(new Error('refused'), { code, data });
}

function createApi() {
    return { load: vi.fn().mockResolvedValue(loaded), save: vi.fn() };
}

const rows = () => screen.getAllByTestId('redaction-rule');

describe('credential rules editor', () => {
    it('adds, edits and deletes rows and saves the whole list with the revision', async () => {
        const api = createApi();
        const saved = { revision: 4, rules: [loaded.rules[1], { kind: 'beta', matchType: 'field' as const, value: 'x-beta-token' }] };
        api.save.mockResolvedValue(saved);
        render(<RedactionRulesEditor api={api} />);
        await waitFor(() => expect(rows()).toHaveLength(2));
        expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();

        fireEvent.click(within(rows()[0]).getByRole('button', { name: 'Delete rule' }));
        fireEvent.click(screen.getByRole('button', { name: 'Add rule' }));
        expect(rows()).toHaveLength(2);
        const added = rows()[1];
        fireEvent.change(within(added).getByRole('textbox', { name: 'Placeholder name' }), { target: { value: 'beta' } });
        await selectOption(within(added).getByRole('combobox', { name: 'Match type' }), 'Field name');
        fireEvent.change(within(added).getByRole('textbox', { name: 'Match value' }), { target: { value: 'x-beta-token' } });
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));

        await waitFor(() => expect(api.save).toHaveBeenCalledWith({ expectedRevision: 3, rules: saved.rules }));
        expect(await screen.findByText('Saved.')).toBeInTheDocument();
        expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();
    });

    it('shows a refused rule on the row named by ruleIndex', async () => {
        const api = createApi();
        api.save.mockRejectedValue(restError(deskErrorCodeEnum.INVALID_PARAMS, { invalidRule: { ruleIndex: 1, reason: 'reserved_field' } }));
        render(<RedactionRulesEditor api={api} />);
        await waitFor(() => expect(rows()).toHaveLength(2));
        fireEvent.change(within(rows()[1]).getByRole('textbox', { name: 'Match value' }), { target: { value: 'secret' } });
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));

        const message = 'This field name is reserved. Use another name.';
        expect(await within(rows()[1]).findByText(message)).toBeInTheDocument();
        expect(within(rows()[0]).queryByRole('alert')).toBeNull();
        expect(within(rows()[1]).getByRole('textbox', { name: 'Match value' })).toHaveAttribute('aria-invalid', 'true');
        expect(screen.getAllByRole('alert')).toHaveLength(1);

        fireEvent.change(within(rows()[1]).getByRole('textbox', { name: 'Match value' }), { target: { value: 'x-other-key' } });
        expect(screen.queryByText(message)).toBeNull();
    });

    it('shows a whole-set error above the list', async () => {
        const api = createApi();
        api.save.mockRejectedValue(restError(deskErrorCodeEnum.INVALID_PARAMS, { invalidRule: { ruleIndex: null, reason: 'too_many_rules' } }));
        render(<RedactionRulesEditor api={api} />);
        await waitFor(() => expect(rows()).toHaveLength(2));
        fireEvent.click(screen.getByRole('button', { name: 'Add rule' }));
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));

        const alert = await screen.findByText('At most 64 rules are allowed.');
        expect(alert.compareDocumentPosition(screen.getByRole('list')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
        for (const row of rows()) expect(within(row).queryByRole('alert')).toBeNull();
    });

    it('asks for a reload on a revision conflict and discards the draft on reload', async () => {
        const api = createApi();
        api.save.mockRejectedValue(restError(deskErrorCodeEnum.REVISION_CONFLICT, null));
        render(<RedactionRulesEditor api={api} />);
        await waitFor(() => expect(rows()).toHaveLength(2));
        fireEvent.click(within(rows()[0]).getByRole('button', { name: 'Delete rule' }));
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));

        expect(await screen.findByText('The rules were changed elsewhere. Reload before saving again.')).toBeInTheDocument();
        expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();
        api.load.mockResolvedValue({ revision: 5, rules: [loaded.rules[0]] });
        fireEvent.click(screen.getByRole('button', { name: 'Reload' }));
        await waitFor(() => expect(rows()).toHaveLength(1));
        expect(within(rows()[0]).getByRole('textbox', { name: 'Placeholder name' })).toHaveValue('acme_key');
        expect(screen.queryByRole('alert')).toBeNull();
        expect(api.load).toHaveBeenCalledTimes(2);
    });
});
