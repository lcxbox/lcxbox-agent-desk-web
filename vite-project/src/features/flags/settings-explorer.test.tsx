import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { MemoryRouter } from 'react-router-dom';
import { expect, it, vi } from 'vitest';
import { DEFAULT_DESK_USER_PREFERENCES, userPreferenceStorageKey } from '@/features/desk/desk-preferences';
import { readQueue } from './flat-source';
import type { Fields, Resolver, Value } from './flat-types';
import SettingsExplorer, { type Entry } from './settings-explorer';
import { OverrideGroup, changedValues } from './override-group';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
const entries: Entry[] = [
    { group: 'ice', key: 'webrtc_ice_failed_timeout_secs', access: 'editable', origin: 'overridden', scope: 'local', applicable_roles: ['default'] },
    { group: 'watchdog', key: 'worker_heartbeat_timeout_secs', access: 'inapplicable', scope: 'local', applicable_roles: ['service-daemon'] },
];

function mount(rows: Entry[], resolve: Resolver, hash = '') {
    const client = new QueryClient();
    const load = vi.fn(async (custom: boolean) => ({ data: { entries: custom
        ? rows.filter(row => ['overridden', 'deferred'].includes(row.origin!)).map(row => ({ ...row, origin: 'overridden' as const }))
        : rows } }));
    render(<MemoryRouter initialEntries={['/system/flags' + hash]}><QueryClientProvider client={client}>
        <SettingsExplorer scope="local" identity="test" resolve={resolve} load={load} />
    </QueryClientProvider></MemoryRouter>);
    return { load, client };
}

const browserRows: Entry[] = ['adaptiveQualityEnabled', 'adaptiveBitrateEnabled'].map(field =>
    ({ ...entries[0], group: 'controller', key: 'preferences.' + field, origin: 'required' }));

it('compares saved browser values with their fixed defaults and drops a restored row without losing other drafts', async () => {
    const key = userPreferenceStorageKey('standalone-owner')!;
    localStorage.setItem(key, JSON.stringify({ ...DEFAULT_DESK_USER_PREFERENCES, adaptiveQualityEnabled: false }));
    try {
        const readonly: Entry = { ...entries[0], key: 'deployment.readonly', access: 'read_only' };
        mount([...browserRows, readonly, { ...entries[0], origin: 'required' }], entry => ({
            id: entry.key, load: async () => ({ [entry.key]: { kind: 'text', value: 'old', save: vi.fn() } }),
        }));
        const only = screen.getByRole('checkbox', { name: /Customized only/ });
        fireEvent.change(await screen.findByRole('textbox'), { target: { value: 'pending' } });
        expect(await screen.findByRole('combobox', { name: 'Adaptive quality' })).toHaveTextContent('Off');
        expect(screen.getByRole('combobox', { name: 'Adaptive bitrate' })).toHaveTextContent('On');
        fireEvent.click(only);
        const field = await screen.findByRole('combobox', { name: 'Adaptive quality' });
        expect(screen.queryByRole('combobox', { name: 'Adaptive bitrate' })).toBeNull();
        expect(screen.queryByText('Read only')).toBeNull();
        expect(screen.queryByRole('textbox')).toBeNull();
        fireEvent.click(field);
        fireEvent.click(await screen.findByRole('option', { name: 'On' }));
        await waitFor(() => expect(screen.queryByRole('combobox')).toBeNull());
        expect(JSON.parse(localStorage.getItem(key)!)).toEqual(DEFAULT_DESK_USER_PREFERENCES);
        fireEvent.click(only);
        expect(await screen.findByRole('textbox')).toHaveValue('pending');
        expect(screen.getByRole('combobox', { name: 'Adaptive quality' })).toHaveTextContent('On');
        fireEvent.click(only);
        await waitFor(() => expect(screen.queryByRole('combobox')).toBeNull());
    } finally {
        localStorage.removeItem(key);
    }
});

