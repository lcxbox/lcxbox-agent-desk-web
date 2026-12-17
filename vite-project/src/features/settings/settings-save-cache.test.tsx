import { createMemoryRouter, RouterProvider } from 'react-router-dom'
import HostFlags from '../flags/host-flags'
import { DesktopPreferences, TerminalPreferences } from './host-preferences'
import { SignalTokenSettings } from './signal-token-settings'
import { selectOption } from '@/test-utils/select-option'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ComponentType } from 'react'
import type { AxiosResponse } from 'axios'
import { axiosInstance } from '@/lib/kubb-client'
import { LogSettings } from './log-settings'
import { TurnClientSettingsPage } from './turn-client-settings'
import { AiPolicySettings } from './ai-policy-settings'
import { SystemSettings } from './system-settings'
import { DeskConnectionSettings } from './desk-connection-settings'
import { TurnSettings } from './turn-settings'

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then((m) => m.reactI18nextMock()))
const h = vi.hoisted(() => ({ toast: vi.fn(), confirm: vi.fn(async () => true) }))
vi.mock('@/hooks/use-toast', () => ({ useToast: () => ({ toast: h.toast }) }))
vi.mock('@/components/confirm-dialog', () => ({ useConfirm: () => ({ confirm: h.confirm, dialog: null }) }))
vi.mock('./file-recovery-settings', () => ({ FileRecoverySettings: () => null }))
vi.mock('./computer-use-application-policy', () => ({ ComputerUseApplicationPolicySettings: () => null }))
vi.mock('./computer-use-communication-policy', () => ({ ComputerUseCommunicationPolicySettings: () => null }))
vi.mock('./computer-use-switches', () => ({ ComputerUseSwitchesSettings: () => null }))
vi.mock('./manager-link-banner', () => ({ ManagerLinkBanner: () => null }))
vi.mock('./remote-signaling-link-banner', () => ({ RemoteSignalingLinkBanner: () => null }))
vi.mock('./backend-diagnostics-card', () => ({ BackendDiagnosticsCard: () => null }))
vi.mock('./turn-runtime-status', () => ({ TurnRuntimeStatus: () => null }))
vi.mock('@/features/layout/service-install-dialog', () => ({ ServiceInstallDialog: () => null }))
vi.mock('@/features/layout/service-uninstall-dialog', () => ({ ServiceUninstallDialog: () => null }))

type Snapshot = Record<string, unknown>
type Scenario = {
    name: string
    component: ComponentType
    url: string
    edit: () => void
    assertSaved: () => void
    patch: Snapshot
    saveIndex?: number
}

const url = (section = '') => `/api/desk/settings${section ? `/${section}` : ''}`
const change = (label: string, value: string) => fireEvent.change(screen.getByLabelText(label), { target: { value } })
const scenarios: Scenario[] = [
    {
        name: 'log settings', component: LogSettings, url: url('log'),
        edit: () => change('Log Retention Days', '14'),
        assertSaved: () => expect(screen.getByLabelText('Log Retention Days')).toHaveValue(14),
        patch: { log_retention_days: 14 },
    },
    {
        name: 'TURN client settings', component: TurnClientSettingsPage, url: url('turn-client'),
        edit: () => {
            fireEvent.keyDown(screen.getByRole('combobox'), { key: 'ArrowDown' })
            fireEvent.click(screen.getByRole('option', { name: 'STUN (P2P)' }))
        },
        assertSaved: () => expect(screen.getByRole('combobox')).toHaveTextContent('STUN (P2P)'),
        patch: { traversal_mode: 'stun' },
    },
    {
        name: 'AI execution policy', component: AiPolicySettings, url: url('ai-policy'),
        edit: () => change('Concurrent command limit', '9'),
        assertSaved: () => expect(screen.getByLabelText('Concurrent command limit')).toHaveValue(9),
        patch: { max_concurrent_executions: 9 },
    },
    {
        name: 'evidence collection policy', component: AiPolicySettings, url: url('collection-policy'), saveIndex: 1,
        edit: () => fireEvent.click(screen.getByRole('switch', { name: 'Allow container logs and raw details' })),
        assertSaved: () => expect(screen.getByRole('switch', { name: 'Allow container logs and raw details' })).toBeChecked(),
        patch: { allow_logs: true },
    },
    {
        name: 'system settings', component: SystemSettings, url: url(),
        edit: () => change('Port number (takes effect after restart)', '8181'),
        assertSaved: () => expect(screen.getByLabelText('Port number (takes effect after restart)')).toHaveValue(8181),
        patch: { port: 8181 },
    },
    {
        name: 'desk connection settings', component: DeskConnectionSettings, url: url('outbound'),
        edit: () => change('Remote Signaling Server URL', 'ws://signal.example/api/desk/signaling'),
        assertSaved: () => expect(screen.getByLabelText('Remote Signaling Server URL')).toHaveValue('ws://signal.example/api/desk/signaling'),
        patch: { signaling_url: 'ws://signal.example/api/desk/signaling' },
    },
    {
        name: 'TURN server settings', component: TurnSettings, url: url('turn'),
        edit: () => change('Realm', 'updated.example'),
        assertSaved: () => expect(screen.getByLabelText('Realm')).toHaveValue('updated.example'),
        patch: { realm: 'updated.example' },
    },
]

