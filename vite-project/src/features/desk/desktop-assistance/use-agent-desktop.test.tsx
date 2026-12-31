import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useState } from 'react';
import type { AiAgentEvent } from '../ai-agent-event';
import type { SignalingSubscriber } from '../use-desk-signaling';
import { SIGNALING_TYPE_CODE_DESKTOP_OBSERVATION_STATE_CHANGED } from '../constants';
import { DesktopComposer, DesktopSafetyControls } from './desktop-composer';
import { useAgentDesktop } from './use-agent-desktop';
import type { AgentDesktop } from './use-desktop-control';
import type { DesktopSubmission } from './api';
import { deskErrorCodeEnum } from '@/services/types';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

const media = vi.hoisted(() => ({
    capture: vi.fn(), detach: vi.fn(), change: () => {}, lose: () => {},
    dictate: vi.fn(), stopRecording: vi.fn(), speak: vi.fn(), stopPlayback: vi.fn(),
}));
vi.mock('./frame-capture', () => ({
    RemoteFrameMonitor: class {
        attach(_video: unknown, _stream: unknown, cb: { onChange: () => void; onTrackLost: () => void }) {
            media.change = cb.onChange;
            media.lose = cb.onTrackLost;
            return true;
        }
        detach = media.detach;
        captureJpegBlob = media.capture;
        getVideoTrackId() { return 'track'; }
    },
}));
vi.mock('./voice', () => ({
    DesktopDictationController: class { start = media.dictate; stop = media.stopRecording; },
    DesktopTtsPlayer: class { play = media.speak; stop = media.stopPlayback; },
}));

const ok = (data: unknown) => ({ ok: true, json: async () => ({ success: true, code: deskErrorCodeEnum.SUCCESS, data }) });
const source = { controller_connection_id: 'controller', connection_epoch: 'epoch' };
const initial = { execution_scope: 'executable', mode_revision: 0, control_revision: 4, paused: false };
const caps = { vision_available: true, asr_available: true, tts_available: true, annotations_supported: true };
const now = () => Date.now() + 60_000;
const bytes = new Blob(['frame pixels'], { type: 'image/jpeg' });
const upload = vi.fn();
const control = vi.fn();
const transcribe = vi.fn();
const api = vi.fn(async (url: string, init: RequestInit) => {
    if (url.endsWith('/capabilities')) return ok(caps);
    if (url.endsWith('/frame')) return upload(init.body, init.signal);
    const body = JSON.parse(String(init.body));
    if (url.endsWith('/preview')) return ok({ observation_id: 'permit', expires_at_unix_ms: now() });
    if (url.endsWith('/control')) return control(body);
    if (url.endsWith('/asr')) return transcribe(body);
    if (url.endsWith('/tts/ticket')) return ok({ observation_id: 'playback', play_generation: body.play_generation, ticket: 'once' });
    throw Error(url);
});

beforeEach(() => {
    vi.clearAllMocks();
    media.capture.mockResolvedValue({ width: 640, height: 400, blob: bytes, videoTrackId: 'track' });
    control.mockResolvedValue(ok(initial));
    transcribe.mockResolvedValue(ok({ text: 'my voice', utterance_id: 'speech-id', suspected_echo: true }));
    upload.mockImplementation(async (form: FormData) => {
        const meta = JSON.parse(await (form.get('meta') as Blob).text());
        return ok({ observation_id: 'permit', request_id: meta.request_id, frame_ref: { frame_ref_id: 'ref' } });
    });
    vi.stubGlobal('fetch', api);
});
afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
});

function harness() {
    let listener: SignalingSubscriber | undefined;
    const desktop = {
        signaling: {
            controllerConnectionId: 'controller', isConnected: true,
            subscribe: (cb: SignalingSubscriber) => { listener = cb; return () => { listener = undefined; }; },
        },
        connectionEpoch: 'epoch', open: true, minimized: false,
        videoRef: { current: document.createElement('video') }, remoteStream: {}, videoSource: 'display', videoReady: true,
        remoteMicActive: false, controls: { current: document.createElement('div') },
        onAnnotations: vi.fn(), onExpand: vi.fn(),
    } as unknown as AgentDesktop;
    const chat: Parameters<typeof useAgentDesktop>[2] = {
        conversationKey: 'ordinary', ensureConversation: () => 'conversation', readOnlySession: false,
        controlRevision: undefined, acceptedInput: null, stopping: false, turnRunning: false, deliveryState: null, messages: [],
    };
    const events: { current: ((event: AiAgentEvent) => void) | undefined } = { current: undefined };
    const view = renderHook(() => {
        const [question, edit] = useState('');
        return { ...useAgentDesktop(desktop, 'device', chat, events, question, edit), question, edit };
    });
    return { desktop, chat, ...view, revoke: (epoch: string) => listener?.({
        signaling_type: SIGNALING_TYPE_CODE_DESKTOP_OBSERVATION_STATE_CHANGED,
        signaling_data: { ...source, connection_epoch: epoch, revocation_generation: 8 },
    }), answer: (frame: string) => events.current?.({
        kind: 'answer', request_id: 'req', seq: 4, message_id: 'final',
        desktop_annotations: { frame_ref_id: frame, items: [{ id: 'box' }] },
    } as AiAgentEvent) };
}

