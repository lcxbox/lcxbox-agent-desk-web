import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { afterEach, expect, it, vi } from 'vitest';
import { WorkbenchComposer } from './agent-workbench';
import { resetAgentSecretsAvailability } from './agent-secret-input';
import { SIGNALING_TYPE_CODE_ASK_AI_AGENT } from './constants';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(module => module.reactI18nextMock()));
const signaling = vi.hoisted(() => ({ isConnected: true, subscribe: () => () => {},
    sendMessage: vi.fn((_type: number, _data: unknown, _to?: string, id?: string) => id ?? 'request') }));
vi.mock('./use-desk-signaling', () => ({ useDeskSignaling: () => signaling }));
vi.mock('./agent-data-api', async importOriginal => ({
    ...await importOriginal<typeof import('./agent-data-api')>(),
    getAgentDataSettings: async () => ({ secrets_available: true }),
}));

afterEach(() => { vi.unstubAllGlobals(); resetAgentSecretsAvailability(); signaling.sendMessage.mockClear(); });

it('assigns work with an inserted secret as a numbered marker', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true,
        json: async () => ({ success: true, data: { sessionId: 'workbench-session', items: [] } }) }));
    render(<QueryClientProvider client={new QueryClient()}>
        <WorkbenchComposer workbench={{ workbenchId: 'w1', conversationId: 'c1', name: 'Ops' }} targetRefs={['mac']} />
    </QueryClientProvider>);
    const field = screen.getByRole('textbox') as HTMLTextAreaElement;
    fireEvent.change(field, { target: { value: 'Rotate the key using ' } });
    field.setSelectionRange(field.value.length, field.value.length);
    fireEvent.click(await screen.findByRole('button', { name: 'Insert secret' }));
    fireEvent.change(screen.getByLabelText('Secret value'), { target: { value: 'old key' } });
    fireEvent.click(screen.getByRole('button', { name: 'Insert' }));
    await waitFor(() => expect(field).toHaveValue('Rotate the key using <secret:in1>'));
    fireEvent.submit(field.form!);
    expect(signaling.sendMessage).toHaveBeenCalledExactlyOnceWith(SIGNALING_TYPE_CODE_ASK_AI_AGENT,
        expect.objectContaining({ question: 'Rotate the key using <secret:in1>', secret_inputs: ['old key'],
            conversation_id: 'c1', target_refs: ['mac'] }), undefined, expect.any(String));
});