let client: QueryClient
let saved: Record<string, Snapshot>
let writes: { url: string; data: Snapshot }[]
let pendingWrite: Promise<void> | undefined
let rejectWrite: boolean
let rejectRefresh: boolean
let readsAfterWrite: Promise<void> | undefined
let probes: Snapshot[]
let probeResponse: Promise<Snapshot> | undefined
let request: ReturnType<typeof vi.spyOn>

beforeEach(() => {
    client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity }, mutations: { retry: false } } })
    saved = {
        ["/api/server_info"]: {startup_mode:"default",platform:"linux"},
        [url()]: { port: 8081, enable_ipv6: true, auto_start: false, listen_addr_ipv4: '0.0.0.0', listen_addr_ipv6: '::', host_access_indicator_enabled: true, display_name: null, auto_start_supported: true },
        [url('outbound')]: { manager_enabled: true, require_secure_signaling: true, signaling_revision: "boot:0", manager_revision: "boot:0", manager_token_configured: false, signaling_token_configured: false },
        [url('log')]: { log_level: 'info', traceback: true, log_retention_days: 7, log_cleanup_threshold_percent: 90, log_cleanup_interval_hours: 12 },
        [url('turn-client')]: { traversal_mode: 'turn' },
        [url('ai-policy')]: { exec_enabled: true, max_concurrent_executions: 4, max_command_runtime_seconds: 600, exec_pty_enabled: true, interactive_elevation_enabled: false, exec_pty_supported: true, interactive_elevation_supported: false },
        [url('collection-policy')]: { allow_logs: false, allow_screen: true },
        [url('ai-agent')]: { enabled: true, revision: '1' },
        [url('turn')]: { realm: 'initial.example', enable_turn: true, interfaces: [{ transport: 'udp', listen: '0.0.0.0:3478', external: '127.0.0.1:3478' }], relay_min_port: 50000, relay_max_port: 50050 },
    }
    writes = []
    probes = []
    probeResponse = undefined
    pendingWrite = undefined
    rejectWrite = false
    rejectRefresh = false
    readsAfterWrite = undefined
    h.toast.mockClear()
    h.confirm.mockClear()
    // Exercise the real generated query and mutation hooks against a fake server.
    request = vi.spyOn(axiosInstance, 'request').mockImplementation(async (config) => {
        const path = config.url!
        if (path === '/api/connection/verify') {
            probes.push(config.data as Snapshot)
            return { data: { success: true, data: await probeResponse ?? {} } } as AxiosResponse
        }
        if (config.method === 'POST' || config.method === 'PATCH') {
            if (rejectWrite) throw new Error('save failed')
            const data = config.data as Snapshot
            writes.push({ url: path, data })
            if (pendingWrite) await pendingWrite
            if (path === '/api/desk/settings/turn/regenerate-secret') {
                saved[url('turn')].realm = 'refreshed.example'
            } else if (path === url('outbound')) {
                const signaling = data.signaling as Snapshot | undefined
                if (signaling) saved[path] = { ...saved[path], signaling_url: signaling.url, signaling_revision: 'signal:1' }
                if (data.manager) saved[path] = { ...saved[path], manager_enabled: data.manager_enabled, manager_revision: 'manager:' + writes.length }
            } else if (path === '/api/desk/telemetry/consent') {
                saved['/api/desk/telemetry/status'] = { needed: false, consented: data.consent }
            } else {
                saved[path] = { ...saved[path], ...data }
            }
            return { data: {success: true, data: structuredClone(saved[path])} } as AxiosResponse
        }
        const snapshot = path === url('signal-token') ? 'single-view-secret' : structuredClone(saved[path] ?? {})
        if (rejectRefresh && writes.some((write) => write.url === path)) throw new Error('refresh failed')
        if (readsAfterWrite && writes.some((write) => write.url === path)) await readsAfterWrite
        return { data: { success: true, data: snapshot } } as AxiosResponse
    })
})

