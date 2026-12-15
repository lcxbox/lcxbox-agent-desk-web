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