it('isolates personal browser overrides by owner and refreshes the filtered rows on a storage event', async () => {
    const key = userPreferenceStorageKey('u:17')!;
    localStorage.setItem(key, JSON.stringify({ ...DEFAULT_DESK_USER_PREFERENCES, adaptiveBitrateEnabled: false }));
    const client = new QueryClient();
    const view = (user: number) => <MemoryRouter><QueryClientProvider client={client}>
        <SettingsExplorer identity={'personal:' + user} scope="personal" user={user}
            load={async custom => ({ data: { entries: custom ? [] : browserRows } })} resolve={vi.fn()} />
    </QueryClientProvider></MemoryRouter>;
    try {
        const page = render(view(17));
        fireEvent.click(screen.getByRole('checkbox', { name: /Customized only/ }));
        expect(await screen.findByRole('combobox')).toHaveAccessibleName('Adaptive bitrate');
        localStorage.removeItem(key);
        act(() => { window.dispatchEvent(new StorageEvent('storage', { key })); });
        await waitFor(() => expect(screen.queryByRole('combobox')).toBeNull());
        localStorage.setItem(key, JSON.stringify({ ...DEFAULT_DESK_USER_PREFERENCES, adaptiveQualityEnabled: false }));
        act(() => { window.dispatchEvent(new StorageEvent('storage', { key })); });
        expect(await screen.findByRole('combobox')).toHaveAccessibleName('Adaptive quality');
        page.rerender(view(18));
        expect(await screen.findByRole('combobox', { name: 'Adaptive quality' })).toHaveTextContent('On');
        fireEvent.click(screen.getByRole('checkbox', { name: /Customized only/ }));
        await waitFor(() => expect(screen.queryByRole('combobox')).toBeNull());
    } finally {
        localStorage.removeItem(key);
    }
});

it('refreshes the authorized customized catalog when a fixed value goes back to its default', async () => {
    const client = new QueryClient();
    let port = 9000;
    const key = 'system.port';
    const load = vi.fn(async (custom: boolean) => {
        const entry: Entry = { ...entries[0], key, group: 'system', origin: port === 8080 ? 'required' : 'overridden' };
        return { data: { entries: custom && port === 8080 ? [] : [entry] } };
    });
    render(<MemoryRouter><QueryClientProvider client={client}>
        <SettingsExplorer identity="local" scope="local" load={load} resolve={() => ({ id: 'host-system',
            load: async () => ({ [key]: { kind: 'number', value: port, save: async value => { port = Number(value); } } }),
        })} />
    </QueryClientProvider></MemoryRouter>);
    const only = screen.getByRole('checkbox', { name: /Customized only/ });
    fireEvent.click(only);
    const input = await screen.findByRole('spinbutton');
    fireEvent.change(input, { target: { value: '8080' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(screen.queryByRole('spinbutton')).toBeNull());
    expect(load.mock.calls.filter(([custom]) => custom)).toHaveLength(2);
    fireEvent.click(only);
    expect(await screen.findByRole('spinbutton')).toHaveValue(8080);
});

it('renders only matching rows, preserves drafts and never resolves inaccessible settings', async () => {
    const save = vi.fn();
    const resolve = vi.fn<Resolver>(entry => ({ id: entry.group, load: async () => ({
        [entry.key]: { kind: 'number', min: 1, value: 15, save },
    }) }));
    const { load } = mount(entries, resolve);
    const input = await screen.findByRole('spinbutton');
    expect(screen.queryByText(/service-daemon/)).toBeNull();
    expect(screen.queryByRole('button', { name: /WebRTC timeouts/ })).toBeNull();
    fireEvent.change(input, { target: { value: '33' } });
    fireEvent.click(screen.getByRole('checkbox', { name: /other roles/ }));
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'heartbeat' } });
    expect(screen.getByText(/service-daemon/)).toBeVisible();
    expect(resolve.mock.calls.every(([entry]) => entry.access === 'editable')).toBe(true);
    expect(screen.queryByRole('spinbutton')).toBeNull();
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('checkbox', { name: /Customized only/ }));
    expect(await screen.findByRole('spinbutton')).toHaveValue(33);
    expect(screen.queryByText(/service-daemon/)).toBeNull();
    expect(load).toHaveBeenCalledWith(true, expect.any(AbortSignal));
    fireEvent.keyDown(screen.getByRole('spinbutton'), { key: 'Escape' });
    expect(screen.getByRole('spinbutton')).toHaveValue(15);
    expect(save).not.toHaveBeenCalled();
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

