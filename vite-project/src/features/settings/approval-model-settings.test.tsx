import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import type {
    ApprovalGatewaySnapshotPublic,
    ApprovalModelProfilesPublic,
    ApprovalModelPublic,
    ApprovalModelUpdate,
    ModelProviderPublic,
} from '@/services/types';
import { deskErrorCodeEnum } from '@/services/types';
import { RestResponseError } from '@/lib/kubb-client';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
const h = vi.hoisted(() => ({
    get: vi.fn(),
    update: vi.fn(),
    test: vi.fn(),
    gateway: vi.fn(),
    reuse: vi.fn(),
    createProfile: vi.fn(),
    updateProfile: vi.fn(),
    deleteProfile: vi.fn(),
    activateProfile: vi.fn(),
    toast: vi.fn(),
}));
vi.mock('@/hooks/use-toast', () => ({ useToast: () => ({ toast: h.toast }) }));
vi.mock('@/services/clients', () => ({
    getApprovalModelProvider: h.get,
    updateApprovalModelProvider: h.update,
    testApprovalModelProvider: h.test,
    getModelProvider: h.gateway,
    reuseAiGatewayForApproval: h.reuse,
    createApprovalModelProviderProfile: h.createProfile,
    updateApprovalModelProviderProfile: h.updateProfile,
    deleteApprovalModelProviderProfile: h.deleteProfile,
    activateApprovalModelProviderProfile: h.activateProfile,
}));
vi.mock('@/features/approval/settings', () => ({ ApprovalTraceSettingsPanel: () => null }));
vi.mock('@/features/approval/runtime-settings', () => ({ ApprovalRuntimeSettingsPanel: () => null }));
import { ApprovalModelSettings } from './approval-model-settings';

let config: ApprovalModelPublic;
let profiles: ApprovalModelProfilesPublic;
let gateway: ModelProviderPublic;

function approvalSnap(activeOverride = {}, profilesOverride = {}): ApprovalGatewaySnapshotPublic {
    return {
        active: { ...config, ...activeOverride },
        profiles: { ...profiles, ...profilesOverride },
    };
}

beforeEach(() => {
    vi.resetAllMocks();
    config = {
        enabled: true, api_key_set: true, available: true, unavailable_reason: null,
        configuration_revision: '7', connection_revision: '3', profile_revision: '4',
        wire_protocol: 'open_ai_chat_completions', model: 'review-model', base_url: 'https://example.test/v1',
        reasoning_contract: 'conservative', anthropic_prefix_binding: false,
        request_options: {}, output_limit_field: 'max_tokens',
        runtime_max_output_tokens: 4096, max_context_tokens: 131072,
    };
    profiles = { revision: '2', active_profile_id: null, profiles: [] };
    h.get.mockImplementation(async () => ({ success: true, data: approvalSnap() }));

    gateway = {
        native_tool_loading: false,
        ...config, model: 'main-model', connection_revision: '41', profile_revision: '17', configuration_revision: '9',
        request_options: { reasoning_effort: 'high' }, runtime_max_output_tokens: 8192,
        exec_enabled: true, supports_image_input: true, response_format: 'json_object',
        profile_schema_version: 2, max_steps_per_turn: 10, max_same_tool_calls_per_turn: 3,
        exec_approval_timeout_secs: 300, application_scope_default_uses: 8,
    };
    h.gateway.mockImplementation(async () => ({
        success: true,
        data: { active: gateway, profiles: { revision: '1', active_profile_id: null, profiles: [] } },
    }));
    h.reuse.mockImplementation(async () => ({
        success: true,
        data: approvalSnap({
            wire_protocol: gateway.wire_protocol, model: gateway.model, base_url: gateway.base_url, api_key_set: true,
            reasoning_contract: gateway.reasoning_contract, anthropic_prefix_binding: gateway.anthropic_prefix_binding,
            request_options: gateway.request_options, runtime_max_output_tokens: gateway.runtime_max_output_tokens,
            output_limit_field: gateway.output_limit_field, max_context_tokens: gateway.max_context_tokens,
            configuration_revision: '8', connection_revision: '5', profile_revision: '6',
        }),
    }));
    h.update.mockImplementation(async (payload: ApprovalModelUpdate) => ({
        success: true,
        data: approvalSnap({
            ...payload, configuration_revision: '8', connection_revision: '5', profile_revision: '6',
            api_key_set: payload.api_key === '' ? false : true,
        }),
    }));
    h.test.mockResolvedValue({
        success: true,
        data: {
            observation_status: 'saved_current',
            attempts: 2, format_retries: 0, latency_ms: 120,
            validated_capabilities: ['allow', 'deny'],
            reasoning_observed: false,
        },
    });
});

