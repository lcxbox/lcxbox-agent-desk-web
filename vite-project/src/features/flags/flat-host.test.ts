import { expect, it, vi } from 'vitest';
import { tMock } from '@/test-utils/i18n-mock';
import type { FlatContext, Resolver, Value } from './flat-types';
import { localSource } from './flat-host';

const api = vi.hoisted(() => ({
    querySettings: vi.fn(), updateSettings: vi.fn(),
    queryOutbound: vi.fn(), updateOutbound: vi.fn(),
    queryTelemetryStatus: vi.fn(), updateTelemetryConsent: vi.fn(),
    queryComputerUseSwitches: vi.fn(), updateComputerUseSwitches: vi.fn(),
    querySecuritySettings: vi.fn(), updateSecuritySettings: vi.fn(),
    queryTerminalPreferences: vi.fn(), updateTerminalPreferences: vi.fn(),
    queryDesktopPreferences: vi.fn(), updateDesktopPreferences: vi.fn(),
    queryAiPolicySettings: vi.fn(), updateAiPolicySettings: vi.fn(),
    getAccessCodeProtection: vi.fn(), updateAccessCodeProtection: vi.fn(),
}));
vi.mock('@/services/clients', () => api);
const source = (group: string, key: string) => localSource({ key, group } as Parameters<Resolver>[0],
    { t: tMock, scope: 'local', identity: 'test' } as unknown as FlatContext)!;
const signal = new AbortController().signal;
const accept = async () => true;
async function load(group: string, key: string) {
    return (await source(group, key).load(signal))[key];
}

it('shows live macOS auto-start and an optional override elsewhere, with a separate access indicator warning', async () => {
    api.querySettings.mockResolvedValueOnce({ data: { auto_start_supported: true, system_managed_start: true, auto_start: false } });
    const mac = await load('system', 'system.auto_start');
    expect(mac.value).toBe(false);
    expect(mac.defaultLabel).toBeUndefined();
    api.querySettings.mockResolvedValue({ data: { auto_start_supported: true, system_managed_start: false, host_access_indicator_enabled: true } });
    const other = await load('system', 'system.auto_start');
    expect(other.value).toBe(null);
    expect(other.defaultLabel).toBeTruthy();
    await other.save!(null, accept);
    expect(api.updateSettings).toHaveBeenCalledWith({ auto_start: null });
    const indicator = await load('system', 'system.host_access_indicator_enabled');
    expect(typeof indicator.confirm === 'function' && indicator.confirm(false)).toBeTruthy();
});

it('shows a single 30-second choice for a normalized approval timeout', async () => {
    api.querySecuritySettings.mockResolvedValueOnce({ data: { approval_timeout: null } });
    const field = await load('security', 'security.approval_timeout');
    expect(field.value).toBe(30);
    expect(field.defaultLabel).toBeUndefined();
    expect(field.choices?.map(option => option.value)).toEqual([0, 10, 30, 60, 120, 300]);
    await field.save!(30, accept);
    expect(api.updateSecuritySettings).toHaveBeenLastCalledWith({ approval_timeout: 30 });
});

it('lets an undecided user decline telemetry without making undecided a writable value', async () => {
    api.queryTelemetryStatus.mockResolvedValue({ data: { needed: true } });
    const choice = await load('system', 'system.telemetry_consent');
    expect(choice.value).toBeNull();
    expect(choice.choices?.find(item => item.value === null)?.disabled).toBe(true);
    await choice.save!(false, accept);
    expect(api.updateTelemetryConsent).toHaveBeenCalledWith({ consent: false });
});

it('binds upstream changes to the target revision and never reuses a token silently', async () => {
    api.queryOutbound.mockResolvedValue({ data: {
        manager_revision: 'boot:1', manager_token_configured: true, signaling_revision: 'boot:5', signaling_token_configured: true,
    } });
    const f = await source('outbound', 'system.manager_url').load(signal);
    const url = f['system.manager_url'];
    expect(typeof url.confirm === 'function' && url.confirm('https://new.example')).toContain('new.example');
    await url.save!('https://new.example', accept);
    expect(api.updateOutbound).toHaveBeenCalledWith({ manager: { expected_revision: 'boot:1', url: 'https://new.example', confirm_reuse: true } });
    const secret = f['system.signaling_token'];
    expect(secret.value).toBeNull();
    expect(secret.confirm).toBeTruthy();
    expect(secret.draftScope).toBe('boot:5');
    expect(secret.validate!(' ')).toBeTruthy();
    await secret.save!(null, accept);
    expect(api.updateOutbound).toHaveBeenLastCalledWith({ signaling: { expected_revision: 'boot:5', token: null } });
});