it('finds localized names and deferred overrides without fetching the unrelated value', async () => {
    const group: Entry = {
        key: 'agent_data_policy.limits.memory.current_summaries', group: 'agent-data',
        access: 'editable', origin: 'required', scope: 'signal', applicable_roles: ['default'],
    };
    const model: Entry = { ...group, key: 'request_options.enable_thinking', group: 'models', origin: 'deferred' };
    const load = vi.fn(async (): Promise<Fields> => ({ [model.key]: { kind: 'select', value: true } }));
    mount([group, model], entry => ({ id: entry.key, load, manual: true }));
    await screen.findByText(model.key);
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'summaries injected' } });
    expect(screen.getByText(group.key)).toBeVisible();
    expect(screen.queryByText(model.key)).toBeNull();
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('checkbox', { name: /Customized only/ }));
    expect(await screen.findByText(model.key)).toBeVisible();
    expect(screen.queryByText(group.key)).toBeNull();
    expect(load).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Load' }));
    expect(await screen.findByRole('combobox')).toBeDisabled();
    expect(load).toHaveBeenCalledTimes(1);
});

it('shows deployment instructions inline without requesting read-only values', async () => {
    const resolve = vi.fn();
    mount([{ ...entries[0], key: 'LADM_*', scope: 'platform', group: 'deployment', access: 'read_only', origin: 'required' }], resolve);
    expect(await screen.findByText('Read only')).toBeVisible();
    expect(screen.getByText(/LADM_\*/, { selector: 'p' })).toBeVisible();
    expect(resolve).not.toHaveBeenCalled();
});

it('focuses a delayed deep-linked control once, deduplicates the read and validates edits', async () => {
    const key = 'ice.enabled';
    const save = vi.fn();
    const load = vi.fn(async (): Promise<Fields> => ({
        [entries[0].key]: { kind: 'text', value: 'other', save },
        [key]: { kind: 'number', min: 1, max: 60, value: 5, defaultLabel: 'Default', save },
    }));
    mount([entries[0], { ...entries[0], key }], () => ({ id: 'one', load }), '#' + key);
    const input = await screen.findByRole('spinbutton');
    await waitFor(() => expect(input).toHaveFocus());
    expect(load).toHaveBeenCalledTimes(1);
    const search = screen.getByRole('searchbox');
    search.focus();
    fireEvent.change(search, { target: { value: 'unknown' } });
    fireEvent.change(search, { target: { value: '' } });
    expect(search).toHaveFocus();
    const control = screen.getByRole('spinbutton');
    fireEvent.change(control, { target: { value: '61' } });
    fireEvent.keyDown(control, { key: 'Enter' });
    expect(save).not.toHaveBeenCalled();
    fireEvent.change(control, { target: { value: '6' } });
    fireEvent.keyDown(control, { key: 'Enter' });
    await waitFor(() => expect(save).toHaveBeenCalledWith(6, expect.any(Function)));
});

it('saves explicit defaults and resets by selection without a separate save action', async () => {
    let value: Value = null;
    const save = vi.fn(async (next: Value) => { value = next; });
    mount([entries[0]], () => ({ id: 'boolean', load: async () => ({
        [entries[0].key]: { kind: 'select', value, defaultLabel: 'Default (On)', save },
    }) }));
    for (const [name, expected] of [['On', true], ['Off', false], ['Default (On)', null]] as const) {
        const input = await screen.findByRole('combobox');
        await waitFor(() => expect(input).toBeEnabled());
        fireEvent.click(input);
        fireEvent.click(await screen.findByRole('option', { name }));
        await waitFor(() => expect(save).toHaveBeenLastCalledWith(expected, expect.any(Function)));
    }
});

it('prevents a password draft from being submitted to a changed target', async () => {
    let scope = 'a';
    const save = vi.fn();
    const { client } = mount([entries[0]], () => ({ id: 'secret', load: async () => ({
        [entries[0].key]: { kind: 'password', value: null, label: 'Token', draftScope: scope, configured: true, save },
    }) }));
    const input = await screen.findByLabelText('Token');
    expect(input).toHaveValue('');
    fireEvent.change(input, { target: { value: 'draft' } });
    scope = 'b';
    await client.invalidateQueries({ queryKey: ['flat-settings'] });
    expect(await screen.findByRole('alert')).toHaveTextContent('Discard your draft');
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(save).not.toHaveBeenCalled();
});