afterEach(() => {
    client.clear()
    request.mockRestore()
})

function mount(Component: ComponentType) {
    return render(<QueryClientProvider client={client}><Component /></QueryClientProvider>)
}

function saveButton(scenario: Scenario) {
    return screen.getAllByRole('button', { name: /^Save(?: Settings)?$/ })[scenario.saveIndex ?? 0]
}

describe.each(scenarios)('$name cache after saving', (scenario) => {
    it('returns to the page with the saved configuration and preserves unrelated fields', async () => {
        const view = mount(scenario.component)
        await screen.findAllByRole('button', { name: /^Save(?: Settings)?$/ })
        scenario.edit()
        fireEvent.click(saveButton(scenario))
        await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({ title: 'Success' })))
        expect(client.getQueryData([{ url: scenario.url }])).toMatchObject({ data: scenario.patch })
        expect(writes).toHaveLength(1)
        if ([url(), url('log'), url('turn')].includes(scenario.url)) expect(writes[0].data).toEqual(scenario.patch)
        if (scenario.url === url('outbound')) expect(writes[0].data).toEqual({ signaling: { expected_revision: 'boot:0', url: scenario.patch.signaling_url } })
        view.unmount()
        mount(scenario.component)
        await waitFor(scenario.assertSaved)
    })

    it('keeps saving disabled until the saved snapshot is refreshed', async () => {
        mount(scenario.component)
        await screen.findAllByRole('button', { name: /^Save(?: Settings)?$/ })
        scenario.edit()
        let finishRead!: () => void
        readsAfterWrite = new Promise((resolve) => { finishRead = resolve })
        fireEvent.click(saveButton(scenario))
        await waitFor(() => expect(writes).toHaveLength(1))
        expect(saveButton(scenario)).toBeDisabled()
        fireEvent.click(saveButton(scenario))
        expect(writes).toHaveLength(1)
        expect(h.toast).not.toHaveBeenCalled()
        await act(async () => { finishRead() })
        await waitFor(() => expect(saveButton(scenario)).toBeEnabled())
        expect(client.getQueryData([{ url: scenario.url }])).toMatchObject({ data: scenario.patch })
    })

    it('preserves the draft and existing cache when saving fails', async () => {
        mount(scenario.component)
        await screen.findAllByRole('button', { name: /^Save(?: Settings)?$/ })
        const previous = client.getQueryData([{ url: scenario.url }])
        scenario.edit()
        rejectWrite = true
        fireEvent.click(saveButton(scenario))
        await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({ variant: 'destructive' })))
        expect(client.getQueryData([{ url: scenario.url }])).toEqual(previous)
        scenario.assertSaved()
        expect(writes).toHaveLength(0)
    })

    it('reports a failed refresh separately from a successful save', async () => {
        mount(scenario.component)
        await screen.findAllByRole('button', { name: /^Save(?: Settings)?$/ })
        scenario.edit()
        rejectRefresh = true
        fireEvent.click(saveButton(scenario))
        await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({
            description: 'Settings were saved, but refreshing the configuration failed. Reload the page to confirm the saved values.',
        })))
        expect(saved[scenario.url]).toMatchObject(scenario.patch)
        scenario.assertSaved()
        expect(saveButton(scenario)).toBeEnabled()
        expect(writes).toHaveLength(1)
    })
})