function reuseButton() { return screen.getByRole('button', { name: 'Reuse AI gateway configuration' }); }
async function requestReuse() {
    await waitFor(() => expect(reuseButton()).toBeEnabled());
    fireEvent.click(reuseButton());
}
async function open() {
    render(<ApprovalModelSettings />);
    await screen.findByLabelText('Model');
}
function changeModel(value = 'another-review-model') {
    fireEvent.change(screen.getByLabelText('Model'), { target: { value } });
}
async function save() {
    const button = screen.getByRole('button', { name: 'Save', exact: true });
    await waitFor(() => expect(button).toBeEnabled());
    fireEvent.click(button);
}
async function expectToast(text: string) {
    await waitFor(() => expect(h.toast.mock.calls.some(([toast]) =>
        [toast?.title, toast?.description].some(value => typeof value === 'string' && value.includes(text)))).toBe(true));
}

describe('ApprovalModelSettings', () => {
    it('reuses AI gateway with all 6 canonical decimal string revisions', async () => {
        await open();
        await requestReuse();
        fireEvent.click(await screen.findByRole('button', { name: 'Confirm overwrite' }));
        await waitFor(() => expect(h.reuse).toHaveBeenCalledWith({
            expected_configuration_revision: '7',
            expected_connection_revision: '3',
            expected_profile_revision: '4',
            expected_profiles_revision: '2',
            expected_source_connection_revision: '41',
            expected_source_profile_revision: '17',
        }));
        await expectToast('AI gateway configuration copied and saved');
    });

    it('probes with Draft when unbound and SavedProfile when bound, handling stale and candidate_only', async () => {
        await open();
        fireEvent.click(screen.getByRole('button', { name: 'Test approval model' }));
        await waitFor(() => expect(h.test).toHaveBeenCalledWith({
            target: 'draft',
            wire_protocol: 'open_ai_chat_completions',
            model: 'review-model',
            base_url: 'https://example.test/v1',
            reasoning_contract: 'conservative',
            anthropic_prefix_binding: false,
            request_options: {},
            output_limit_field: 'max_tokens',
            runtime_max_output_tokens: 4096,
            max_context_tokens: 131072,
        }));

        h.test.mockResolvedValueOnce({
            success: true,
            data: { observation_status: 'stale', attempts: 2, format_retries: 0, latency_ms: 90, validated_capabilities: [], reasoning_observed: false },
        });
        fireEvent.click(screen.getByRole('button', { name: 'Test approval model' }));
        await expectToast('The configuration changed during testing');

        h.test.mockResolvedValueOnce({
            success: true,
            data: { observation_status: 'candidate_only', attempts: 2, format_retries: 0, latency_ms: 75, validated_capabilities: ['allow'], reasoning_observed: false },
        });
        fireEvent.click(screen.getByRole('button', { name: 'Test approval model' }));
        await expectToast('75 ms');
    });

    it('probes SavedProfile when a bound profile is active and disables testing on clear_api_key', async () => {
        const prof = {
            id: 'aaaa1111-1111-4111-8111-111111111111',
            name: 'Reviewer A',
            wire_protocol: 'open_ai_chat_completions',
            model: 'review-model',
            base_url: 'https://example.test/v1',
            api_key_set: true,
            reasoning_contract: 'conservative',
            anthropic_prefix_binding: false,
            profile_schema_version: 2,
            request_options: {},
            output_limit_field: 'max_tokens',
            runtime_max_output_tokens: 4096,
            max_context_tokens: 131072,
        };
        profiles = { revision: '10', active_profile_id: prof.id, profiles: [prof] };
        await open();
        fireEvent.click(screen.getByRole('button', { name: 'Test approval model' }));
        await waitFor(() => expect(h.test).toHaveBeenCalledWith({
            target: 'saved_profile',
            profile_id: prof.id,
            expected_profiles_revision: '10',
            model: 'review-model',
            reasoning_contract: 'conservative',
            anthropic_prefix_binding: false,
            request_options: {},
            output_limit_field: 'max_tokens',
            runtime_max_output_tokens: 4096,
            max_context_tokens: 131072,
        }));

        fireEvent.click(screen.getByRole('switch', { name: 'Clear stored key' }));
        expect(screen.getByRole('button', { name: 'Test approval model' })).toBeDisabled();
    });

    it('saves changedFields diff on active slot, clears api_key after save, and preserves edits on conflict', async () => {
        await open();
        changeModel();
        await save();
        expect(h.update).toHaveBeenCalledWith({
            expected_configuration_revision: '7',
            expected_connection_revision: '3',
            expected_profile_revision: '4',
            expected_profiles_revision: '2',
            model: 'another-review-model',
        });

        h.update.mockRejectedValueOnce(new Error('approval model configuration revision conflict'));
        changeModel('conflicted-model');
        await save();
        await expectToast('revision conflict');
        expect(screen.getByLabelText('Model')).toHaveValue('conflicted-model');
        fireEvent.click(screen.getByRole('button', { name: 'Reload saved settings' }));
        await waitFor(() => expect(screen.getByLabelText('Model')).toHaveValue('review-model'));
    });

    it.each(['null', '[]', '{broken'])('rejects invalid request options %s before saving', async value => {
        await open();
        fireEvent.change(screen.getByLabelText('Advanced request options (JSON)'), { target: { value } });
        fireEvent.click(screen.getByRole('button', { name: 'Save', exact: true }));
        await expectToast('Check the model');
        expect(h.update).not.toHaveBeenCalled();
    });

    it('shows localized truncation guidance and handles reload after initial failure', async () => {
        h.get.mockRejectedValueOnce(new Error('offline'));
        render(<ApprovalModelSettings />);
        await expectToast('offline');
        fireEvent.click(screen.getByRole('button', { name: 'Reload saved settings' }));
        expect(await screen.findByDisplayValue('review-model')).toBeInTheDocument();

        h.test.mockRejectedValueOnce(new RestResponseError('approval model probe output was truncated',
            deskErrorCodeEnum.AI_APPROVAL_PROBE_OUTPUT_TRUNCATED, null));
        fireEvent.click(screen.getByRole('button', { name: 'Test approval model' }));
        await expectToast('runtime output limit of 4096 tokens');
    });

    it('refetches latest snapshot without overwriting draft when reuse fails', async () => {
        await open();
        changeModel('unsaved-before-reuse');
        h.get.mockResolvedValueOnce({
            success: true,
            data: approvalSnap({ connection_revision: '9', profile_revision: '10' }),
        });
        h.reuse.mockRejectedValueOnce(new Error('source gateway revision conflict'));

        fireEvent.click(screen.getByRole('button', { name: 'Reuse AI gateway configuration' }));
        fireEvent.click(await screen.findByRole('button', { name: 'Confirm overwrite' }));

        await expectToast('source gateway revision conflict');
        await waitFor(() => expect(h.get).toHaveBeenCalledTimes(2));
        expect(screen.getByLabelText('Model')).toHaveValue('unsaved-before-reuse');

        // Subsequent save uses refreshed revisions from refetch without losing the local draft.
        await save();
        expect(h.update).toHaveBeenCalledWith({
            expected_configuration_revision: '7',
            expected_connection_revision: '9',
            expected_profile_revision: '10',
            expected_profiles_revision: '2',
            model: 'unsaved-before-reuse',
        });
    });
});