it('requires a target and isolates drafts and writes between objects', async () => {
    const first = vi.fn(), second = vi.fn();
    mount([entries[0]], () => ({ id: 'objects', load: async () => ({
        [entries[0].key]: { kind: 'text', value: null, objects: [
            { id: '1', label: 'Provider A', field: { kind: 'text', value: 'one', save: first } },
            { id: '2', label: 'Provider B', field: { kind: 'text', value: 'two', save: second } },
        ] },
    }) }));
    const picker = await screen.findByRole('combobox');
    expect(screen.queryByRole('textbox')).toBeNull();
    fireEvent.click(picker);
    fireEvent.click(await screen.findByRole('option', { name: 'Provider A' }));
    const input = screen.getByRole('textbox');
    fireEvent.change(input, { target: { value: 'unsaved' } });
    expect(picker).toBeDisabled();
    fireEvent.keyDown(input, { key: 'Escape' });
    fireEvent.click(picker);
    fireEvent.click(await screen.findByRole('option', { name: 'Provider B' }));
    const next = screen.getByRole('textbox');
    expect(next).toHaveValue('two');
    fireEvent.change(next, { target: { value: 'edited' } });
    fireEvent.keyDown(next, { key: 'Enter' });
    await waitFor(() => expect(second).toHaveBeenCalledWith('edited', expect.any(Function)));
    expect(first).not.toHaveBeenCalled();
});

it('keeps list booleans typed and cancels a risky write without losing the draft', async () => {
    const save = vi.fn();
    mount([entries[0]], () => ({ id: 'list', load: async () => ({
        [entries[0].key]: { kind: 'list', fixed: true, value: [{ active: true, name: 'A' }],
            columns: [{ kind: 'select', name: 'active', label: 'Active', required: true },
                { kind: 'text', name: 'name', label: 'Name', required: true }],
            confirm: 'Apply policy', save },
    }) }));
    fireEvent.click(await screen.findByRole('button', { name: 'Edit' }));
    fireEvent.click(screen.getByRole('combobox'));
    fireEvent.click(await screen.findByRole('option', { name: 'Off' }));
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(await screen.findByText('Apply policy')).toBeVisible();
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    await waitFor(() => expect(screen.getByRole('button', { name: 'Save' })).toBeEnabled());
    expect(save).not.toHaveBeenCalled();
    expect(screen.getByRole('combobox')).toHaveTextContent('Off');
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Save' }));
    await waitFor(() => expect(save).toHaveBeenCalledWith([{ active: false, name: 'A' }], expect.any(Function)));
});

