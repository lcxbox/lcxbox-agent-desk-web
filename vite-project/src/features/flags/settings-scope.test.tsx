import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { createMemoryRouter, Link, RouterProvider } from 'react-router-dom';
import { useState } from 'react';
import { expect, it, vi } from 'vitest';
import { SettingsScope } from './settings-scope';
import { useSettingsDraft } from './settings-drafts';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

function Editor() {
    const [dirty, setDirty] = useState(false);
    useSettingsDraft(dirty);
    return <button onClick={() => setDirty(!dirty)}>{dirty ? 'Saved?' : 'Edit'}</button>;
}

it('retains edits on cancel and discards only after confirmation', async () => {
    const changed = vi.fn();
    const router = createMemoryRouter([
        { path: '/', element: <SettingsScope onDirtyChange={changed}><Editor /><Link to="/away">Leave</Link></SettingsScope> },
        { path: '/away', element: <div>Outside</div> },
    ]);
    render(<RouterProvider router={router} />);
    fireEvent.click(screen.getByText('Edit'));
    expect(changed).toHaveBeenLastCalledWith(true);
    fireEvent.click(screen.getByText('Leave'));
    fireEvent.click(await screen.findByRole('button', { name: 'Cancel' }));
    expect(screen.getByText('Saved?')).toBeInTheDocument();
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull());
    fireEvent.click(screen.getByText('Leave'));
    fireEvent.click(await screen.findByRole('button', { name: 'Discard' }));
    expect(await screen.findByText('Outside')).toBeVisible();
    expect(changed).toHaveBeenLastCalledWith(false);
});

function PolicyForm() {
    const [initial, setInitial] = useState('4');
    const [value, setValue] = useState('4');
    const parsed = Number(value);
    const valid = value.trim() !== '' && Number.isInteger(parsed) && parsed >= 1;
    const dirty = value !== initial;
    useSettingsDraft(dirty);
    return <div>
        <input aria-label="Limit" type="number" value={value} onChange={e => setValue(e.target.value)} />
        <button disabled={!valid || !dirty} onClick={() => setInitial(value)}>Save</button>
    </div>;
}

it('guards invalid edits in a policy editor until restored or saved', async () => {
    const changed = vi.fn();
    const router = createMemoryRouter([
        { path: '/', element: <SettingsScope onDirtyChange={changed}>
            <PolicyForm /><Link to="/away">Leave</Link>
        </SettingsScope> },
        { path: '/away', element: <div>Outside</div> },
    ]);
    render(<RouterProvider router={router} />);
    const field = await screen.findByDisplayValue('4');
    fireEvent.change(field, { target: { value: '' } });
    expect(screen.getByText('Save')).toBeDisabled();
    fireEvent.click(screen.getByText('Leave'));
    fireEvent.click(await screen.findByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull());
    expect(field).toHaveValue(null);
    fireEvent.change(field, { target: { value: '4' } });
    expect(changed).toHaveBeenLastCalledWith(false);
    fireEvent.change(field, { target: { value: '5' } });
    expect(changed).toHaveBeenLastCalledWith(true);
    fireEvent.click(screen.getByText('Save'));
    await waitFor(() => expect(changed).toHaveBeenLastCalledWith(false));
    expect(field).toHaveValue(5);
    fireEvent.click(screen.getByText('Leave'));
    expect(await screen.findByText('Outside')).toBeVisible();
});