it('keeps the log cleanup number fields focused while a value is typed', async () => {
    mount(LogSettings)
    for (const label of ['Log Retention Days', 'Disk Threshold (%)', 'Cleanup Interval (Hours)']) {
        const field = await screen.findByLabelText(label)
        field.focus()
        for (const value of ['1', '12']) {
            change(label, value)
            expect(screen.getByLabelText(label)).toBe(field)
            expect(document.activeElement).toBe(field)
        }
        expect(field).toHaveValue(12)
    }
})

it('updates an untouched form when a fresh query replaces a cached snapshot', async () => {
    client.setDefaultOptions({ queries: { retry: false, staleTime: 0 } })
    client.setQueryData([{ url: url('log') }], { success: true, data: { ...saved[url('log')] } })
    saved[url('log')].log_retention_days = 30
    mount(LogSettings)
    await waitFor(() => expect(screen.getByLabelText('Log Retention Days')).toHaveValue(30))
})

it('does not replace edits made while a saved snapshot is being refreshed', async () => {
    mount(LogSettings)
    await screen.findByLabelText('Log Retention Days')
    change('Log Retention Days', '14')
    let finishRead!: () => void
    readsAfterWrite = new Promise((resolve) => { finishRead = resolve })
    fireEvent.click(screen.getByRole('button', { name: 'Save Settings' }))
    await waitFor(() => expect(writes).toHaveLength(1))
    change('Log Retention Days', '21')
    await act(async () => { finishRead() })
    await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({ title: 'Success' })))
    expect(screen.getByLabelText('Log Retention Days')).toHaveValue(21)
    expect(client.getQueryData([{ url: url('log') }])).toMatchObject({ data: { log_retention_days: 14 } })
})

it('refreshes the configuration cache after rotating the TURN secret', async () => {
    mount(TurnSettings)
    fireEvent.click(await screen.findByRole('button', { name: 'Regenerate TURN Secret' }))
    fireEvent.click(await screen.findByRole('button', { name: 'Confirm' }))
    await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({ title: 'Success' })))
    expect(client.getQueryData([{ url: url('turn') }])).toMatchObject({ data: { realm: 'refreshed.example' } })
    change('Realm', 'after-rotation.example')
    fireEvent.click(screen.getByRole('button', { name: 'Save Settings' }))
    await waitFor(() => expect(writes).toHaveLength(2))
    expect(writes[1].data).toEqual({ realm: 'after-rotation.example' })
})

it('saves explicit off and then clears the Manager override without round-tripping credentials', async () => {
    const path = url('outbound')
    saved[path] = { ...saved[path], manager_enabled: null, manager_token_configured: true }
    mount(DeskConnectionSettings)
    const trigger = () => screen.getByRole('combobox', {name:'Enable manager connection'})
    await screen.findByRole('combobox', {name:'Enable manager connection'})
    expect(trigger()).toHaveTextContent('Default')
    await selectOption(trigger(), 'Off')
    fireEvent.click(screen.getByRole('button', {name:'Save Settings'}))
    await waitFor(() => expect(h.toast).toHaveBeenCalledTimes(1))
    expect(writes[0].data).toEqual({ manager: {expected_revision:'boot:0'}, manager_enabled:false })
    await selectOption(trigger(), /^Default/)
    fireEvent.click(screen.getByRole('button', {name:'Save Settings'}))
    await waitFor(() => expect(h.toast).toHaveBeenCalledTimes(2))
    expect(writes[1].data).toEqual({ manager: {expected_revision:'manager:1'}, manager_enabled:null })
    expect(trigger()).toHaveTextContent('Default')
})

it.each(['windows', 'linux'])('leaves %s startup state untouched when clearing an explicit choice', async platform => {
    saved['/api/server_info'] = { startup_mode: 'default', platform }
    mount(SystemSettings)
    const trigger = await screen.findByRole('combobox', {name: 'Auto-Start at Login'})
    await selectOption(trigger, /^Default/)
    fireEvent.click(screen.getByRole('button', {name:'Save Settings'}))
    await waitFor(() => expect(writes[0]?.data).toEqual({auto_start:null}))
})