it('retains failed multiline edits, then blocks a stale retry after reading the changed value', async () => {
    let text = 'initial';
    const save = vi.fn().mockRejectedValue(new Error('sensitive server details'));
    mount([entries[0]], () => ({ id: 'multi', load: async () => ({
        [entries[0].key]: { kind: 'textarea', value: text, save },
    }) }));
    const input = await screen.findByRole('textbox');
    fireEvent.change(input, { target: { value: 'my draft' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(save).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: 'Enter', ctrlKey: true });
    expect(await screen.findByRole('alert')).not.toHaveTextContent('sensitive');
    expect(input).toHaveValue('my draft');
    text = 'changed elsewhere';
    fireEvent.click(screen.getByRole('button', { name: 'Reload value' }));
    await waitFor(() => expect(screen.getByRole('alert')).toHaveTextContent('Discard your draft'));
    fireEvent.keyDown(input, { key: 'Enter', ctrlKey: true });
    expect(save).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(input, { key: 'Escape' });
    expect(input).toHaveValue('changed elsewhere');
});

it('limits simultaneous reads and skips queued work when the scope is cancelled', async () => {
    const run = readQueue(4);
    const scope = new AbortController();
    let release!: () => void;
    const gate = new Promise<void>(done => { release = done; });
    const load = vi.fn(async () => { await gate; return {}; });
    const jobs = Array.from({ length: 8 }, (_, i) => run({ id: String(i), load }, scope.signal));
    expect(load).toHaveBeenCalledTimes(4);
    scope.abort();
    release();
    const done = await Promise.allSettled(jobs);
    expect(done.filter(item => item.status === 'rejected')).toHaveLength(4);
    expect(load).toHaveBeenCalledTimes(4);
});

it('only fetches the visible source on first paint and leaves manual sources untouched', async () => {
    const observers: IntersectionObserverCallback[] = [];
    const seen = vi.fn();
    vi.stubGlobal('IntersectionObserver', class {
        constructor(callback: IntersectionObserverCallback) { observers.push(callback); }
        observe = seen;
        disconnect = vi.fn();
    });
    try {
        const rows = ['one', 'two', 'three', 'four'].map((key, i) => ({ ...entries[0], key, group: ['first', 'first', 'last', 'manual'][i] }));
        const load = vi.fn(async () => ({}));
        const { load: catalog } = mount(rows, entry => ({ id: entry.group, manual: entry.group === 'manual', load }));
        await waitFor(() => expect(seen).toHaveBeenCalledTimes(2));
        expect(catalog).toHaveBeenCalledTimes(1);
        expect(load).not.toHaveBeenCalled();
        act(() => observers[0]([{ isIntersecting: true } as IntersectionObserverEntry], {} as IntersectionObserver));
        await waitFor(() => expect(load).toHaveBeenCalledTimes(1));
        expect(screen.getByRole('button', { name: 'Load' })).toBeVisible();
    } finally {
        vi.unstubAllGlobals();
    }
});

it('never transfers an editable value or draft into another organization with read-only access', async () => {
    const client = new QueryClient();
    const save = vi.fn();
    const row = (org: number, access: Entry['access']) =>
        <MemoryRouter><QueryClientProvider client={client}>
            <SettingsExplorer scope="organization" identity={'org:' + org} org={org}
                load={async () => ({ data: { entries: [{ ...entries[0], key: 'ai_platform_fallback', access }] } })}
                resolve={() => ({ id: 'org-field', load: async () => ({ ai_platform_fallback: { kind: 'text', value: 'original', save } }) })}
                readOnly={(_, ctx) => ({ id: 'org-field', load: async () => ({ ai_platform_fallback: { kind: 'text', value: 'org ' + ctx.org, save } }) })} />
        </QueryClientProvider></MemoryRouter>;
    const view = render(row(5, 'editable'));
    fireEvent.change(await screen.findByRole('textbox'), { target: { value: 'draft' } });
    view.rerender(row(9, 'read_only'));
    const field = await screen.findByRole('textbox');
    expect(field).toHaveValue('org 9');
    expect(field).toBeDisabled();
    expect(screen.queryByDisplayValue('draft')).toBeNull();
    expect(save).not.toHaveBeenCalled();
});

it('groups namespaces across sources and excludes unrelated rows and empty headings when filtered', async () => {
    const rows: Entry[] = [
        { ...entries[0], group: 'security', key: 'security.allow_terminal' },
        { ...entries[0], group: 'security', key: 'config.device_codes.length' },
        { ...entries[0], group: 'security', key: 'config.security.enforce_public_tls', origin: 'required' },
        { ...entries[0], group: 'security', key: 'security.approval_timeout', access: 'read_only', origin: 'required' },
        { ...entries[0], group: 'outbound', key: 'system.manager_enabled' },
        { ...entries[0], group: 'system', key: 'system.port' },
        { ...entries[0], group: 'billing-timing', key: 'billing.settle_lag_minutes' },
        { ...entries[0], group: 'billing-currency', key: 'billing.currency' },
        entries[0], entries[1],
    ];
    mount(rows, entry => ({ id: entry.key, load: async () => ({ [entry.key]: { kind: 'text', value: '', save: vi.fn() } }) }));
    const keys = (name: string) => Array.from(document.querySelectorAll(
        '[data-settings-module="' + name + '"] [data-setting-key]'), el => el.getAttribute('data-setting-key'));
    await screen.findByRole('heading', { name: /Security and permissions security/ });
    expect(keys('security')).toEqual(['security.allow_terminal', 'config.security.enforce_public_tls', 'security.approval_timeout']);
    expect(keys('device_codes')).toEqual(['config.device_codes.length']);
    expect(keys('system')).toEqual(['system.manager_enabled', 'system.port']);
    expect(keys('billing')).toEqual(['billing.settle_lag_minutes', 'billing.currency']);
    expect(keys('ice')).toEqual([entries[0].key]);
    expect(screen.queryByRole('heading', { name: /watchdog/ })).toBeNull();
    const search = screen.getByRole('searchbox');
    fireEvent.change(search, { target: { value: 'outbound' } });
    expect(keys('system')).toEqual(['system.manager_enabled']);
    fireEvent.change(search, { target: { value: 'security' } });
    expect(screen.getAllByRole('heading', { level: 2 })).toHaveLength(1);
    expect(keys('security')).toHaveLength(3);
    fireEvent.click(screen.getByRole('checkbox', { name: /Customized only/ }));
    await waitFor(() => expect(keys('security')).toEqual(['security.allow_terminal']));
    fireEvent.change(search, { target: { value: 'config.security.enforce_public_tls' } });
    expect(screen.queryByRole('heading', { level: 2 })).toBeNull();
});

it('shares one read and one write guard between namespaces using the same endpoint', async () => {
    const rows = [
        { ...entries[0], key: 'system.port', group: 'system' },
        { ...entries[0], key: 'desk.display_name', group: 'system' },
    ];
    let finish!: () => void;
    const save = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
    const load = vi.fn(async (): Promise<Fields> => ({
        'system.port': { kind: 'number', value: 8080, save },
        'desk.display_name': { kind: 'text', value: 'Office', save },
    }));
    mount(rows, () => ({ id: 'shared', load }));
    const port = await screen.findByRole('spinbutton');
    const name = await screen.findByRole('textbox');
    expect(port.closest('section')).not.toBe(name.closest('section'));
    expect(load).toHaveBeenCalledTimes(1);
    fireEvent.change(name, { target: { value: 'Pending' } });
    fireEvent.change(port, { target: { value: '8090' } });
    fireEvent.keyDown(port, { key: 'Enter' });
    await waitFor(() => expect(name).toBeDisabled());
    expect(save).toHaveBeenCalledTimes(1);
    await act(async () => finish());
    await waitFor(() => expect(name).toBeEnabled());
    expect(name).toHaveValue('Pending');
    expect(load).toHaveBeenCalledTimes(2);
});

it('steps numeric drafts within bounds and keeps focus for Enter or Escape', async () => {
    const save = vi.fn();
    mount([entries[0]], () => ({ id: 'decimal', load: async () => ({
        [entries[0].key]: { kind: 'number', label: 'Budget', value: 0.25, min: 0.25, max: 0.75, step: 0.25, save },
    }) }));
    const input = await screen.findByRole('spinbutton', { name: 'Budget' });
    const up = screen.getByRole('button', { name: 'Increase Budget' });
    const down = screen.getByRole('button', { name: 'Decrease Budget' });
    expect(down).toBeDisabled();
    fireEvent.click(up);
    expect(input).toHaveValue(0.5);
    expect(input).toHaveFocus();
    fireEvent.click(up);
    expect(up).toBeDisabled();
    expect(input).toHaveValue(0.75);
    fireEvent.click(down);
    expect(input).toHaveValue(0.5);
    fireEvent.keyDown(input, { key: 'Escape' });
    expect(input).toHaveValue(0.25);
    expect(save).not.toHaveBeenCalled();
    fireEvent.click(up);
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(save).toHaveBeenCalledWith(0.5, expect.any(Function)));
});

