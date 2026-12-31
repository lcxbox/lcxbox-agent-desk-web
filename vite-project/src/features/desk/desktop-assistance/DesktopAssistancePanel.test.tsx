import { createRef } from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DesktopAssistancePanel } from './DesktopAssistancePanel';
import { extractAiAgentEventConversationId } from './api';
import type { AiAgentEvent } from '../ai-agent-event';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then((m) => m.reactI18nextMock()));

const captureJpegBlob = vi.fn().mockResolvedValue({
    blob: new Blob([new Uint8Array([0xff, 0xd8, 0xff, 0xd9])], { type: 'image/jpeg' }),
    width: 640,
    height: 360,
    videoTrackId: 'track-1',
    rawVideoWidth: 1280,
    rawVideoHeight: 720,
});

const monitorHooks: { onChange?: () => void } = {};

vi.mock('./frame-capture', () => ({
    RemoteFrameMonitor: class {
        attach(_video: HTMLVideoElement, _stream: MediaStream, callbacks: { onChange: () => void; onTrackLost: () => void }) {
            monitorHooks.onChange = callbacks.onChange;
            return true;
        }
        detach() {
            monitorHooks.onChange = undefined;
        }
        captureJpegBlob = captureJpegBlob;
        getRawDimensions() { return { width: 1280, height: 720 }; }
        getVideoTrackId() { return 'track-1'; }
        markSourceChanged() {}
    },
}));

const dictationCallbacks: { onUtterance?: (wav: string) => void } = {};
const ttsMocks = {
    play: vi.fn(),
    enqueueSentence: vi.fn(() => true),
    stop: vi.fn(),
};
vi.mock('./voice', async () => {
    const actual = await vi.importActual<typeof import('./voice')>('./voice');
    return {
        ...actual,
        DesktopDictationController: class {
            async start(cbs: { onUtterance: (wav: string) => void }) {
                dictationCallbacks.onUtterance = cbs.onUtterance;
            }
            stop() {}
        },
        DesktopTtsPlayer: class {
            isPlaying = false;
            currentPlayback = null;
            play = ttsMocks.play;
            enqueueSentence = ttsMocks.enqueueSentence;
            stop = ttsMocks.stop;
        },
    };
});

function mockOk<T>(data: T) {
    return Promise.resolve({
        ok: true,
        json: () => Promise.resolve({ success: true, code: 0, data }),
    });
}

function makeBaseProps() {
    const videoRef = createRef<HTMLVideoElement>();
    const stream = {} as MediaStream;
    return {
        active: true,
        deviceId: 'dev-1',
        controllerConnectionId: 'ctrl-1',
        connectionEpoch: 'ep-1',
        videoRef,
        remoteStream: stream,
        isConnected: true,
        isRtcConnected: true,
        remoteMicActive: false,
    };
}