it('uses a direct switch for macOS system-managed startup', async () => {
    saved['/api/server_info'] = { startup_mode: 'default', platform: 'macos', server_binary_available: true }
    saved[url()].system_managed_start = true
    mount(SystemSettings)
    const toggle = await screen.findByRole('switch', { name: 'Auto-Start at Login' })
    expect(screen.queryByRole('combobox', { name: 'Auto-Start at Login' })).toBeNull()
    fireEvent.click(toggle)
    fireEvent.click(screen.getByRole('button', {name:'Save Settings'}))
    await waitFor(() => expect(writes[0]?.data).toEqual({ auto_start: true }))
})

it('allows a first telemetry decision to be a refusal', async () => {
    saved['/api/desk/telemetry/status'] = { needed:true, consented:null }
    mount(SystemSettings)
    fireEvent.click(await screen.findByRole('button', { name: 'Decline' }))
    await waitFor(() => expect(writes[0]?.data).toEqual({consent:false}))
    await waitFor(() => expect(screen.queryByRole('button', {name:'Decline'})).not.toBeInTheDocument())
})

it('only probes the saved Manager revision, discards stale results and confirms token reuse', async () => {
    const path = url('outbound')
    saved[path] = { ...saved[path], manager_url: 'wss://old.example', manager_enabled:null, manager_token_configured:true }
    let done!: (value: Snapshot) => void
    probeResponse = new Promise(resolve => { done = resolve })
    mount(DeskConnectionSettings)
    await waitFor(() => expect(probes).toEqual([{ target: 'manager', expected_revision: 'boot:0' }]))
    change('Manager Server URL', 'wss://new.example')
    await act(async () => done({ok:true,secure:true}))
    expect(screen.getByText('Not verified')).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', {name:'Save Settings'}))
    await waitFor(() => expect(h.confirm).toHaveBeenCalledTimes(1))
    expect(writes[0].data).toEqual({manager:{expected_revision:'boot:0',url:'wss://new.example',confirm_reuse:true}})
})

it('does not send disabled Manager credentials to the probe endpoint', async () => {
    const path = url('outbound')
    saved[path] = { ...saved[path], manager_url: 'wss://old.example', manager_enabled:false, manager_token_configured:true }
    mount(DeskConnectionSettings)
    await screen.findByDisplayValue('wss://old.example')
    expect(probes).toHaveLength(0)
})

it('only requests the local signaling credential after an explicit action and never caches it', async () => {
    mount(SignalTokenSettings)
    expect(request).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: 'View token' }))
    expect(await screen.findByDisplayValue('single-view-secret')).toHaveAttribute('readonly')
    expect(request).toHaveBeenCalledTimes(1)
    expect(client.getQueryCache().getAll()).toHaveLength(0)
})

it('offers only compiled video encoders and clears just the selected desktop preference', async () => {
    const path = url('desktop')
    saved[path] = {
        image_captures: ['SCKIT'], audio_captures: ['SCKIT'], video_encoders: ['H264','VP9'], audio_encoders: ['Opus'],
        video_device_name: 'Display 1', video_encoder: 'VP9', video_fps: 30, video_quality: 22,
        show_mouse: true, enable_dirty_rect: true, adaptive_bitrate: true, wayland_supported: false,
    }
    mount(DesktopPreferences)
    const encoder = await screen.findByRole('combobox', {name: /Video encoder/})
    expect(screen.queryByRole('combobox', {name: /Wayland/})).toBeNull()
    const display = screen.getByDisplayValue('Display 1')
    fireEvent.change(display, { target: { value: 'Display 2' } })
    fireEvent.change(display, { target: { value: 'Display 1' } })
    expect(screen.getByRole('button', {name:'Save'})).toBeDisabled()
    fireEvent.keyDown(encoder, { key: 'ArrowDown' })
    expect(await screen.findByRole('option', {name:'OpenH264'})).toBeVisible()
    expect(screen.queryByRole('option', {name:'AV1'})).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('option', {name:'Default'}))
    fireEvent.click(screen.getByRole('button', {name:'Save'}))
    await waitFor(() => expect(writes).toEqual([{url:path, data:{video_encoder:null}}]))
    expect(saved[path].video_fps).toBe(30)
})

