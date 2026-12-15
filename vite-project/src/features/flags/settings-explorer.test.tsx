import { Disclosure } from '@/components/ui/disclosure';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { MemoryRouter } from 'react-router-dom';
import { expect, it, vi } from 'vitest';
import { useState } from 'react';
import SettingsExplorer, { type Entry } from './settings-explorer';
import { OverrideGroup, changedValues } from './override-group';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
const entries: Entry[] = [
    { group: 'ice', key: 'webrtc_ice_failed_timeout_secs', access: 'editable', origin: 'overridden', scope: 'local', applicable_roles: ['default'] },
    { group: 'watchdog', key: 'worker_heartbeat_timeout_secs', access: 'inapplicable', scope: 'local', applicable_roles: ['service-daemon'] },
];

it('does not mount unsupported editors, and preserves an edit when filtered', async () => {
    const load = vi.fn(async (custom: boolean) => ({ data: { entries: custom ? entries.slice(0, 1) : entries } }));
    const unsupported = vi.fn(() => <span>never</span>);
    function Edit() {
        const [value, setValue] = useState('15');
        return <input aria-label="timeout" name="webrtc_ice_failed_timeout_secs" value={value} onChange={e => setValue(e.target.value)} />;
    }
    const client = new QueryClient();
    render(<MemoryRouter><QueryClientProvider client={client}>
        <SettingsExplorer scope="local" identity="test" editors={{ ice: Edit, watchdog: unsupported }} load={load} />
    </QueryClientProvider></MemoryRouter>);
    const group = await screen.findByRole('button', { name: /WebRTC timeouts/ });
    expect(screen.queryByText(/Worker heartbeat watchdog/)).toBeNull();
    expect(screen.queryByLabelText('timeout')).toBeNull();
    fireEvent.click(group);
    fireEvent.change(screen.getByLabelText('timeout'), { target: { value: '33' } });
    fireEvent.click(screen.getByRole('switch', { name: /other roles/ }));
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'heartbeat' } });
    expect(screen.getByText(/service-daemon/)).toBeVisible();
    expect(unsupported).not.toHaveBeenCalled();
    expect(screen.getByLabelText('timeout')).not.toBeVisible();
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('switch', { name: /Customized only/ }));
    await waitFor(() => expect(screen.getByLabelText('timeout')).toBeVisible());
    expect(screen.getByLabelText('timeout')).toHaveValue('33');
    expect(screen.queryByText(/service-daemon/)).toBeNull();
    expect(load).toHaveBeenCalledWith(true, expect.any(AbortSignal));
});