const current = () => true;

describe('desktop inputs in the ordinary agent', () => {
    it('allows text without a video track and never opens media on its own', async () => {
        const { result, desktop, rerender } = harness();
        desktop.videoReady = false;
        rerender();
        await waitFor(() => expect(result.current.active).toBe(true));
        const dispatch = vi.fn(() => true);
        await act(() => result.current.send(current, dispatch));
        expect(dispatch).toHaveBeenCalledWith({ conversation: 'conversation', message: expect.any(String),
            desktop: { ...source, execution_scope: 'executable', mode_revision: 0, control_revision: 4 } });
        expect(media.capture).not.toHaveBeenCalled();
        expect(media.dictate).not.toHaveBeenCalled();
        expect(upload).not.toHaveBeenCalled();
        expect(api.mock.calls.map(([url]) => url.split('/').pop())).toEqual(['capabilities', 'control']);
    });

    it('uses the exact preview once with focus and client message ID, clearing only on acceptance', async () => {
        const { result, chat, desktop, rerender, answer, revoke } = harness();
        await waitFor(() => expect(result.current.active).toBe(true));
        await act(() => result.current.frame.take(true));
        expect(upload).not.toHaveBeenCalled();
        expect(result.current.locked).toBe(true);
        const focus = { x: 50, y: 25, width: 500, height: 600 };
        act(() => result.current.frame.setPreview({ ...result.current.frame.preview!, focus, selecting: false }));
        const send = vi.fn((_item: DesktopSubmission) => true);
        await act(() => result.current.send(current, send));
        expect(send).toHaveBeenCalledOnce();
        const submission = send.mock.calls[0][0];
        expect(submission.desktop.frame_ref_id).toBe('ref');
        expect(result.current.frame.preview?.image.blob).toBe(bytes);
        const form = upload.mock.calls[0][0] as FormData;
        expect(await (form.get('image') as Blob).text()).toBe('frame pixels');
        expect(JSON.parse(await (form.get('meta') as Blob).text())).toEqual({
            observation_id: 'permit', request_id: submission.message, ...source,
            frame_seq: 1, input_version: 1, input_kind: 'owner_new_request', trigger: 'initial',
            width: 640, height: 400, user_focus_region: focus, include_annotations: true,
        });
        expect(media.capture).toHaveBeenCalledOnce();
        chat.acceptedInput = { id: submission.message, question: 'draft' };
        rerender();
        expect(result.current.frame.preview).toBeUndefined();
        act(() => answer('other'));
        expect(desktop.onAnnotations).not.toHaveBeenCalledWith([{ id: 'box' }]);
        act(() => answer('ref'));
        expect(desktop.onAnnotations).toHaveBeenLastCalledWith([{ id: 'box' }]);
        act(() => revoke('old'));
        expect(desktop.onAnnotations).toHaveBeenLastCalledWith([{ id: 'box' }]);
        act(() => revoke('epoch'));
        expect(desktop.onAnnotations).toHaveBeenLastCalledWith([]);
        act(() => answer('ref'));
        expect(desktop.onAnnotations).toHaveBeenLastCalledWith([]);
    });

    it.each(['source', 'epoch', 'revoked', 'edited'])('rejects stale uploads after %s without falling back to text', async reason => {
        const { result, desktop, rerender, revoke } = harness();
        await waitFor(() => expect(result.current.active).toBe(true));
        await act(() => result.current.frame.take(false));
        let finish!: () => void;
        const original = upload.getMockImplementation()!;
        upload.mockImplementationOnce((form: FormData) => new Promise(resolve => {
            finish = () => resolve(original(form));
        }));
        const send = vi.fn(() => true);
        let pending!: Promise<void>;
        act(() => { pending = result.current.send(() => reason !== 'edited', send); });
        if (reason === 'source') desktop.videoSource = 'next';
        if (reason === 'epoch') desktop.connectionEpoch = 'next';
        if (reason === 'revoked') act(() => revoke('epoch'));
        rerender();
        await act(async () => { finish(); await pending; });
        expect(send).not.toHaveBeenCalled();
        expect(result.current.frame.expired).toBe(true);
        expect(result.current.prepare()).toBeUndefined();
        act(() => result.current.frame.invalidate());
        await waitFor(() => expect(result.current.locked).toBe(false));
        expect(media.capture).toHaveBeenCalledOnce();
    });

    it('tracks independent scope and pause revisions and requires a confirmed emergency response', async () => {
        const { result, desktop } = harness();
        await waitFor(() => expect(result.current.active).toBe(true));
        control.mockResolvedValueOnce(ok({ ...initial, mode_revision: 1, execution_scope: 'explain_only' }));
        act(() => result.current.command('set_scope', 'explain_only'));
        await waitFor(() => expect(result.current.prepare()?.desktop.execution_scope).toBe('explain_only'));
        expect(control).toHaveBeenLastCalledWith({ device_id: 'device', conversation_id: 'conversation', ...source,
            action: 'set_scope', expected_mode_revision: 0, expected_control_revision: 4, execution_scope: 'explain_only' });
        control.mockRejectedValueOnce(Error('Network'));
        fireEvent.keyDown(window, { key: 'Escape' });
        fireEvent.keyDown(window, { key: 'Escape' });
        await waitFor(() => expect(result.current.error).toBeTruthy());
        expect(result.current.unconfirmed).toBe(true);
        expect(result.current.prepare()).toBeUndefined();
        expect(control).toHaveBeenLastCalledWith(expect.objectContaining({ action: 'emergency_stop', expected_mode_revision: 1 }));
        control.mockResolvedValueOnce(ok({ ...initial, control_revision: 5, paused: true }));
        act(() => result.current.command('emergency_stop'));
        await waitFor(() => expect(result.current.unconfirmed).toBe(false));
        expect(result.current.control?.paused).toBe(true);
        expect(desktop.onAnnotations).toHaveBeenCalledWith([]);
    });

    it('keeps microphone and TTS opt-in, discards old callbacks and keeps dictation as an editable draft', async () => {
        const { result, desktop, rerender } = harness();
        await waitFor(() => expect(result.current.active).toBe(true));
        await act(() => result.current.speech.toggleMic());
        act(() => media.dictate.mock.calls[0][0].onUtterance('wav'));
        await waitFor(() => expect(result.current.question).toBe('my voice'));
        expect(transcribe).toHaveBeenCalledWith({ wav_base64: 'wav' });
        const send = vi.fn((_item: DesktopSubmission) => true);
        expect(send).not.toHaveBeenCalled();
        await act(() => result.current.send(current, send));
        expect(send.mock.calls[0][0].desktop).not.toHaveProperty('utterance_id');
        act(() => result.current.edit('adjusted'));
        await act(() => result.current.send(current, send));
        expect(send.mock.calls[1][0].desktop).not.toHaveProperty('utterance_id');
        await act(() => result.current.speech.play({ id: 'answer', turnId: 'turn' }));
        expect(media.speak).toHaveBeenCalledWith('playback', 'answer', 1, { ticket: 'once', messageId: 'answer', turnId: 'turn' });
        await act(() => result.current.speech.toggleMic());
        expect(media.stopPlayback).toHaveBeenCalled();
        desktop.remoteMicActive = true;
        rerender();
        act(() => media.dictate.mock.calls[1][0].onUtterance('late'));
        expect(transcribe).toHaveBeenCalledOnce();
        expect(result.current.question).toBe('adjusted');
    });

    it('appends short dictation to an existing draft and never sends its ASR credential', async () => {
        const { result } = harness();
        await waitFor(() => expect(result.current.active).toBe(true));
        transcribe.mockResolvedValueOnce(ok({ text: '42', utterance_id: 'short', allow_auto_submit: false }));
        act(() => result.current.edit('search for'));
        await act(() => result.current.speech.toggleMic());
        act(() => media.dictate.mock.calls[0][0].onUtterance('wav'));
        await waitFor(() => expect(result.current.question).toBe('search for 42'));
        const send = vi.fn((_item: DesktopSubmission) => true);
        await act(() => result.current.send(current, send));
        expect(send).toHaveBeenCalledOnce();
        expect(send.mock.calls[0][0].desktop).not.toHaveProperty('utterance_id');
    });

    it('keeps the safety controls outside the hidden composer and confirms screenshot replacement', async () => {
        const { result, desktop } = harness();
        await waitFor(() => expect(result.current.caps?.vision_available).toBe(true));
        desktop.minimized = true;
        const replace = vi.fn();
        render(<>
            <DesktopSafetyControls state={result.current} desktop={desktop} />
            <DesktopComposer state={result.current} desktop={desktop} deviceScreenshot disabled={false}
                steering={false} busy={false} replaceScreenshot={replace} />
        </>);
        expect(desktop.controls.current?.textContent).toContain('Emergency stop');
        fireEvent.click(screen.getByRole('button', { name: 'Attach current frame' }));
        expect(media.capture).not.toHaveBeenCalled();
        fireEvent.click(screen.getByRole('button', { name: 'Replace' }));
        await waitFor(() => expect(media.capture).toHaveBeenCalledOnce());
        expect(replace).toHaveBeenCalledOnce();
    });
});