it('saves and clears a Wayland override only on hosts advertising the capability', async () => {
    const path = url('desktop')
    saved[path] = {
        image_captures: [], audio_captures: [], video_encoders: [], audio_encoders: [],
        video_device_name: '', video_fps: 30, video_quality: 22, wayland_supported: true,
        show_mouse: true, enable_dirty_rect: true, adaptive_bitrate: true,
    }
    mount(DesktopPreferences)
    const trigger = await screen.findByRole('combobox', {name: /Wayland/})
    await selectOption(trigger, 'portal')
    fireEvent.click(screen.getByRole('button', {name:'Save'}))
    await waitFor(() => expect(writes[0]?.data).toEqual({wayland_control_mode:'portal'}))
    await selectOption(trigger, 'Default')
    fireEvent.click(screen.getByRole('button', {name:'Save'}))
    await waitFor(() => expect(writes[1]?.data).toEqual({wayland_control_mode:null}))
})

it('uses the advertised command and arguments when saving a preferred terminal', async () => {
    const path = url('terminal')
    saved[path] = { commands:[['/bin/sh'],['pwsh','-NoLogo']], current_terminal:null }
    mount(TerminalPreferences)
    await selectOption(await screen.findByRole('combobox'), 'pwsh -NoLogo')
    fireEvent.click(screen.getByRole('button', {name:'Save'}))
    await waitFor(() => expect(writes).toEqual([{url:path,data:{current_terminal:['pwsh','-NoLogo']}}]))
})

it('keeps a return to the original value made before the write completes', async () => {
    const scenario = scenarios[0]
    mount(LogSettings)
    await screen.findByLabelText('Log Retention Days')
    let complete!: () => void
    pendingWrite = new Promise((resolve) => { complete = resolve })
    scenario.edit()
    fireEvent.click(saveButton(scenario))
    await waitFor(() => expect(writes).toHaveLength(1))
    change('Log Retention Days', '7')
    await act(async () => { complete() })
    await waitFor(() => expect(saveButton(scenario)).toBeEnabled())
    expect(screen.getByLabelText('Log Retention Days')).toHaveValue(7)
    fireEvent.click(saveButton(scenario))
    await waitFor(() => expect(writes[1]?.data).toEqual({ log_retention_days: 7 }))
})

it('shares the Manager revision and override between the regular page and an advanced deep link', async () => {
    saved['/api/auth/me'] = { name: 'owner', user_id: 1 }
    saved[url('catalog')] = { entries: [
        { key: 'system.manager_enabled', group: 'outbound', scope: 'local', access: 'editable', origin: 'overridden', applicable_roles: ['default'] },
        { key: 'log.traceback', group: 'log', scope: 'local', access: 'editable', origin: 'required', applicable_roles: ['default'] },
    ] }
    const field = () => screen.findByRole('combobox', { name: 'Enable manager connection' })
    const regular = mount(DeskConnectionSettings)
    await selectOption(await field(), 'Off')
    fireEvent.click(screen.getByRole('button', { name: 'Save Settings' }))
    await waitFor(() => expect(h.toast).toHaveBeenCalledTimes(1))
    regular.unmount()
    const router = createMemoryRouter([{ path: '/system/flags', element: <HostFlags /> }], {
        initialEntries: ['/system/flags#system.manager_enabled'],
    })
    const advanced = render(<QueryClientProvider client={client}><RouterProvider router={router} /></QueryClientProvider>)
    expect(await field()).toHaveTextContent('Off')
    expect(screen.queryByLabelText('Log Retention Days')).toBeNull()
    await selectOption(await field(), /^Default/)
    await waitFor(() => expect(h.toast).toHaveBeenCalledTimes(2))
    expect(writes[1].data).toEqual({ manager: { expected_revision: 'manager:1' }, manager_enabled: null })
    advanced.unmount()
    router.dispose()
    mount(DeskConnectionSettings)
    expect(await field()).toHaveTextContent('Default')
})