it('preserves permission choices when clearing one field and keeps zero distinct from default', async () => {
    api.querySecuritySettings.mockResolvedValue({ data: { allow_remote_control: false, allow_terminal: true, approval_timeout: 0 } });
    const fields = await source('security', 'security.approval_timeout').load(signal);
    expect(fields['security.approval_timeout'].value).toBe(0);
    await fields['security.allow_terminal'].save!(null, accept);
    expect(api.updateSecuritySettings).toHaveBeenCalledWith({ allow_remote_control: false, allow_terminal: null, approval_timeout: 0 });
});

it('only exposes compiled capture choices and preserves command argument boundaries', async () => {
    api.queryDesktopPreferences.mockResolvedValue({ data: { wayland_supported: false, video_encoders: ['x264'],
        image_captures: [], audio_captures: [], audio_encoders: [] } });
    const fields = await source('desktop', 'desk.video_encoder').load(signal);
    expect(fields['desk.wayland_control_mode']).toBeUndefined();
    expect(fields['desk.video_encoder'].choices).toEqual([{ value: 'x264', label: 'x264' }]);
    await fields['desk.audio_device'].save!([{ audio_data_flow: 'Capture', audio_device_id: '' }], accept);
    expect(api.updateDesktopPreferences).toHaveBeenCalledWith({ audio_device: { audio_data_flow: 'Capture', audio_device_id: null } });
    const commands = [['/Program Files/Test', '-l'], ['/usr/bin/sh']];
    api.queryTerminalPreferences.mockResolvedValue({ data: { commands } });
    const terminal = await load('terminal', 'terminal.current_terminal');
    await terminal.save!(terminal.choices![0].value, accept);
    expect(api.updateTerminalPreferences).toHaveBeenCalledWith({ current_terminal: commands[0] });
});

it('defers capability reads and keeps the current switches and revision on update', async () => {
    const current = { enabled: false, observe: true, office_semantic: true, iwork_semantic: true, generic_semantic_ui: false, raw_input_fallback: false };
    api.queryComputerUseSwitches.mockResolvedValue({ data: { ...current, revision: 7, platform: 'macos' } });
    const switches = source('ai-policy', 'computer_use.enabled');
    expect(switches.manual).toBe(true);
    expect(api.queryComputerUseSwitches).not.toHaveBeenCalled();
    const f = await switches.load(signal);
    expect(f['computer_use.observe'].disabled).toBe(true);
    await f['computer_use.enabled'].save!(true, accept);
    expect(api.updateComputerUseSwitches).toHaveBeenCalledWith({ ...current, enabled: true, expected_revision: 7 });
    api.queryAiPolicySettings.mockResolvedValue({ data: { exec_pty_supported: false, interactive_elevation_supported: false } });
    const ai = await source('ai-policy', 'ai_policy.exec_pty_enabled').load(signal);
    expect(ai['ai_policy.exec_pty_enabled'].disabled).toBe(true);
    const warning = ai['ai_policy.allow_secrets_over_lan_plain_ws'].confirm as (v: Value) => string;
    expect(warning(true)).toEqual(tMock('pages.aiPolicy.lanSecrets.confirmDescription'));
    expect(warning(false)).toBeUndefined();
});

it('submits the full access policy with its original revision', async () => {
    const policy = { request_window_sec: 30, lock_base_sec: 5, lock_max_sec: 60, max_failures: 3 };
    api.getAccessCodeProtection.mockResolvedValue({ data: { policy, revision: 9 } });
    const field = await load('device-codes', 'access_code_protection.policy.lock_base_sec');
    expect(field.max).toBe(60);
    await field.save!(7, accept);
    expect(api.updateAccessCodeProtection).toHaveBeenCalledWith({ expected_revision: 9, policy: { ...policy, lock_base_sec: 7 } });
});