it('submits an explicit value even if equal to the default, then clears with null', async () => {
    const key = 'webrtc_ice_failed_timeout_secs';
    const load = async () => ({ [key]: { default: 15, override: null, invalid: false } });
    const save = vi.fn(async (values: Record<string, number | string | boolean | null>) =>
        ({ [key]: { default: 15, override: values[key], invalid: false } }));
    render(<QueryClientProvider client={new QueryClient()}>
        <OverrideGroup group="ice" scope="host" fields={[{ key, min: 1 }]} load={load} save={save} />
    </QueryClientProvider>);
    fireEvent.click(await screen.findByRole('combobox'));
    fireEvent.click(await screen.findByRole('option', { name: 'Custom' }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(save).toHaveBeenCalledWith({ [key]: 15 }));
    fireEvent.click(screen.getByRole('combobox'));
    fireEvent.click(await screen.findByRole('option', { name: 'Default (15)' }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(save).toHaveBeenLastCalledWith({ [key]: null }));
});

it('repairs damaged settings and rejects empty, out-of-range and unsafe integer inputs', () => {
    const fields = [{ key: 'timeout', min: 1 }];
    const view = { timeout: { invalid: true } };
    expect(changedValues(view, fields, { timeout: null }).values).toEqual({ timeout: null });
    for (const timeout of ['', '0', '9007199254740993', '-1', '0.5']) {
        expect(changedValues(view, fields, { timeout }).errors.has('timeout')).toBe(true);
    }
});

it('finds localized names and deferred overrides without mounting the unrelated editor', async () => {
    const group: Entry = {
        key: 'agent_data_policy.limits.memory.current_facts', group: 'agent-data',
        access: 'editable', origin: 'required', scope: 'signal', applicable_roles: ['default'],
    };
    const model: Entry = { ...group, key: 'request_options.enable_thinking', group: 'models', origin: 'deferred' };
    const editor = vi.fn(() => <span>Model settings</span>);
    const load = vi.fn(async (custom: boolean) => ({
        data: { entries: custom ? [{ ...model, origin: 'overridden' as const }] : [group, model] },
    }));
    render(<MemoryRouter><QueryClientProvider client={new QueryClient()}>
        <SettingsExplorer scope="local" identity="lookup" editors={{ 'agent-data': () => null, models: editor }} load={load} />
    </QueryClientProvider></MemoryRouter>);
    await screen.findByText(/request_options.enable_thinking/);
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'facts injected' } });
    expect(screen.getByText(group.key)).toBeVisible();
    expect(screen.queryByText(model.key)).toBeNull();
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('switch', { name: /Customized only/ }));
    expect(await screen.findByText(model.key)).toBeVisible();
    expect(screen.getByText('1 customized')).toBeVisible();
    expect(screen.queryByText(group.key)).toBeNull();
    expect(editor).not.toHaveBeenCalled();
    fireEvent.click(screen.getByText(model.key));
    expect(screen.getByText('Model settings')).toBeVisible();
});

it('allows read-only groups to open without making them editable', async () => {
    const rows: Entry[] = [
        ...entries,
        { ...entries[0], key: 'LADM_*', scope: 'platform', group: 'deployment', access: 'read_only', origin: 'required' },
    ];
    render(<MemoryRouter><QueryClientProvider client={new QueryClient()}>
        <SettingsExplorer scope="platform" identity="read" editors={{ ice: () => null, deployment: () => <p>Deploy at startup</p> }}
            load={async () => ({ data: { entries: rows } })} />
    </QueryClientProvider></MemoryRouter>);
    fireEvent.click(await screen.findByRole('button', { name: /Deployment and startup.*Read only/ }));
    expect(screen.getByText('Deploy at startup')).toBeVisible();
});

it('opens nested disclosures once per request, including after delayed rendering', async () => {
    const key = 'ice.enabled';
    const load = async () => ({ data: { entries: [{ ...entries[0], key }] } });
    const action = vi.fn();
    function Editor() {
        const [ready, setReady] = useState(false);
        return ready ? <>
            <input name="enabled" aria-label="other" />
            <button onClick={action}>Reveal</button>
            <Disclosure title="Outer"><Disclosure title="Inner">
                <input data-setting-key={key} aria-label="target" />
            </Disclosure></Disclosure>
        </> : <button onClick={() => setReady(true)}>Load</button>;
    }
    render(<MemoryRouter initialEntries={['/system/flags#' + key]}><QueryClientProvider client={new QueryClient()}>
        <SettingsExplorer scope="local" identity="test" editors={{ ice: Editor }} load={load} />
    </QueryClientProvider></MemoryRouter>);
    fireEvent.click(await screen.findByText('Load'));
    const input = screen.getByLabelText('target');
    await waitFor(() => expect(input).toHaveFocus());
    for (const title of ['Outer', 'Inner']) {
        expect(screen.getByRole('button', { name: title })).toHaveAttribute('aria-expanded', 'true');
    }
    const search = screen.getByRole('searchbox');
    search.focus();
    fireEvent.change(search, { target: { value: 'unknown' } });
    fireEvent.change(search, { target: { value: '' } });
    expect(search).toHaveFocus();
    fireEvent.click(screen.getByRole('button', { name: key }));
    expect(input).toHaveFocus();
    expect(action).not.toHaveBeenCalled();
});