describe('DesktopAssistancePanel P1 collaboration flow', () => {
    let fetchMock: ReturnType<typeof vi.fn>;

    beforeEach(() => {
        vi.clearAllMocks();
        dictationCallbacks.onUtterance = undefined;
        monitorHooks.onChange = undefined;
        fetchMock = vi.fn((url: string) => {
            if (url === '/api/desktop-assistance/capabilities') {
                return mockOk({
                    available: true,
                    vision_available: true,
                    asr_available: true,
                    tts_available: true,
                    unavailable_reason: null,
                    asr_unavailable_reason: null,
                    tts_unavailable_reason: null,
                    max_duration_secs: 120,
                    max_images: 10,
                    min_image_interval_secs: 5,
                    lease_renew_secs: 12,
                    lease_ttl_secs: 30,
                    annotations_supported: true,
                    unattended_desktop_actions: false,
                    unattended_output_input: false,
                });
            }
            if (url === '/api/desktop-assistance/session/init') {
                return mockOk({
                    root_conversation_id: 'root-1',
                    device_id: 'dev-1',
                    execution_scope: 'executable',
                    mode_revision: 1,
                    start_generation: 1,
                    observation_id: null,
                    source_generation: 1,
                });
            }
            if (url === '/api/desktop-assistance/session/scope') {
                return mockOk({
                    root_conversation_id: 'root-1',
                    execution_scope: 'explain_only',
                    mode_revision: 2,
                });
            }
            if (url === '/api/desktop-assistance/start') {
                return mockOk({
                    observation_id: 'obs-1',
                    device_id: 'dev-1',
                    mode: 'ask_once',
                    prompt: 'Check screen',
                    input_version: 1,
                    expires_at_unix_ms: Date.now() + 60_000,
                    remaining_images: 10,
                    status: 'active',
                    video_source_key: 'display-0',
                    last_answer_id: null,
                    last_answer_text: null,
                });
            }
            if (url === '/api/desktop-assistance/frame') {
                return mockOk({
                    observation_id: 'obs-1',
                    request_id: 'req-1',
                    input_kind: 'owner_new_request',
                    frame_ref: {
                        frame_ref_id: 'ref-1',
                        observation_id: 'obs-1',
                        frame_seq: 1,
                        width: 640,
                        height: 360,
                        video_source_key: 'display-0',
                        expires_at_unix_ms: Date.now() + 30_000,
                        request_id: 'req-1',
                    },
                    input_version: 1,
                    remaining_images: 9,
                    completed: false,
                    tts_available: false,
                    play_generation: 1,
                    root_conversation_id: 'root-1',
                    execution_scope: 'executable',
                    mode_revision: 1,
                });
            }
            if (url === '/api/desktop-assistance/asr') {
                return mockOk({
                    utterance_id: 'utt-1',
                    text: '确定',
                    duration_ms: 400,
                    empty: false,
                    suspected_echo: false,
                    allow_auto_submit: false,
                });
            }
            return mockOk({ observation_id: 'obs-1', status: 'stopped' });
        });
        vi.stubGlobal('fetch', fetchMock);
    });

    afterEach(() => {
        vi.unstubAllGlobals();
    });

    it('defaults to NoReview confirmation card with downgrade banner and no handoff UI', async () => {
        render(
            <div>
                <video />
                <DesktopAssistancePanel {...makeBaseProps()} />
            </div>,
        );
        const card = await screen.findByTestId('desktop-assist-risk-card');
        expect(card.textContent).toMatch(/No-Review/i);
        expect(card.textContent).toMatch(/untrusted/i);
        expect(screen.getByTestId('desktop-assist-mode-badge').textContent).toMatch(/No Review/i);
        expect(await screen.findByTestId('desktop-assist-downgrade-banner')).toBeInTheDocument();
        expect(screen.queryByText(/Preview handoff/i)).not.toBeInTheDocument();
        expect(screen.queryByText(/Hand off to AI Agent/i)).not.toBeInTheDocument();
    });

    it('shows View details once rootConversationId is initialized and notifies parent', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        const onInspectSession = vi.fn();
        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    onInspectSession={onInspectSession}
                />
            </div>,
        );
        expect(screen.queryByTestId('desktop-assist-view-details')).not.toBeInTheDocument();
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Check screen' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        const btn = await screen.findByTestId('desktop-assist-view-details');
        fireEvent.click(btn);
        expect(onInspectSession).toHaveBeenCalledWith('root-1');
    });

    it('switches to ExplainOnly and dispatches AskAiAgent with collaboration context after /frame', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        const onClearFocusRegion = vi.fn();
        const sendCollaborationAsk = vi.fn(() => 'sig-req-1');
        const originalFetch = fetchMock.getMockImplementation()!;
        fetchMock.mockImplementation((url: string) => {
            if (url === '/api/desktop-assistance/start') {
                return mockOk({
                    observation_id: 'obs-1',
                    device_id: 'dev-1',
                    mode: 'ask_once',
                    prompt: '打开计算器',
                    input_version: 1,
                    expires_at_unix_ms: Date.now() + 60_000,
                    remaining_images: 10,
                    status: 'active',
                    video_source_key: 'display-0',
                    last_answer_id: null,
                    last_answer_text: null,
                });
            }
            return originalFetch(url);
        });
        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    focusRegion={{ x: 100, y: 200, width: 300, height: 150 }}
                    onClearFocusRegion={onClearFocusRegion}
                    sendCollaborationAsk={sendCollaborationAsk}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: '打开计算器' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));

        await waitFor(() => {
            expect(fetchMock).toHaveBeenCalledWith(
                '/api/desktop-assistance/session/init',
                expect.objectContaining({ method: 'POST' }),
            );
            expect(fetchMock).toHaveBeenCalledWith(
                '/api/desktop-assistance/frame',
                expect.objectContaining({ method: 'POST' }),
            );
            expect(sendCollaborationAsk).toHaveBeenCalledTimes(1);
        });
        const initCall = fetchMock.mock.calls.find(([u]) => u === '/api/desktop-assistance/session/init');
        const initBody = JSON.parse(String(initCall?.[1]?.body ?? '{}'));
        expect(initBody.approval_mode).toBe('no_review');
        expect(initBody.execution_scope).toBe('executable');
        expect(initBody.client_conversation_id).toBeUndefined();
        expect(sendCollaborationAsk).toHaveBeenCalledWith(
            expect.objectContaining({
                conversation_id: 'root-1',
                question: '打开计算器',
                client_message_id: 'req-1',
                intent: { kind: 'queue' },
                collaboration: {
                    observation_id: 'obs-1',
                    request_id: 'req-1',
                    input_kind: 'owner_new_request',
                    mode_revision: 1,
                    frame_ref_id: 'ref-1',
                    user_focus_region: { x: 100, y: 200, width: 300, height: 150 },
                },
            }),
            'req-1',
        );
        expect(onClearFocusRegion).toHaveBeenCalledTimes(1);
        expect(screen.queryByText(/Frame #1 submitted/i)).not.toBeInTheDocument();
        expect(await screen.findByTestId('desktop-assist-running')).toBeInTheDocument();

        fireEvent.click(screen.getByRole('button', { name: 'Explain only' }));
        await waitFor(() => {
            expect(fetchMock).toHaveBeenCalledWith(
                '/api/desktop-assistance/session/scope',
                expect.objectContaining({ method: 'POST' }),
            );
        });
        const scopeCall = fetchMock.mock.calls.find(([u]) => u === '/api/desktop-assistance/session/scope');
        const scopeBody = JSON.parse(String(scopeCall?.[1]?.body ?? '{}'));
        expect(scopeBody.execution_scope).toBe('explain_only');
        expect(scopeBody.approval_mode).toBeUndefined();
    });

    it('streams AiAgentUpdated prose deltas, tool status chips, and clears PendingReview on retract/error', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        let emitEvent: ((event: AiAgentEvent, conversationId?: string | null) => void) | null = null;
        const subscribeAiAgentEvent = vi.fn((handler) => {
            emitEvent = handler;
            return () => { emitEvent = null; };
        });
        const sendCollaborationAsk = vi.fn(() => 'sig-req-1');
        const originalFetch = fetchMock.getMockImplementation()!;
        fetchMock.mockImplementation((url: string) => {
            if (url === '/api/desktop-assistance/frame') {
                return mockOk({
                    observation_id: 'obs-1',
                    request_id: 'req-1',
                    input_kind: 'owner_new_request',
                    frame_ref: {
                        frame_ref_id: 'ref-1',
                        observation_id: 'obs-1',
                        frame_seq: 1,
                        width: 640,
                        height: 360,
                        video_source_key: 'display-0',
                        expires_at_unix_ms: Date.now() + 30_000,
                        request_id: 'req-1',
                    },
                    input_version: 1,
                    remaining_images: 9,
                    completed: false,
                    tts_available: true,
                    play_generation: 7,
                    root_conversation_id: 'root-1',
                    execution_scope: 'executable',
                    mode_revision: 1,
                });
            }
            if (url === '/api/desktop-assistance/tts/ticket') {
                return mockOk({
                    ticket: 'tts-ticket-1',
                    expires_at_unix_ms: Date.now() + 30_000,
                    observation_id: 'obs-1',
                    play_generation: 7,
                });
            }
            return originalFetch(url);
        });

        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={sendCollaborationAsk}
                    subscribeAiAgentEvent={subscribeAiAgentEvent}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.click(screen.getByRole('switch', { name: 'Read aloud' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Click calculator' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));

        await waitFor(() => {
            expect(sendCollaborationAsk).toHaveBeenCalledTimes(1);
            expect(fetchMock).toHaveBeenCalledWith(
                '/api/desktop-assistance/tts/ticket',
                expect.objectContaining({ method: 'POST' }),
            );
        });

        act(() => {
            emitEvent?.({
                request_id: 'sig-req-1',
                client_message_id: 'req-1',
                seq: 1,
                kind: 'tool_started',
                tool_call_id: 'call-1',
                tool_name: 'desktop_click',
            }, 'root-1');
            emitEvent?.({
                request_id: 'sig-req-1',
                client_message_id: 'req-1',
                seq: 2,
                kind: 'partial',
                partial_summary: '已点击**计算器**。',
            }, 'root-1');
        });

        const chip = await screen.findByTestId('desktop-assist-tool-chip');
        expect(chip.textContent).toContain('desktop_click');
        expect(chip.textContent).toContain('running');
        expect(screen.queryByTestId('desktop-assist-running')).not.toBeInTheDocument();
        expect(screen.getByText('计算器').tagName).toBe('STRONG');
        expect(ttsMocks.play).toHaveBeenCalledWith(
            'obs-1',
            'ref-1',
            7,
            expect.objectContaining({ ticket: 'tts-ticket-1', messageId: 'ref-1', sentenceSeq: 0 }),
        );

        act(() => {
            emitEvent?.({
                request_id: 'sig-req-1',
                client_message_id: 'req-1',
                seq: 3,
                kind: 'tool_finished',
                tool_call_id: 'call-1',
                tool_name: 'desktop_click',
                tool_ok: true,
                tool_status: 'completed',
            }, 'root-1');
            emitEvent?.({
                request_id: 'sig-req-1',
                client_message_id: 'req-1',
                seq: 4,
                kind: 'permission_required',
            }, 'root-1');
        });
        expect(await screen.findByTestId('desktop-assist-pending-review')).toBeInTheDocument();
        expect(screen.getByTestId('desktop-assist-tool-chip').textContent).toContain('ok');

        act(() => {
            emitEvent?.({
                request_id: 'sig-req-1',
                client_message_id: 'req-1',
                seq: 5,
                kind: 'retracted',
                retraction_reason: 'Safety check retracted output',
            }, 'root-1');
        });
        await waitFor(() => {
            expect(screen.queryByTestId('desktop-assist-pending-review')).not.toBeInTheDocument();
        });
        expect(screen.getByText('Safety check retracted output')).toBeInTheDocument();
        expect(ttsMocks.stop).toHaveBeenCalledWith(true);
    });

    it('clears PendingReview and stops TTS on error event', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        let emitEvent: ((event: AiAgentEvent, conversationId?: string | null) => void) | null = null;
        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={vi.fn(() => 'sig-req-err')}
                    subscribeAiAgentEvent={(handler) => {
                        emitEvent = handler;
                        return () => { emitEvent = null; };
                    }}
                />
            </div>,
        );
        const originalFetch = fetchMock.getMockImplementation()!;
        fetchMock.mockImplementation((url: string) => {
            if (url === '/api/desktop-assistance/frame') {
                return mockOk({
                    observation_id: 'obs-1',
                    request_id: 'req-1',
                    input_kind: 'owner_new_request',
                    frame_ref: {
                        frame_ref_id: 'ref-1',
                        observation_id: 'obs-1',
                        frame_seq: 1,
                        width: 640,
                        height: 360,
                        video_source_key: 'display-0',
                        expires_at_unix_ms: Date.now() + 30_000,
                        request_id: 'req-1',
                    },
                    input_version: 1,
                    remaining_images: 9,
                    completed: false,
                    tts_available: true,
                    play_generation: 8,
                    root_conversation_id: 'root-1',
                    execution_scope: 'executable',
                    mode_revision: 1,
                });
            }
            if (url === '/api/desktop-assistance/tts/ticket') {
                return mockOk({
                    ticket: 'tts-ticket-err',
                    expires_at_unix_ms: Date.now() + 30_000,
                    observation_id: 'obs-1',
                    play_generation: 8,
                });
            }
            return originalFetch(url);
        });
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.click(screen.getByRole('switch', { name: 'Read aloud' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Run tool' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => expect(fetchMock).toHaveBeenCalledWith(
            '/api/desktop-assistance/tts/ticket',
            expect.objectContaining({ method: 'POST' }),
        ));

        act(() => {
            emitEvent?.({ request_id: 'sig-req-err', client_message_id: 'req-1', seq: 1, kind: 'partial', partial_summary: '开始处理。' }, 'root-1');
            emitEvent?.({ request_id: 'sig-req-err', client_message_id: 'req-1', seq: 2, kind: 'permission_required' }, 'root-1');
        });
        expect(await screen.findByTestId('desktop-assist-pending-review')).toBeInTheDocument();
        expect(ttsMocks.play).toHaveBeenCalled();

        act(() => {
            emitEvent?.({
                request_id: 'sig-req-err',
                client_message_id: 'req-1',
                seq: 3,
                kind: 'error',
                error: { message: 'Tool dispatch failed' },
            }, 'root-1');
        });
        await waitFor(() => {
            expect(screen.queryByTestId('desktop-assist-pending-review')).not.toBeInTheDocument();
        });
        expect(screen.getByRole('alert')).toHaveTextContent('Tool dispatch failed');
        expect(ttsMocks.stop).toHaveBeenCalledWith(true);
    });

    it('downgrades scope to explain_only on Pause AI, restores on Resume AI, and calls stopObservation on double Esc', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        const sendCollaborationAsk = vi.fn(() => 'sig-req-cancel');
        let frameCounter = 0;
        let scopeRevision = 1;
        const originalFetch = fetchMock.getMockImplementation()!;
        fetchMock.mockImplementation((url: string, init?: RequestInit) => {
            if (url === '/api/desktop-assistance/session/scope') {
                const body = JSON.parse(String(init?.body ?? '{}'));
                scopeRevision += 1;
                return mockOk({
                    root_conversation_id: body.root_conversation_id,
                    execution_scope: body.execution_scope,
                    mode_revision: scopeRevision,
                });
            }
            if (url === '/api/desktop-assistance/frame') {
                frameCounter += 1;
                return mockOk({
                    observation_id: 'obs-1',
                    request_id: `req-${frameCounter}`,
                    input_kind: frameCounter === 1 ? 'owner_new_request' : 'owner_follow_up',
                    frame_ref: {
                        frame_ref_id: `ref-${frameCounter}`,
                        observation_id: 'obs-1',
                        frame_seq: frameCounter,
                        width: 640,
                        height: 360,
                        video_source_key: 'display-0',
                        expires_at_unix_ms: Date.now() + 30_000,
                        request_id: `req-${frameCounter}`,
                    },
                    input_version: frameCounter,
                    remaining_images: 10 - frameCounter,
                    completed: false,
                    tts_available: false,
                    play_generation: frameCounter,
                    root_conversation_id: 'root-1',
                    execution_scope: 'executable',
                    mode_revision: scopeRevision,
                });
            }
            return originalFetch(url);
        });
        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={sendCollaborationAsk}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Open terminal' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(1));

        fireEvent.click(screen.getByRole('button', { name: 'Pause AI' }));
        await waitFor(() => {
            const scopeCalls = fetchMock.mock.calls.filter(([u]) => u === '/api/desktop-assistance/session/scope');
            expect(scopeCalls).toHaveLength(1);
            const body = JSON.parse(String(scopeCalls[0][1]?.body ?? '{}'));
            expect(body).toMatchObject({
                root_conversation_id: 'root-1',
                device_id: 'dev-1',
                expected_mode_revision: 1,
                execution_scope: 'explain_only',
            });
            expect(body.approval_mode).toBeUndefined();
            expect(body.confirmed_no_review_id).toBeUndefined();
        });
        // Pausing must NOT stop the observation.
        expect(fetchMock).not.toHaveBeenCalledWith('/api/desktop-assistance/stop', expect.anything());

        // Resume restores the original executable scope with updated mode_revision.
        fireEvent.click(screen.getByRole('button', { name: 'Resume AI' }));
        await waitFor(() => {
            const scopeCalls = fetchMock.mock.calls.filter(([u]) => u === '/api/desktop-assistance/session/scope');
            expect(scopeCalls).toHaveLength(2);
            const body = JSON.parse(String(scopeCalls[1][1]?.body ?? '{}'));
            expect(body).toMatchObject({
                root_conversation_id: 'root-1',
                device_id: 'dev-1',
                expected_mode_revision: 2,
                execution_scope: 'executable',
            });
            expect(body.approval_mode).toBeUndefined();
            expect(body.confirmed_no_review_id).toBeUndefined();
        });

        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Follow up question' } });
        fireEvent.click(screen.getByRole('button', { name: 'Follow up' }));
        await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(2));

        fireEvent.keyDown(window, { key: 'Escape' });
        fireEvent.keyDown(window, { key: 'Escape' });
        await waitFor(() => {
            expect(fetchMock).toHaveBeenCalledWith(
                '/api/desktop-assistance/stop',
                expect.objectContaining({ method: 'POST' }),
            );
            expect(fetchMock).toHaveBeenCalledWith(
                '/api/desktop-assistance/tts/cancel',
                expect.objectContaining({ method: 'POST' }),
            );
        });
        const stopCall = fetchMock.mock.calls.find(([u]) => u === '/api/desktop-assistance/stop');
        const stopBody = JSON.parse(String(stopCall?.[1]?.body ?? '{}'));
        expect(stopBody).toEqual({ observation_id: 'obs-1', reason: 'double_esc_estop' });
    });

    it('extracts canonical main_request_session_id from AgentEvent before conversation_id fallback', async () => {
        expect(extractAiAgentEventConversationId({
            main_request_session_id: 'collab:1:2:abc',
            conversation_id: 'legacy-conv',
        })).toBe('collab:1:2:abc');
        expect(extractAiAgentEventConversationId({
            conversation_id: 'legacy-conv',
        })).toBe('legacy-conv');
        expect(extractAiAgentEventConversationId({})).toBeNull();

        const videoRef = createRef<HTMLVideoElement>();
        let emitEvent: ((event: AiAgentEvent, conversationId?: string | null) => void) | null = null;
        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={vi.fn(() => 'sig-req-main')}
                    subscribeAiAgentEvent={(handler) => {
                        emitEvent = handler;
                        return () => { emitEvent = null; };
                    }}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Check routing' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => expect(fetchMock).toHaveBeenCalledWith(
            '/api/desktop-assistance/frame',
            expect.objectContaining({ method: 'POST' }),
        ));

        act(() => {
            const event: AiAgentEvent = {
                request_id: 'unmatched-sig-req',
                main_request_session_id: 'root-1',
                seq: 1,
                kind: 'partial',
                partial_summary: 'Routed via main_request_session_id',
            };
            emitEvent?.(event, extractAiAgentEventConversationId(event));
        });
        expect(await screen.findByText('Routed via main_request_session_id')).toBeInTheDocument();
    });

    it('reuses rootConversationId on second Start without failing client payload', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        let frameSeq = 0;
        const originalFetch = fetchMock.getMockImplementation()!;
        fetchMock.mockImplementation((url: string, init?: RequestInit) => {
            if (url === '/api/desktop-assistance/session/init') {
                return mockOk({
                    root_conversation_id: 'collab:7:9:sess-1',
                    device_id: 'dev-1',
                    execution_scope: 'executable',
                    mode_revision: 1,
                    start_generation: 1,
                    observation_id: null,
                    source_generation: 1,
                });
            }
            if (url === '/api/desktop-assistance/frame') {
                frameSeq += 1;
                return mockOk({
                    observation_id: 'obs-1',
                    request_id: `req-reuse-${frameSeq}`,
                    input_kind: 'owner_new_request',
                    frame_ref: {
                        frame_ref_id: `ref-reuse-${frameSeq}`,
                        observation_id: 'obs-1',
                        frame_seq: frameSeq,
                        width: 640,
                        height: 360,
                        video_source_key: 'display-0',
                        expires_at_unix_ms: Date.now() + 30_000,
                        request_id: `req-reuse-${frameSeq}`,
                    },
                    input_version: 1,
                    remaining_images: 10 - frameSeq,
                    completed: false,
                    tts_available: false,
                    play_generation: frameSeq,
                    root_conversation_id: 'collab:7:9:sess-1',
                    execution_scope: 'executable',
                    mode_revision: 1,
                });
            }
            return originalFetch(url, init);
        });
        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={vi.fn(() => 'sig-1')}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'First prompt' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => expect(fetchMock).toHaveBeenCalledWith(
            '/api/desktop-assistance/start',
            expect.objectContaining({ method: 'POST' }),
        ));
        fireEvent.click(screen.getByRole('button', { name: 'Stop' }));
        await waitFor(() => expect(screen.getByRole('button', { name: 'Send' })).toBeInTheDocument());
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Second prompt' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => {
            const initCalls = fetchMock.mock.calls.filter(([u]) => u === '/api/desktop-assistance/session/init');
            expect(initCalls).toHaveLength(2);
            const secondBody = JSON.parse(String(initCalls[1][1]?.body ?? '{}'));
            expect(secondBody.client_conversation_id).toBe('collab:7:9:sess-1');
            expect(secondBody.approval_mode).toBe('no_review');
        });
    });

    it('keeps H7 short-voice utterance with allow_auto_submit=false as an editable draft', async () => {
        render(
            <div>
                <video />
                <DesktopAssistancePanel {...makeBaseProps()} />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.click(screen.getByRole('switch', { name: 'Dictate' }));
        await waitFor(() => expect(dictationCallbacks.onUtterance).toBeDefined());

        await act(async () => {
            dictationCallbacks.onUtterance?.('base64-wav');
        });
        await waitFor(() => {
            expect(screen.getByRole('textbox')).toHaveValue('确定');
        });
        expect(fetchMock).not.toHaveBeenCalledWith('/api/desktop-assistance/frame', expect.anything());
    });

    it('triggers emergency stop on double Esc and renders floating capsule when minimized', async () => {
        const onMinimizedChange = vi.fn();
        const { rerender } = render(
            <div>
                <video />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    minimized={false}
                    onMinimizedChange={onMinimizedChange}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.keyDown(window, { key: 'Escape' });
        fireEvent.keyDown(window, { key: 'Escape' });
        expect(await screen.findByText(/Emergency stop triggered/i)).toBeInTheDocument();

        rerender(
            <div>
                <video />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    minimized={true}
                    onMinimizedChange={onMinimizedChange}
                />
            </div>,
        );
        expect(screen.getByTestId('desktop-assist-capsule')).toBeInTheDocument();
        fireEvent.click(screen.getByRole('button', { name: 'Expand AI Collaboration' }));
        expect(onMinimizedChange).toHaveBeenCalledWith(false);
    });

    it('defers continuous observe change frames while a collaboration turn is actively running and flushes after answer', async () => {
        let onEvent: ((event: AiAgentEvent, convId?: string | null) => void) | undefined;
        const sendCollaborationAsk = vi.fn(() => 'sig-turn-1');
        const subscribeAiAgentEvent = vi.fn((handler: (event: AiAgentEvent, convId?: string | null) => void) => {
            onEvent = handler;
            return () => {
                onEvent = undefined;
            };
        });
        const fetchSpy = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input.toString();
            if (url === '/api/desktop-assistance/capabilities') {
                return mockOk({
                    available: true,
                    vision_available: true,
                    asr_available: false,
                    tts_available: false,
                    unavailable_reason: null,
                    asr_unavailable_reason: null,
                    tts_unavailable_reason: null,
                    max_duration_secs: 120,
                    max_images: 10,
                    min_image_interval_secs: 0,
                    lease_renew_secs: 12,
                    lease_ttl_secs: 30,
                    annotations_supported: false,
                });
            }
            if (url === '/api/desktop-assistance/session/init') {
                return mockOk({
                    root_conversation_id: 'root-1',
                    device_id: 'dev-1',
                    execution_scope: 'executable',
                    mode_revision: 1,
                    start_generation: 1,
                    observation_id: 'obs-1',
                    source_generation: 1,
                });
            }
            if (url === '/api/desktop-assistance/start') {
                return mockOk({
                    observation_id: 'obs-1',
                    device_id: 'dev-1',
                    mode: 'continuous_observe',
                    prompt: 'Watch screen',
                    input_version: 1,
                    expires_at_unix_ms: Date.now() + 30_000,
                    remaining_images: 10,
                    status: 'active',
                    video_source_key: 'src-1',
                    last_answer_id: null,
                    last_answer_text: null,
                });
            }
            if (url === '/api/desktop-assistance/frame') {
                const body = init?.body as FormData;
                const meta = JSON.parse(await (body.get('meta') as Blob).text());
                return mockOk({
                    observation_id: 'obs-1',
                    request_id: meta.request_id,
                    input_kind: meta.input_kind,
                    frame_ref: {
                        frame_ref_id: `ref-${meta.frame_seq}`,
                        observation_id: 'obs-1',
                        frame_seq: meta.frame_seq,
                        width: 640,
                        height: 360,
                        video_source_key: 'src-1',
                        expires_at_unix_ms: Date.now() + 30_000,
                        request_id: meta.request_id,
                    },
                    input_version: 1,
                    remaining_images: 10 - meta.frame_seq,
                    completed: false,
                    tts_available: false,
                    play_generation: 0,
                    root_conversation_id: 'root-1',
                    execution_scope: 'executable',
                    mode_revision: 1,
                });
            }
            if (url === '/api/desktop-assistance/stop') {
                return mockOk({ observation_id: 'obs-1', status: 'stopped' });
            }
            throw new Error(`Unexpected fetch: ${url}`);
        });

        const video = document.createElement('video');
        Object.defineProperty(video, 'readyState', { value: 2 });
        Object.defineProperty(video, 'videoWidth', { value: 640 });
        Object.defineProperty(video, 'videoHeight', { value: 360 });
        const videoRef = { current: video } as React.RefObject<HTMLVideoElement | null>;

        render(
            <div>
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={sendCollaborationAsk}
                    subscribeAiAgentEvent={subscribeAiAgentEvent}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.click(screen.getByRole('switch', { name: 'Observe' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Watch screen' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(1));

        // Simulate a screen change while the initial turn has not completed yet.
        await act(async () => {
            monitorHooks.onChange?.();
        });
        await new Promise((resolve) => setTimeout(resolve, 30));
        expect(fetchSpy.mock.calls.filter(([u]) => u === '/api/desktop-assistance/frame')).toHaveLength(1);
        expect(sendCollaborationAsk).toHaveBeenCalledTimes(1);

        // Once the active turn completes, the deferred change frame flushes automatically.
        const firstAskReqId = (sendCollaborationAsk.mock.calls[0][0] as { client_message_id: string }).client_message_id;
        await act(async () => {
            onEvent?.({
                request_id: 'sig-turn-1',
                seq: 1,
                kind: 'answer',
                answer: 'Done.',
                client_message_id: firstAskReqId,
                main_request_session_id: 'root-1',
            }, 'root-1');
        });
        await waitFor(() => {
            expect(fetchSpy.mock.calls.filter(([u]) => u === '/api/desktop-assistance/frame')).toHaveLength(2);
            expect(sendCollaborationAsk).toHaveBeenCalledTimes(2);
        });
    });

    it('extends countdown on /frame expires_at_unix_ms and suppresses late error after stop/expiry teardown', async () => {
        let onEvent: ((event: AiAgentEvent, convId?: string | null) => void) | undefined;
        const sendCollaborationAsk = vi.fn(() => 'sig-ext-1');
        const subscribeAiAgentEvent = vi.fn((handler: (event: AiAgentEvent, convId?: string | null) => void) => {
            onEvent = handler;
            return () => {
                onEvent = undefined;
            };
        });
        const initialExpires = Date.now() + 30_000;
        const extendedExpires = Date.now() + 300_000;
        vi.spyOn(globalThis, 'fetch').mockImplementation(async (input) => {
            const url = typeof input === 'string' ? input : input.toString();
            if (url === '/api/desktop-assistance/capabilities') {
                return mockOk({
                    available: true,
                    vision_available: true,
                    asr_available: false,
                    tts_available: false,
                    unavailable_reason: null,
                    asr_unavailable_reason: null,
                    tts_unavailable_reason: null,
                    max_duration_secs: 300,
                    max_images: 10,
                    min_image_interval_secs: 0,
                    lease_renew_secs: 12,
                    lease_ttl_secs: 30,
                    annotations_supported: false,
                });
            }
            if (url === '/api/desktop-assistance/session/init') {
                return mockOk({
                    root_conversation_id: 'root-ext',
                    device_id: 'dev-1',
                    execution_scope: 'executable',
                    mode_revision: 1,
                    start_generation: 1,
                    observation_id: 'obs-ext',
                    source_generation: 1,
                });
            }
            if (url === '/api/desktop-assistance/start') {
                return mockOk({
                    observation_id: 'obs-ext',
                    device_id: 'dev-1',
                    mode: 'continuous_observe',
                    prompt: 'Watch screen',
                    input_version: 1,
                    expires_at_unix_ms: initialExpires,
                    remaining_images: 10,
                    status: 'active',
                    video_source_key: 'src-1',
                    last_answer_id: null,
                    last_answer_text: null,
                });
            }
            if (url === '/api/desktop-assistance/frame') {
                return mockOk({
                    observation_id: 'obs-ext',
                    request_id: 'req-ext-1',
                    input_kind: 'owner_new_request',
                    frame_ref: {
                        frame_ref_id: 'ref-ext-1',
                        observation_id: 'obs-ext',
                        frame_seq: 1,
                        width: 640,
                        height: 360,
                        video_source_key: 'src-1',
                        expires_at_unix_ms: Date.now() + 30_000,
                        request_id: 'req-ext-1',
                    },
                    input_version: 1,
                    remaining_images: 9,
                    completed: false,
                    tts_available: false,
                    play_generation: 0,
                    root_conversation_id: 'root-ext',
                    execution_scope: 'executable',
                    mode_revision: 1,
                    expires_at_unix_ms: extendedExpires,
                });
            }
            if (url === '/api/desktop-assistance/stop') {
                return mockOk({ observation_id: 'obs-ext', status: 'stopped' });
            }
            throw new Error(`Unexpected fetch: ${url}`);
        });

        const video = document.createElement('video');
        Object.defineProperty(video, 'readyState', { value: 2 });
        Object.defineProperty(video, 'videoWidth', { value: 640 });
        Object.defineProperty(video, 'videoHeight', { value: 360 });
        const videoRef = { current: video } as React.RefObject<HTMLVideoElement | null>;

        render(
            <div>
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={sendCollaborationAsk}
                    subscribeAiAgentEvent={subscribeAiAgentEvent}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.click(screen.getByRole('switch', { name: 'Observe' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Watch screen' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(1));
        expect(screen.getByText(/29[89]s|300s/)).toBeInTheDocument();

        const firstAskReqId = (sendCollaborationAsk.mock.calls[0][0] as { client_message_id: string }).client_message_id;
        fireEvent.click(screen.getByRole('button', { name: 'Stop' }));
        await waitFor(() => expect(screen.getByRole('button', { name: 'Send' })).toBeInTheDocument());

        await act(async () => {
            onEvent?.({
                request_id: 'sig-ext-1',
                seq: 2,
                kind: 'error',
                error: { message: 'collaboration session has no active observation' },
                client_message_id: firstAskReqId,
                main_request_session_id: 'root-ext',
            }, 'root-ext');
        });
        expect(screen.queryByText(/collaboration session has no active observation/i)).not.toBeInTheDocument();
    });

    it('only exposes No Review and AI Review in the approval mode dropdown', async () => {
        render(
            <div>
                <video />
                <DesktopAssistancePanel {...makeBaseProps()} />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        const trigger = screen.getByRole('combobox');
        fireEvent.keyDown(trigger, { key: 'ArrowDown' });
        const options = await screen.findAllByRole('option');
        expect(options.map((el) => el.textContent?.trim())).toEqual(['No Review', 'AI Review']);
        expect(screen.queryByText(/Manual Review/i)).not.toBeInTheDocument();
    });

    it('toggling Observe with empty input sends no requests and fills no preset prompt', async () => {
        render(
            <div>
                <video />
                <DesktopAssistancePanel {...makeBaseProps()} />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));

        const sendBtn = screen.getByRole('button', { name: 'Send' });
        const observeSwitch = screen.getByRole('switch', { name: 'Observe' });
        expect(sendBtn).toBeDisabled();

        fireEvent.click(observeSwitch);
        expect(observeSwitch).toHaveAttribute('data-state', 'checked');
        expect(screen.getByRole('textbox')).toHaveValue('');
        expect(sendBtn).toBeDisabled();
        expect(fetchMock).not.toHaveBeenCalledWith('/api/desktop-assistance/session/init', expect.anything());
        expect(fetchMock).not.toHaveBeenCalledWith('/api/desktop-assistance/start', expect.anything());
        expect(fetchMock).not.toHaveBeenCalledWith('/api/desktop-assistance/frame', expect.anything());
    });

    it('submits continuous_observe on Enter (not Shift+Enter), clears draft, and restores on failure', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        const originalFetch = fetchMock.getMockImplementation()!;
        let failStart = false;
        fetchMock.mockImplementation((url: string, init?: RequestInit) => {
            if (url === '/api/desktop-assistance/start' && failStart) {
                return Promise.resolve({
                    ok: true,
                    json: () => Promise.resolve({ success: false, code: 1, message: 'start failed' }),
                });
            }
            return originalFetch(url, init);
        });
        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel {...makeBaseProps()} videoRef={videoRef} sendCollaborationAsk={vi.fn(() => 'sig-enter-1')} />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.click(screen.getByRole('switch', { name: 'Observe' }));

        const textbox = screen.getByRole('textbox');
        fireEvent.change(textbox, { target: { value: 'Watch build logs' } });
        fireEvent.keyDown(textbox, { key: 'Enter', shiftKey: true });
        expect(fetchMock).not.toHaveBeenCalledWith('/api/desktop-assistance/start', expect.anything());

        failStart = true;
        fireEvent.keyDown(textbox, { key: 'Enter', shiftKey: false });
        await waitFor(() => expect(screen.getByRole('alert')).toHaveTextContent('start failed'));
        expect(textbox).toHaveValue('Watch build logs');

        failStart = false;
        fireEvent.keyDown(textbox, { key: 'Enter', shiftKey: false });
        await waitFor(() => {
            const startCall = fetchMock.mock.calls.find(([u]) => u === '/api/desktop-assistance/start');
            expect(startCall).toBeDefined();
            const body = JSON.parse(String(startCall?.[1]?.body ?? '{}'));
            expect(body.mode).toBe('continuous_observe');
            expect(body.prompt).toBe('Watch build logs');
        });
        expect(textbox).toHaveValue('');
    });

    it('starts continuous_observe automatically on valid dictation utterance when Observe switch is on', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        const originalFetch = fetchMock.getMockImplementation()!;
        fetchMock.mockImplementation((url: string, init?: RequestInit) => {
            if (url === '/api/desktop-assistance/asr') {
                return mockOk({
                    utterance_id: 'utt-voice-1',
                    text: '帮我盯着编译输出',
                    duration_ms: 1200,
                    empty: false,
                    suspected_echo: false,
                    allow_auto_submit: true,
                });
            }
            return originalFetch(url, init);
        });
        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel {...makeBaseProps()} videoRef={videoRef} sendCollaborationAsk={vi.fn(() => 'sig-voice-1')} />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.click(screen.getByRole('switch', { name: 'Observe' }));
        // First click shows one-time auto-follow-up warning; second enables dictation.
        const dictateSwitch = screen.getByRole('switch', { name: 'Dictate' });
        fireEvent.click(dictateSwitch);
        expect(screen.getByText(/spoken sentences are sent automatically/i)).toBeInTheDocument();
        fireEvent.click(dictateSwitch);
        await waitFor(() => expect(dictationCallbacks.onUtterance).toBeDefined());

        await act(async () => {
            dictationCallbacks.onUtterance?.('base64-wav');
        });
        await waitFor(() => {
            const startCall = fetchMock.mock.calls.find(([u]) => u === '/api/desktop-assistance/start');
            expect(startCall).toBeDefined();
            const body = JSON.parse(String(startCall?.[1]?.body ?? '{}'));
            expect(body.mode).toBe('continuous_observe');
            expect(body.prompt).toBe('帮我盯着编译输出');
            expect(body.utterance_id).toBe('utt-voice-1');
        });
    });

    it('links permission-resume events via main_request_id and completes with tool chips and answer', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        let handler: ((event: AiAgentEvent, conversationId?: string | null) => void) | undefined;
        let sentRequestId = '';
        const sendCollaborationAsk = vi.fn((_ask, reqId?: string) => {
            sentRequestId = reqId ?? 'req-1';
            return sentRequestId;
        });
        const subscribeAiAgentEvent = vi.fn((h: (event: AiAgentEvent, conversationId?: string | null) => void) => {
            handler = h;
            return () => { handler = undefined; };
        });

        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={sendCollaborationAsk}
                    subscribeAiAgentEvent={subscribeAiAgentEvent}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Close Calculator' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(1));

        act(() => {
            handler?.({
                request_id: sentRequestId,
                seq: 1,
                kind: 'status',
                status: 'queued',
                main_request_id: 'main-rq-1',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
            handler?.({
                request_id: 'main-rq-1',
                seq: 2,
                kind: 'permission_required',
                main_request_id: 'main-rq-1',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
            handler?.({
                request_id: 'permission-resume-rq1',
                seq: 1,
                kind: 'turn_started',
                turn_id: 'turn-resume-1',
                main_request_id: 'main-rq-1',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
            handler?.({
                request_id: 'permission-resume-rq1',
                seq: 2,
                kind: 'tool_started',
                tool_call_id: 'tc-1',
                tool_name: 'command_run',
                main_request_id: 'main-rq-1',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
            handler?.({
                request_id: 'permission-resume-rq1',
                seq: 3,
                kind: 'tool_finished',
                tool_call_id: 'tc-1',
                tool_name: 'command_run',
                tool_ok: true,
                main_request_id: 'main-rq-1',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
            handler?.({
                request_id: 'permission-resume-rq1',
                seq: 4,
                kind: 'answer',
                answer: '计算器已关闭。',
                main_request_id: 'main-rq-1',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
        });

        await waitFor(() => expect(screen.getByText('计算器已关闭。')).toBeInTheDocument());
        expect(screen.getByTestId('desktop-assist-tool-chip')).toHaveTextContent('command_run');
        expect(screen.queryByTestId('desktop-assist-running')).not.toBeInTheDocument();
        expect(screen.queryByText('Cancelled')).not.toBeInTheDocument();
        expect(screen.queryByTestId('desktop-assist-pending-review')).not.toBeInTheDocument();
    });

    it('does not mark a running turn cancelled on visibilitychange hidden and accepts late answer', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        let handler: ((event: AiAgentEvent, conversationId?: string | null) => void) | undefined;
        let sentRequestId = '';
        const sendCollaborationAsk = vi.fn((_ask, reqId?: string) => {
            sentRequestId = reqId ?? 'req-1';
            return sentRequestId;
        });
        const subscribeAiAgentEvent = vi.fn((h: (event: AiAgentEvent, conversationId?: string | null) => void) => {
            handler = h;
            return () => { handler = undefined; };
        });

        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={sendCollaborationAsk}
                    subscribeAiAgentEvent={subscribeAiAgentEvent}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Open Calculator' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(1));

        const originalVisibility = document.visibilityState;
        Object.defineProperty(document, 'visibilityState', { configurable: true, value: 'hidden' });
        act(() => {
            document.dispatchEvent(new Event('visibilitychange'));
        });
        Object.defineProperty(document, 'visibilityState', { configurable: true, value: originalVisibility });

        expect(screen.queryByText('Cancelled')).not.toBeInTheDocument();
        expect(screen.getByTestId('desktop-assist-running')).toBeInTheDocument();

        act(() => {
            handler?.({
                request_id: sentRequestId,
                seq: 2,
                kind: 'answer',
                answer: '计算器已打开。',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
        });

        await waitFor(() => expect(screen.getByText('计算器已打开。')).toBeInTheDocument());
        expect(screen.queryByTestId('desktop-assist-running')).not.toBeInTheDocument();
        expect(screen.queryByText('Cancelled')).not.toBeInTheDocument();
    });

    it('reconciles a stuck running turn via /api/my/ai-agent-session fallback polling', async () => {
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
            const videoRef = createRef<HTMLVideoElement>();
            let onEvent: ((event: AiAgentEvent, conversationId?: string | null) => void) | undefined;
            let sentRequestId = '';
            const sendCollaborationAsk = vi.fn((_ask, reqId?: string) => {
                sentRequestId = reqId ?? 'req-1';
                return sentRequestId;
            });
            const originalFetch = fetchMock.getMockImplementation()!;
            fetchMock.mockImplementation((url: string, init?: RequestInit) => {
                if (url.startsWith('/api/my/ai-agent-session?session=')) {
                    return mockOk({
                        sessionId: 'root-1',
                        active: false,
                        terminalError: null,
                        messages: [
                            { id: sentRequestId, role: 'user', text: 'Close Calculator' },
                            { id: 'proposal', role: 'assistant', toolCalls: [{ id: 'ui', name: 'desktop_run_ui_actions' }] },
                            { id: 'dispatch', role: 'tool_result', toolCallId: 'ui', toolStatus: 'unverified', toolOk: true },
                            { id: 'check', role: 'assistant', toolCalls: [{ id: 'read', name: 'desktop_inspect_ui' }] },
                            { id: 'readback', role: 'tool_result', toolCallId: 'read', toolStatus: 'completed', toolOk: true },
                            { id: 'asst-1', role: 'assistant', text: '计算器已关闭。', finalAnswer: true },
                            { id: 'other', role: 'user', text: 'Next request' },
                            { id: 'other-call', role: 'assistant', toolCalls: [{ id: 'later', name: 'command_run' }] },
                            { id: 'later-result', role: 'tool_result', toolCallId: 'later', toolStatus: 'completed' },
                        ],
                    });
                }
                return originalFetch(url, init);
            });

            render(
                <div>
                    <video ref={videoRef} />
                    <DesktopAssistancePanel
                        {...makeBaseProps()}
                        videoRef={videoRef}
                        sendCollaborationAsk={sendCollaborationAsk}
                        subscribeAiAgentEvent={handler => { onEvent = handler; return () => { onEvent = undefined; }; }}
                    />
                </div>,
            );
            await screen.findByTestId('desktop-assist-risk-card');
            fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
            fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Close Calculator' } });
            fireEvent.click(screen.getByRole('button', { name: 'Send' }));
            await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(1));

            act(() => onEvent?.({
                request_id: sentRequestId, seq: 1, kind: 'tool_finished', tool_call_id: 'read', tool_status: 'completed',
            } as AiAgentEvent, 'root-1'));
            expect(screen.getByTestId('desktop-assist-tool-chip')).toHaveTextContent('tool');
            await act(async () => {
                await vi.advanceTimersByTimeAsync(5200);
            });

            await waitFor(() => expect(screen.getByText('计算器已关闭。')).toBeInTheDocument());
            const chips = screen.getAllByTestId('desktop-assist-tool-chip');
            expect(chips).toHaveLength(2);
            expect(chips[0]).toHaveTextContent(/desktop_run_ui_actions.*Unverified/);
            expect(chips[1]).toHaveTextContent(/desktop_inspect_ui.*ok/);
            expect(screen.queryByTestId('desktop-assist-running')).not.toBeInTheDocument();
            expect(fetchMock).toHaveBeenCalledWith(
                '/api/my/ai-agent-session?session=root-1',
                expect.objectContaining({ method: 'GET', cache: 'no-store' }),
            );
        } finally {
            vi.useRealTimers();
        }
    });

    it('ignores late WS events after stop, keeps explicit tool outcomes, and strips fallback meta', async () => {
        const videoRef = createRef<HTMLVideoElement>();
        let handler: ((event: AiAgentEvent, conversationId?: string | null) => void) | undefined;
        let sentRequestId = '';
        const sendCollaborationAsk = vi.fn((_ask, reqId?: string) => {
            sentRequestId = reqId ?? 'req-1';
            return sentRequestId;
        });
        render(
            <div>
                <video ref={videoRef} />
                <DesktopAssistancePanel
                    {...makeBaseProps()}
                    videoRef={videoRef}
                    sendCollaborationAsk={sendCollaborationAsk}
                    subscribeAiAgentEvent={vi.fn((h: (event: AiAgentEvent, conversationId?: string | null) => void) => {
                        handler = h;
                        return () => { handler = undefined; };
                    })}
                />
            </div>,
        );
        await screen.findByTestId('desktop-assist-risk-card');
        fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
        fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Run check' } });
        fireEvent.click(screen.getByRole('button', { name: 'Send' }));
        await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(1));

        act(() => {
            handler?.({
                request_id: sentRequestId,
                seq: 1,
                kind: 'tool_started',
                tool_call_id: 'tc-unavail',
                tool_name: 'command_run',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
            handler?.({
                request_id: sentRequestId,
                seq: 2,
                kind: 'tool_finished',
                tool_call_id: 'tc-unavail',
                tool_name: 'command_run',
                tool_status: 'unavailable',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
        });
        expect(screen.getByTestId('desktop-assist-tool-chip')).toHaveTextContent(/failed/i);
        act(() => {
            for (const [index, status] of (['unverified', 'partial', 'unknown', 'created_without_access'] as const).entries()) {
                handler?.({
                    request_id: sentRequestId,
                    seq: 3 + index,
                    kind: 'tool_finished',
                    tool_call_id: status,
                    tool_name: 'desktop_run_ui_actions',
                    tool_status: status,
                    tool_ok: status === 'unverified',
                    main_request_session_id: 'root-1',
                } as AiAgentEvent, 'root-1');
            }
        });
        expect(screen.getByText('Unverified')).toBeInTheDocument();
        expect(screen.getByText('Partially executed')).toBeInTheDocument();
        expect(screen.getByText('Outcome unknown')).toBeInTheDocument();
        expect(screen.getByText('Directory created, access not granted')).toBeInTheDocument();

        fireEvent.click(screen.getByRole('button', { name: 'Stop' }));
        expect(screen.getByText('Cancelled')).toBeInTheDocument();

        act(() => {
            handler?.({
                request_id: sentRequestId,
                seq: 7,
                kind: 'answer',
                answer: 'Should not overwrite cancelled turn',
                main_request_session_id: 'root-1',
            } as AiAgentEvent, 'root-1');
        });
        expect(screen.queryByText('Should not overwrite cancelled turn')).not.toBeInTheDocument();
        expect(screen.getByText('Cancelled')).toBeInTheDocument();
    });

    it('clears turnActiveRef on Pause AI so continuous_observe resumes flushing immediately', async () => {
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
            const videoRef = createRef<HTMLVideoElement>();
            const sendCollaborationAsk = vi.fn((_ask, reqId?: string) => reqId ?? 'req-1');
            const originalFetch = fetchMock.getMockImplementation()!;
            fetchMock.mockImplementation((url: string, init?: RequestInit) => {
                if (url === '/api/desktop-assistance/start') {
                    return mockOk({
                        observation_id: 'obs-1',
                        device_id: 'dev-1',
                        mode: 'continuous_observe',
                        prompt: 'Watch screen',
                        input_version: 1,
                        expires_at_unix_ms: Date.now() + 60_000,
                        remaining_images: 10,
                        status: 'active',
                        video_source_key: 'display-0',
                        last_answer_id: null,
                        last_answer_text: null,
                    });
                }
                if (url === '/api/desktop-assistance/session/scope') {
                    const body = JSON.parse(String(init?.body ?? '{}')) as { execution_scope?: string };
                    return mockOk({
                        root_conversation_id: 'root-1',
                        execution_scope: body.execution_scope ?? 'executable',
                        mode_revision: 2,
                    });
                }
                return originalFetch(url, init);
            });
            render(
                <div>
                    <video ref={videoRef} />
                    <DesktopAssistancePanel
                        {...makeBaseProps()}
                        videoRef={videoRef}
                        sendCollaborationAsk={sendCollaborationAsk}
                        subscribeAiAgentEvent={vi.fn(() => () => {})}
                    />
                </div>,
            );
            await screen.findByTestId('desktop-assist-risk-card');
            fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
            fireEvent.click(screen.getByRole('switch', { name: 'Observe' }));
            fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Watch screen' } });
            fireEvent.click(screen.getByRole('button', { name: 'Send' }));
            await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(1));

            // Pause while turn is still running, then trigger a screen change, then resume after min gap.
            fireEvent.click(screen.getByRole('button', { name: 'Pause AI' }));
            await act(async () => {
                await vi.advanceTimersByTimeAsync(5500);
            });
            fireEvent.click(screen.getByRole('button', { name: 'Resume AI' }));
            await act(async () => {
                monitorHooks.onChange?.();
            });
            await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(2));
        } finally {
            vi.useRealTimers();
        }
    });

    it('stops polling a question with no narration when a follow-up supersedes it', async () => {
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
            const videoRef = createRef<HTMLVideoElement>();
            let sent = '';
            let polls = 0;
            const original = fetchMock.getMockImplementation()!;
            fetchMock.mockImplementation((url: string, init?: RequestInit) => {
                if (!url.startsWith('/api/my/ai-agent-session?session=')) return original(url, init);
                polls++;
                return mockOk({
                    sessionId: 'root-1',
                    active: false,
                    decisionPause: polls === 1 ? { kind: 'owner_question', awaitingOwner: true } : null,
                    messages: [
                        { id: sent, role: 'user', text: 'Check' },
                        { id: 'ask', role: 'assistant', toolCalls: [{}] },
                        ...(polls === 1 ? [] : [{ id: 'next', role: 'user' }, { id: 'answer', role: 'assistant', text: 'Next answer', finalAnswer: true }]),
                    ],
                });
            });
            render(<div>
                <video ref={videoRef} />
                <DesktopAssistancePanel {...makeBaseProps()} videoRef={videoRef}
                    sendCollaborationAsk={(_, reqId) => { sent = reqId ?? 'req'; return sent; }}
                    subscribeAiAgentEvent={vi.fn(() => () => {})} />
            </div>);
            await screen.findByTestId('desktop-assist-risk-card');
            fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
            fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Check' } });
            fireEvent.click(screen.getByRole('button', { name: 'Send' }));
            await waitFor(() => expect(sent).toBeTruthy());
            await act(async () => { await vi.advanceTimersByTimeAsync(2600); });
            expect(screen.getByText('Answer the question in the conversation.')).toBeInTheDocument();
            await act(async () => { await vi.advanceTimersByTimeAsync(2600); });
            expect(screen.queryByText('Next answer')).not.toBeInTheDocument();
            expect(screen.queryByTestId('desktop-assist-running')).not.toBeInTheDocument();
            await act(async () => { await vi.advanceTimersByTimeAsync(8000); });
            expect(polls).toBe(2);
        } finally {
            vi.useRealTimers();
        }
    });

    it('fallback polling prioritizes terminalError over plain narration and strips desktop_assist_meta', async () => {
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
            const videoRef = createRef<HTMLVideoElement>();
            let sentRequestId = '';
            let onEvent: ((event: AiAgentEvent) => void) | undefined;
            let mode: 'pending' | 'resuming' | 'error' | 'meta' = 'pending';
            const sendCollaborationAsk = vi.fn((_ask, reqId?: string) => {
                sentRequestId = reqId ?? 'req-1';
                return sentRequestId;
            });
            const originalFetch = fetchMock.getMockImplementation()!;
            fetchMock.mockImplementation((url: string, init?: RequestInit) => {
                if (url.startsWith('/api/my/ai-agent-session?session=')) {
                    if (mode === 'pending' || mode === 'resuming') {
                        return mockOk({
                            sessionId: 'root-1',
                            active: false,
                            decisionPause: { kind: 'owner_question', requestId: 'wait', awaitingOwner: mode === 'pending' },
                            messages: [
                                { id: sentRequestId, role: 'user', text: 'Do thing' },
                                { id: 'asst-1', role: 'assistant', text: 'Working on it...' },
                            ],
                        });
                    }
                    if (mode === 'error') {
                        return mockOk({
                            sessionId: 'root-1',
                            active: false,
                            terminalError: { message: 'model quota exceeded' },
                            messages: [
                                { id: sentRequestId, role: 'user', text: 'Do thing' },
                                { id: 'asst-1', role: 'assistant', text: 'Working on it...' },
                                { id: 'receipt', role: 'tool_result', toolCallId: 'question-1', toolOk: true },
                                { id: 'legacy', role: 'tool_result', toolCallId: 'legacy-1', toolStatus: 'partial', toolOk: false },
                                { id: 'write', role: 'tool_result', toolCallId: 'write-1', toolStatus: 'unverified', toolOk: true },
                            ],
                        });
                    }
                    return mockOk({
                        sessionId: 'root-1',
                        active: false,
                        terminalError: null,
                        messages: [
                            { id: sentRequestId, role: 'user', text: 'Open calc' },
                            {
                                id: 'asst-2',
                                role: 'assistant',
                                text: '计算器已打开。\n```desktop_assist_meta\n{"annotations":[]}\n```',
                                finalAnswer: true,
                            },
                        ],
                    });
                }
                return originalFetch(url, init);
            });

            const { unmount } = render(
                <div>
                    <video ref={videoRef} />
                    <DesktopAssistancePanel
                        {...makeBaseProps()}
                        videoRef={videoRef}
                        sendCollaborationAsk={sendCollaborationAsk}
                        subscribeAiAgentEvent={handler => { onEvent = handler; return () => { onEvent = undefined; }; }}
                    />
                </div>,
            );
            await screen.findByTestId('desktop-assist-risk-card');
            fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
            fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Do thing' } });
            fireEvent.click(screen.getByRole('button', { name: 'Send' }));
            await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(1));
            act(() => onEvent?.({ request_id: sentRequestId, seq: 1, kind: 'tool_started', tool_call_id: 'question-1', tool_name: 'ask_user' } as AiAgentEvent));
            expect(screen.getByText('running')).toBeInTheDocument();
            act(() => onEvent?.({ request_id: sentRequestId, seq: 2, kind: 'tool_started', tool_call_id: 'write-1', tool_name: 'desktop_run_ui_actions' } as AiAgentEvent));
            act(() => onEvent?.({ request_id: sentRequestId, seq: 3, kind: 'tool_finished', tool_call_id: 'legacy-1', tool_name: 'desktop_run_ui_actions', tool_ok: true } as AiAgentEvent));
            expect(screen.getByText('ok')).toBeInTheDocument();

            await act(async () => {
                await vi.advanceTimersByTimeAsync(5200);
            });
            expect(screen.getByText('Answer the question in the conversation.')).toBeInTheDocument();
            mode = 'resuming';
            fireEvent.focus(window);
            await screen.findByText('Resuming collaboration…');
            mode = 'error';
            await act(async () => { await vi.advanceTimersByTimeAsync(2600); });
            await waitFor(() => expect(screen.getByRole('alert')).toHaveTextContent('model quota exceeded'));
            expect(screen.getByText('Failed')).toBeInTheDocument();
            expect(screen.getByText('ok')).toBeInTheDocument();
            expect(screen.getByText('Unverified')).toBeInTheDocument();
            expect(screen.getByText('Partially executed')).toBeInTheDocument();
            expect(screen.queryByText('running')).not.toBeInTheDocument();
            expect(screen.queryByText('Working on it...')).not.toBeInTheDocument();
            unmount();

            mode = 'meta';
            render(
                <div>
                    <video ref={videoRef} />
                    <DesktopAssistancePanel
                        {...makeBaseProps()}
                        videoRef={videoRef}
                        sendCollaborationAsk={sendCollaborationAsk}
                        subscribeAiAgentEvent={vi.fn(() => () => {})}
                    />
                </div>,
            );
            await screen.findByTestId('desktop-assist-risk-card');
            fireEvent.click(screen.getByRole('button', { name: 'Acknowledge risk & continue' }));
            fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Open calc' } });
            fireEvent.click(screen.getByRole('button', { name: 'Send' }));
            await waitFor(() => expect(sendCollaborationAsk).toHaveBeenCalledTimes(2));

            await act(async () => {
                await vi.advanceTimersByTimeAsync(2600);
            });
            await waitFor(() => expect(screen.getByText('计算器已打开。')).toBeInTheDocument());
            expect(screen.queryByText(/desktop_assist_meta/)).not.toBeInTheDocument();
        } finally {
            vi.useRealTimers();
        }
    });
});
