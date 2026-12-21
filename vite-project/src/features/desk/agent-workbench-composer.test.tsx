import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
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

afterEach(() => { sessionStorage.clear(); vi.unstubAllGlobals(); resetAgentSecretsAvailability(); signaling.sendMessage.mockClear(); });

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

it.each(['received', 'edited', 'missing', 'cancelled'])('automatically checks delivery and preserves the correct draft (%s)', async mode => {
    let finish!: () => void;
    const held = new Promise<void>(resolve => { finish = resolve; });
    let signal: AbortSignal | undefined;
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
        const clientMessageId = new URL(url, 'https://test.invalid').searchParams.get('clientMessageId');
        if (clientMessageId) {
            signal = init?.signal ?? undefined;
            await held;
        }
        const items = clientMessageId && mode !== 'missing' ? [{ clientMessageId, state: 'queued', requestId: 'r' }] : [];
        return { ok: true, json: async () => ({ success: true, data: { sessionId: 's', items } }) };
    });
    vi.stubGlobal('fetch', fetchMock);
    signaling.sendMessage.mockImplementationOnce(() => { throw new Error('offline'); });
    render(<QueryClientProvider client={new QueryClient()}>
        <WorkbenchComposer workbench={{ workbenchId: 'w2', conversationId: 'c2', name: 'Ops' }} targetRefs={['mac']} />
    </QueryClientProvider>);
    const field = screen.getByRole('textbox') as HTMLTextAreaElement;
    fireEvent.change(field, { target: { value: 'Original draft' } });
    fireEvent.submit(field.form!);
    const cancel = await screen.findByRole('button', { name: 'Cancel check and keep draft' });
    expect(screen.getByText('Checking delivery…')).toBeVisible();
    if (mode === 'edited') fireEvent.change(field, { target: { value: 'Later draft' } });
    if (mode === 'cancelled') {
        fireEvent.click(cancel);
        expect(signal?.aborted).toBe(true);
        expect(field).toHaveValue('Original draft');
    }
    await act(async () => { finish(); await held; });
    await waitFor(() => expect(cancel).not.toBeInTheDocument());
    expect(field).toHaveValue(mode === 'received' ? '' : mode === 'edited' ? 'Later draft' : 'Original draft');
    expect(signaling.sendMessage).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls.filter(([url]) => url.includes('clientMessageId='))).toHaveLength(1);
    expect(fetchMock.mock.calls.every(([, init]) => !init?.method || init.method === 'GET')).toBe(true);
});

it('shows an animated retry with an accessible cancel action while the server is unreachable', async () => {
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('offline')));
    signaling.sendMessage.mockImplementationOnce(() => { throw new Error('offline'); });
    render(<QueryClientProvider client={new QueryClient()}>
        <WorkbenchComposer workbench={{ workbenchId: 'w3', conversationId: 'c3', name: 'Ops' }} targetRefs={['mac']} />
    </QueryClientProvider>);
    const field = screen.getByRole('textbox') as HTMLTextAreaElement;
    fireEvent.change(field, { target: { value: 'Keep this text' } });
    fireEvent.submit(field.form!);
    const retrying = await screen.findByText('Unable to confirm delivery. Retrying…');
    expect(retrying.parentElement?.querySelector('.animate-spin')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Cancel check and keep draft' }));
    expect(retrying).not.toBeInTheDocument();
    expect(field).toHaveValue('Keep this text');
    expect(signaling.sendMessage).toHaveBeenCalledTimes(1);
});