it('steps list numbers independently and disables both arrows on a read-only column', async () => {
    const save = vi.fn();
    mount([entries[0]], () => ({ id: 'list-numbers', load: async () => ({
        [entries[0].key]: { kind: 'list', fixed: true, value: [{ amount: 1, limit: 5 }],
            columns: [
                { kind: 'number', name: 'amount', label: 'Amount', min: 0, step: 0.001 },
                { kind: 'number', name: 'limit', label: 'Limit', readOnly: true },
            ], save },
    }) }));
    fireEvent.click(await screen.findByRole('button', { name: 'Edit' }));
    expect(screen.getByRole('button', { name: 'Increase Limit' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Decrease Limit' })).toBeDisabled();
    fireEvent.click(screen.getByRole('button', { name: 'Decrease Amount' }));
    expect(screen.getByRole('spinbutton', { name: 'Amount' })).toHaveValue(0.999);
    expect(save).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(save).toHaveBeenCalledWith([{ amount: 0.999, limit: 5 }], expect.any(Function)));
});

it('invalidates a flat gateway draft after a same-content profile switch changes active_profile_id', async () => {
    let activeProfileId = 'profile-a';
    let profilesRevision = '1';
    const save = vi.fn();
    const { client } = mount(
        [
            { group: 'gateway', key: 'ai_gateway.model', access: 'editable', origin: 'overridden' },
            { group: 'gateway', key: 'ai_gateway_profiles.profiles', access: 'read_only', origin: 'overridden' },
        ],
        () => ({
            id: 'ai_gateway',
            load: async () => ({
                'ai_gateway.model': {
                    kind: 'text',
                    value: 'same-model',
                    draftScope: ['4', '5', '6', profilesRevision, activeProfileId].join(':'),
                    save,
                },
            }),
        }),
    );
    expect(await screen.findByText('Saved main AI gateway profiles')).toBeInTheDocument();
    const input = await screen.findByDisplayValue('same-model');
    fireEvent.change(input, { target: { value: 'stale-draft-model' } });

    activeProfileId = 'profile-b';
    profilesRevision = '2';
    await client.invalidateQueries({ queryKey: ['flat-settings'] });
    expect(await screen.findByRole('alert')).toHaveTextContent('Discard your draft');
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(save).not.toHaveBeenCalled();
});
