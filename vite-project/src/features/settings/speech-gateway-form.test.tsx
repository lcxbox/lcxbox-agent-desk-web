import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { selectOption } from '@/test-utils/select-option';
import { SpeechGatewayForm, type SpeechGatewayPublicView } from './speech-gateway-form';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then((m) => m.reactI18nextMock()));

const sampleConfig: SpeechGatewayPublicView = {
    enabled: true,
    asr_enabled: true,
    tts_enabled: false,
    asr_available: true,
    tts_available: false,
    unavailable_reason: null,
    speech_wire_protocol: 'deepseek_speech_v1',
    base_url: 'https://speech.example.com',
    api_key_set: true,
    voice: 'alloy',
    request_timeout_ms: 30_000,
    connection_revision: '2',
    configuration_revision: '5',
};

function createApi() {
    return {
        load: vi.fn().mockResolvedValue(sampleConfig),
        save: vi.fn().mockResolvedValue({
            ...sampleConfig,
            connection_revision: '3',
            configuration_revision: '6',
        }),
    };
}

describe('SpeechGatewayForm', () => {
    it('loads settings and saves with CAS revisions while keeping the stored key', async () => {
        const api = createApi();
        render(<SpeechGatewayForm api={api} />);
        await screen.findByLabelText('Base URL');
        fireEvent.change(screen.getByLabelText('Voice'), { target: { value: 'nova' } });
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));
        await waitFor(() =>
            expect(api.save).toHaveBeenCalledWith({
                expected_connection_revision: '2',
                expected_configuration_revision: '5',
                enabled: true,
                asr_enabled: true,
                tts_enabled: false,
                speech_wire_protocol: 'deepseek_speech_v1',
                base_url: 'https://speech.example.com',
                voice: 'nova',
                request_timeout_ms: 30_000,
                api_key: null,
            }),
        );
        await screen.findByText('Speech gateway settings saved.');
    });

    it('supports replacing and clearing the write-only API key', async () => {
        const api = createApi();
        render(<SpeechGatewayForm api={api} />);
        await screen.findByLabelText('Base URL');
        const keyMode = screen.getByRole('combobox', { name: 'Credential action' });
        await selectOption(keyMode, 'Enter a new key');
        expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();
        fireEvent.change(screen.getByLabelText('API Key'), { target: { value: 'sk-new' } });
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));
        await waitFor(() =>
            expect(api.save).toHaveBeenCalledWith(expect.objectContaining({ api_key: 'sk-new' })),
        );

        await selectOption(screen.getByRole('combobox', { name: 'Credential action' }), 'Clear key');
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));
        await waitFor(() =>
            expect(api.save).toHaveBeenLastCalledWith(
                expect.objectContaining({
                    expected_connection_revision: '3',
                    expected_configuration_revision: '6',
                    api_key: '',
                }),
            ),
        );
    });

    it('drops editable form state after an uncertain save failure', async () => {
        const api = createApi();
        api.save.mockRejectedValue(new Error('revision conflict'));
        render(<SpeechGatewayForm api={api} />);
        await screen.findByLabelText('Base URL');
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));
        await waitFor(() => expect(screen.queryByLabelText('Base URL')).not.toBeInTheDocument());
        await screen.findByText('Save was not confirmed or settings changed. Reload before trying again.');
    });

    it('exposes openai_compatible_v1 fields and submits them', async () => {
        const api = createApi();
        render(<SpeechGatewayForm api={api} />);
        await screen.findByLabelText('Base URL');
        await selectOption(screen.getByRole('combobox', { name: 'Wire protocol' }), 'openai_compatible_v1');
        fireEvent.change(screen.getByLabelText('ASR model'), { target: { value: 'whisper-large-v3' } });
        fireEvent.change(screen.getByLabelText('TTS model'), { target: { value: 'tts-1' } });
        await selectOption(screen.getByRole('combobox', { name: 'Audio format' }), 'wav');
        await selectOption(screen.getByRole('combobox', { name: 'Billing unit' }), 'Seconds');
        fireEvent.click(screen.getByRole('button', { name: 'Save' }));
        await waitFor(() =>
            expect(api.save).toHaveBeenCalledWith(
                expect.objectContaining({
                    speech_wire_protocol: 'openai_compatible_v1',
                    asr_model: 'whisper-large-v3',
                    tts_model: 'tts-1',
                    audio_format: 'wav',
                    billing_unit: 'seconds',
                }),
            ),
        );
    });

    it('fails closed when loading settings fails', async () => {
        const api = createApi();
        api.load.mockRejectedValue(new Error('denied'));
        render(<SpeechGatewayForm api={api} />);
        await screen.findByText('Could not load speech gateway settings.');
        expect(screen.queryByRole('button', { name: 'Save' })).not.toBeInTheDocument();
    });
});
