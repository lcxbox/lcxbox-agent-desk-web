import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { AgentImages } from './agent-images';
import { AgentReasoning } from './agent-reasoning';
import { AgentToolCall } from './agent-tool-call';
import { AgentToolGroup } from './agent-tool-group';
import { deleteAgentImage, getAgentImage, listAgentImages } from '@/services/clients';
import type { AiAgentVisualEvidence } from './ai-agent-event';
import type { AiAgentMessage, AiAgentToolActivity } from './use-ai-agent-chat';
vi.mock('@/services/clients', () => ({ deleteAgentImage: vi.fn(), getAgentImage: vi.fn(), listAgentImages: vi.fn() }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string, values?: { count?: number; time?: string }) =>
    values?.time !== undefined ? `${key}:${values.time}` : values?.count === undefined ? key : `${key}:${values.count}` }) }));
const frame: AiAgentVisualEvidence = {
    content: { kind: 'artifact', artifact_id: 'visual-image', media_type: 'image/png', sha256: 'a'.repeat(64), size_bytes: 3 },
    schema_version: 1, evidence_id: 'visual-image', conversation_id: 'stored-run', focus_input_revision: 1,
    turn_id: 'turn', tool_call_id: 'capture-call', frame_id: 'frame', phase: 'observation', status: 'available',
    captured_at_unix_ms: 1000, expires_at_unix_ms: null, device_id: 'device', size_bytes: 3, media_type: 'image/png',
};
const advance = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms).then(() => undefined));

beforeEach(() => {
    vi.mocked(listAgentImages).mockResolvedValue({ data: [frame], success: true, code: 0 });
    vi.mocked(getAgentImage).mockResolvedValue(new Blob(['image'], { type: 'image/png' }) as never);
    vi.mocked(deleteAgentImage).mockResolvedValue({ data: true, success: true, code: 0 });
    URL.createObjectURL = vi.fn(() => 'blob:stored-image');
    URL.revokeObjectURL = vi.fn();
});
afterEach(() => { cleanup(); vi.clearAllMocks(); vi.unstubAllGlobals(); });
describe('durable agent images', () => {
    it('keeps image reading but hides deletion in read-only conversation mode', async () => {
        render(<AgentImages sessionId="stored-run" evidence={[]} readOnly />);
        fireEvent.click(await screen.findByRole('button', { name: 'pages.aiAgent.imageOpen' }));
        expect(await screen.findByRole('img')).toBeVisible();
        expect(screen.queryByRole('button', { name: 'pages.aiAgent.imageDelete' })).toBeNull();
        expect(deleteAgentImage).not.toHaveBeenCalled();
    });

    it('labels the stored observation record time and preserves it when reopening', async () => {
        const recordedAt = Date.UTC(2026, 9, 10, 12, 30);
        vi.mocked(listAgentImages).mockResolvedValue({ data: [{ ...frame, captured_at_unix_ms: recordedAt }], success: true, code: 0 });
        const view = render(<AgentImages sessionId="stored-run" evidence={[]} />);
        const text = `pages.aiAgent.imageRecordedAt:${new Date(recordedAt).toLocaleString()}`;
        expect(await screen.findByText(text)).toBeTruthy();
        expect(screen.queryByText('pages.aiAgent.imageTimeUnrecorded')).toBeNull();
        view.unmount();
        render(<AgentImages sessionId="stored-run" evidence={[]} />);
        expect(await screen.findByText(text)).toBeTruthy();
    });

    it.each([0, -1, Number.NaN, Number.POSITIVE_INFINITY, Number.MAX_SAFE_INTEGER + 1, 8_640_000_000_000_001])(
        'shows time not recorded for invalid timestamp %s instead of an epoch or invalid date', async capturedAt => {
            vi.mocked(listAgentImages).mockResolvedValue({ data: [{ ...frame, captured_at_unix_ms: capturedAt }], success: true, code: 0 });
            render(<AgentImages sessionId="stored-run" evidence={[]} />);
            expect(await screen.findByText('pages.aiAgent.imageTimeUnrecorded')).toBeTruthy();
            expect(screen.queryByText(/pages.aiAgent.imageRecordedAt/)).toBeNull();
            expect(screen.queryByText(/1970|1969|Invalid Date/)).toBeNull();
        },
    );

    it('does not load durable pixels while listing conversation history', async () => {
        render(<AgentImages sessionId="stored-run" evidence={[]} />);
        await screen.findByRole('button', { name: 'pages.aiAgent.imageOpen' });
        expect(getAgentImage).not.toHaveBeenCalled();
        expect(screen.queryByRole('img')).toBeNull();
    });
    it('shows saved observation timing without loading pixels or promoting the frame to fresh', async () => {
        vi.mocked(listAgentImages).mockResolvedValue({ data: [{ ...frame, frame_observation: {
            freshness: 'latest_observed', received_at_unix_ms: 1000, receipt_age_ms: 2500,
        } }], success: true, code: 0 });
        render(<AgentImages sessionId="stored-run" evidence={[]} />);
        expect(await screen.findByText('pages.aiAgent.observation.latestObservedWithAge')).toBeVisible();
        expect(screen.queryByText('pages.aiAgent.observation.historicalFrame')).toBeNull();
        expect(screen.queryByText('pages.aiAgent.observation.sourceTimeUnavailable')).toBeNull();
        expect(screen.queryByText('pages.aiAgent.observation.freshFrame')).toBeNull();
        expect(getAgentImage).not.toHaveBeenCalled();
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.imageOpen' }));
        await screen.findByRole('img');
        expect(screen.getByText('pages.aiAgent.observation.latestObservedWithAge')).toBeVisible();
        expect(screen.queryByText('pages.aiAgent.observation.freshFrame')).toBeNull();
    });
    it('inserts each screenshot after its tool record and before the next reply', async () => {
        render(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'question', role: 'user', text: 'Capture the window' },
            { id: 'capture', role: 'tool_call', toolCallId: 'capture-call', text: 'Screenshot tool' },
            { id: 'answer', role: 'assistant', text: 'The result is visible' },
        ]} renderMessage={message => <p>{message.text}</p>} />);
        const image = await screen.findByRole('img');
        expect(screen.getByText('Screenshot tool').compareDocumentPosition(image) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
        expect(image.compareDocumentPosition(screen.getByText('The result is visible')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
        expect(screen.queryByText('pages.aiAgent.imageEarlier')).toBeNull();
    });
    it('moves an older screenshot to its tool when earlier messages are loaded without duplicating it', async () => {
        const renderMessage = (message: { text: string }) => <p>{message.text}</p>;
        const view = render(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'answer', role: 'assistant', text: 'Later reply' },
        ]} renderMessage={renderMessage} />);
        fireEvent.click(await screen.findByRole('button', { name: /pages.aiAgent.imageEarlier/ }));
        fireEvent.click(await screen.findByRole('button', { name: 'pages.aiAgent.imageOpen' }));
        await screen.findByRole('img');
        expect(screen.getByText('pages.aiAgent.imageEarlier')).toBeTruthy();
        view.rerender(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'capture', role: 'tool_call', toolCallId: 'capture-call', text: 'Earlier capture' },
            { id: 'answer', role: 'assistant', text: 'Later reply' },
        ]} renderMessage={renderMessage} />);
        await waitFor(() => expect(screen.queryByText('pages.aiAgent.imageEarlier')).toBeNull());
        const button = await screen.findByRole('button', { name: 'pages.aiAgent.imageOpen' });
        expect(screen.getAllByRole('button', { name: 'pages.aiAgent.imageOpen' })).toHaveLength(1);
        expect(screen.getByText('Earlier capture').compareDocumentPosition(button) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
        expect(getAgentImage).toHaveBeenCalledTimes(2);
    });
    it('uses the server turn when a screenshot has no tool call and splits adjacent turns', async () => {
        const turnFrame = { ...frame, tool_call_id: '' };
        vi.mocked(listAgentImages).mockResolvedValue({ data: [turnFrame], success: true, code: 0 });
        render(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'first', role: 'tool_call', toolCallId: 'other-call', turnId: 'earlier-turn', text: 'First' },
            { id: 'second', role: 'tool_call', toolCallId: 'another-call', turnId: 'turn', text: 'Second' },
            { id: 'answer', role: 'assistant', turnId: 'turn', text: 'Answer' },
        ]} renderMessage={message => <p>{message.text}</p>}
            renderToolGroup={group => <p>{group.map(message => message.text).join(', ')}</p>} />);
        expect(await screen.findByText('First')).toBeTruthy();
        expect(screen.getByText('Second')).toBeTruthy();
        expect(screen.queryByText('First, Second')).toBeNull();
        expect(screen.queryByText('pages.aiAgent.imageEarlier')).toBeNull();
        const imageButton = await screen.findByRole('button', { name: 'pages.aiAgent.imageOpen' });
        expect(screen.getByText('Second').compareDocumentPosition(imageButton) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
        expect(imageButton.compareDocumentPosition(screen.getByText('Answer')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    });
    it('keeps a screenshot with an unloaded explicit tool call in materials', async () => {
        render(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'second', role: 'tool_call', toolCallId: 'another-call', turnId: 'turn', text: 'Second' },
        ]} renderMessage={message => <p>{message.text}</p>} />);
        expect(await screen.findByRole('button', { name: /pages.aiAgent.imageEarlier/ })).toBeTruthy();
        expect(screen.queryByRole('button', { name: 'pages.aiAgent.imageOpen' })).toBeNull();
    });
    it('loads persisted images without any live preview and releases pixel URLs', async () => {
        const view = render(<AgentImages sessionId="stored-run" evidence={[]} />);
        fireEvent.click(await screen.findByRole('button', { name: 'pages.aiAgent.imageOpen' }));
        const image = await screen.findByRole('img');
        expect(image.getAttribute('src')).toBe('blob:stored-image');
        expect(getAgentImage).toHaveBeenCalledWith({ session: 'stored-run', attachment: 'visual-image' }, expect.objectContaining({ responseType: 'blob' }));
        view.unmount();
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:stored-image');
    });
    it('removes deleted attachments even when a stale snapshot still contains them', async () => {
        const view = render(<AgentImages sessionId="stored-run" evidence={[frame]} />);
        fireEvent.click(await screen.findByRole('button', { name: 'pages.aiAgent.imageOpen' }));
        await screen.findByRole('img');
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.imageDelete' }));
        expect(deleteAgentImage).not.toHaveBeenCalled();
        fireEvent.click(screen.getByRole('button', { name: 'common.confirm' }));
        await waitFor(() => expect(screen.queryByRole('img')).toBeNull());
        view.rerender(<AgentImages sessionId="stored-run" evidence={[{ ...frame }]} />);
        await waitFor(() => expect(listAgentImages).toHaveBeenCalledTimes(2));
        expect(screen.queryByRole('img')).toBeNull();
    });
    it('does not restore an owner-deleted image from a stale session after reopening', async () => {
        vi.mocked(listAgentImages).mockResolvedValue({ data: [], success: true, code: 0 });
        render(<AgentImages sessionId="stored-run" evidence={[frame]} />);
        await waitFor(() => expect(listAgentImages).toHaveBeenCalledTimes(1));
        expect(getAgentImage).not.toHaveBeenCalled();
        expect(screen.queryByRole('img')).toBeNull();
    });
    it('reads the image list again after a failure, a bounded number of times', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(listAgentImages).mockRejectedValue(new Error('offline'));
            render(<AgentImages sessionId="stored-run" evidence={[]} />);
            await advance(0);
            expect(listAgentImages).toHaveBeenCalledTimes(1);
            expect(screen.getByText('pages.aiAgent.imageUnavailable')).toBeTruthy();
            await advance(2_000);
            expect(listAgentImages).toHaveBeenCalledTimes(2);
            await advance(4_000);
            expect(listAgentImages).toHaveBeenCalledTimes(3);
            await advance(8_000);
            expect(listAgentImages).toHaveBeenCalledTimes(4);
            // Automatic reads stop after the last delay.
            await advance(60_000);
            expect(listAgentImages).toHaveBeenCalledTimes(4);
            vi.mocked(listAgentImages).mockResolvedValue({ data: [frame], success: true, code: 0 });
            fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.imageRetry' }));
            await advance(0);
            expect(listAgentImages).toHaveBeenCalledTimes(5);
            expect(screen.queryByText('pages.aiAgent.imageUnavailable')).toBeNull();
            expect(screen.getByRole('button', { name: 'pages.aiAgent.imageOpen' })).toBeTruthy();
        } finally {
            vi.useRealTimers();
        }
    });
    it('stops retrying a session that is no longer shown', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(listAgentImages).mockRejectedValue(new Error('offline'));
            const view = render(<AgentImages sessionId="stored-run" evidence={[]} />);
            await advance(0);
            view.unmount();
            await advance(20_000);
            expect(listAgentImages).toHaveBeenCalledTimes(1);
        } finally {
            vi.useRealTimers();
        }
    });
    it('does not treat an unavailable attachment as a retained live preview', async () => {
        vi.mocked(getAgentImage).mockRejectedValue(new Error('not found'));
        render(<AgentImages sessionId="stored-run" evidence={[{ ...frame, preview_data_url: 'data:image/png;base64,AQID' }]} />);
        fireEvent.click(await screen.findByRole('button', { name: 'pages.aiAgent.imageOpen' }));
        await screen.findByText('pages.aiAgent.imageUnavailable');
        expect(screen.queryByRole('img')).toBeNull();
    });
});

describe('agent activity folding', () => {
    const renderMessage = (message: { text: string }) => <p>{message.text}</p>;
    const renderReasoning = (message: { reasoning?: string | null }) => <details><summary>Thinking</summary>{message.reasoning}</details>;
    const renderToolGroup = (group: { text: string }[]) => <details><summary>Tools</summary>{group.map(item => <p key={item.text}>{item.text}</p>)}</details>;

    it('folds multiple activities between agent bodies and keeps nested disclosures independent', async () => {
        vi.mocked(listAgentImages).mockResolvedValue({ data: [], success: true, code: 0 });
        render(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'first', role: 'assistant', text: 'First answer' },
            { id: 'capture', role: 'tool_call', turnId: 'turn', toolCallId: 'capture-call', text: 'Capture tool' },
            { id: 'result', role: 'tool_result', turnId: 'turn', toolCallId: 'capture-call', text: 'Capture result' },
            { id: 'second', role: 'assistant', text: 'Second answer', reasoning: 'Checked the image' },
        ]} renderMessage={renderMessage} renderReasoning={renderReasoning} renderToolGroup={renderToolGroup} />);
        const outer = screen.getByRole('button', { name: 'pages.aiAgent.activityGroup:2' });
        expect(outer.getAttribute('data-state')).toBe('closed');
        expect(screen.queryByRole('button', { name: 'pages.aiAgent.imageOpen' })).toBeNull();
        fireEvent.click(outer);
        expect(outer.getAttribute('data-state')).toBe('open');
        expect(screen.getByText('Tools').closest('details')?.open).toBe(false);
        expect(screen.getByText('Thinking').closest('details')?.open).toBe(false);
        expect(screen.getByText('Capture tool').compareDocumentPosition(screen.getByText('Checked the image')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
        expect(screen.getByText('Checked the image').compareDocumentPosition(screen.getByText('Second answer')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    });

    it('updates the collapsed failure count once per call across tool groups without reopening', () => {
        const messages: AiAgentMessage[] = [
            { id: 'start', role: 'assistant', text: 'Checking' },
            { id: 'first', role: 'tool_call', toolCallId: 'read', turnId: 'one', text: 'Read' },
            { id: 'second', role: 'tool_call', toolCallId: 'list', turnId: 'two', text: 'List' },
            { id: 'thought', role: 'assistant', text: '', reasoning: 'Next step' },
        ];
        const tools: AiAgentToolActivity[] = ['read', 'list'].map(callId => ({
            callId, name: 'file_read_text', status: 'running', argumentsJson: '{}', output: null,
        }));
        const conversation = (records: AiAgentMessage[], latest: AiAgentToolActivity[]) =>
            <AgentImages evidence={[]} messages={records} toolByCallId={new Map(latest.map(tool => [tool.callId, tool]))}
                renderMessage={renderMessage} renderReasoning={renderReasoning} renderToolGroup={renderToolGroup} />;
        const view = render(conversation(messages, tools));
        const group = screen.getByRole('button', { name: 'pages.aiAgent.activityGroup:3' });
        fireEvent.click(group);
        view.rerender(conversation([...messages,
            { id: 'receipt', role: 'tool_result', toolCallId: 'read', turnId: 'one', text: 'Unavailable' },
        ], tools.map(tool => ({ ...tool, status: 'failed', output: 'Unavailable' }))));
        expect(screen.getByRole('button', { name: 'pages.aiAgent.activityGroup:3 · pages.aiAgent.activityFailed:2' })).toBe(group);
        expect(group.getAttribute('data-state')).toBe('closed');
        fireEvent.click(group);
        expect(group.getAttribute('data-state')).toBe('open');
        expect(group.textContent).toContain('pages.aiAgent.activityFailed:2');
    });

    it('keeps unknown results, approvals and decisions out of the adjacent failure count', () => {
        const failed = { name: 'inspect', status: 'failed' as const, argumentsJson: '{}', output: 'Unavailable' };
        const tools: AiAgentToolActivity[] = [
            { ...failed, callId: 'error' },
            { ...failed, callId: 'success', status: 'ok' },
            { ...failed, callId: 'unknown', toolStatus: 'unknown', output: JSON.stringify({ work_id: 'work', action_request_id: 'unknown',
                execution_generation: 'generation', result: 'outcome_unknown', facts: [] }) },
            { ...failed, callId: 'decision', decision: { kind: 'skill', requestId: 'p1', state: 'pending' } },
            { ...failed, callId: 'skip', toolStatus: 'skipped', output: 'not executed: waiting for user permission decision' },
            { ...failed, callId: 'review', permissionReview: { state: 'denied' } },
        ];
        const calls = tools.map(({ callId }): AiAgentMessage => ({ id: callId, role: 'tool_call', toolCallId: callId, text: callId }));
        render(<AgentImages evidence={[]} toolByCallId={new Map(tools.map(tool => [tool.callId, tool]))} messages={[
            { id: 'a', role: 'assistant', text: 'First' }, ...calls.slice(0, 2),
            { id: 'b', role: 'assistant', text: 'Second' }, ...calls.slice(2),
            { id: 'c', role: 'assistant', text: 'Third' },
        ]} renderMessage={renderMessage} renderToolGroup={group =>
            <AgentToolGroup messages={group} tools={tools} renderMessage={renderMessage} />} />);
        expect(screen.getByRole('button', { name: 'pages.aiAgent.activityGroup:2 · pages.aiAgent.activityFailed:1' })).toBeTruthy();
        expect(screen.getByRole('button', { name: 'pages.aiAgent.activityGroup:4' })).toBeTruthy();
        expect(screen.getAllByText('pages.aiAgent.workspace.toolGroupFailed:1')).toHaveLength(1);
    });

    it('expands a screenshot process and displays its thumbnail while keeping sibling tools and reasoning folded', async () => {
        const tools = [
            { callId: 'read-call', name: 'desktop_inspect_ui', status: 'ok' as const, argumentsJson: '{}', output: 'UI result' },
            { callId: 'capture-call', name: 'desktop_capture_screen', status: 'ok' as const, argumentsJson: '{}', output: 'Capture result' },
        ];
        render(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'first', role: 'assistant', text: 'First answer' },
            { id: 'read', role: 'tool_call', turnId: 'read-turn', toolCallId: 'read-call', text: '' },
            { id: 'capture', role: 'tool_call', turnId: 'turn', toolCallId: 'capture-call', text: '' },
            { id: 'second', role: 'assistant', text: 'Second answer', reasoning: 'Checked the image' },
        ]} renderMessage={message => message.role === 'tool_call'
            ? <AgentToolCall tool={tools.find(tool => tool.callId === message.toolCallId)} running={false} /> : renderMessage(message)}
            renderReasoning={message => <AgentReasoning text={message.reasoning} />}
            renderToolGroup={group => <AgentToolGroup messages={group} tools={tools}
                renderMessage={message => <AgentToolCall tool={tools.find(tool => tool.callId === message.toolCallId)} running={false} />} />} />);
        const image = await screen.findByRole('img', { name: 'pages.aiAgent.visualEvidenceAlt' });
        expect(image.closest('[data-state="closed"]')).toBeNull();
        const outer = screen.getByRole('button', { name: 'pages.aiAgent.activityGroup:3' });
        expect(outer.getAttribute('data-state')).toBe('open');
        expect(screen.getAllByRole('button', { name: /pages.aiAgent.workspace.toolGroup:1/ })).toHaveLength(2);
        for (const button of screen.getAllByRole('button', { name: /pages.aiAgent.workspace.toolGroup:1/ })) {
            expect(button.getAttribute('data-state')).toBe('closed');
        }
        expect(screen.getByRole('button', { name: 'pages.aiAgent.reasoning' }).getAttribute('data-state')).toBe('closed');
        expect(screen.getByText('Checked the image').closest('[data-state="closed"]')).toBeTruthy();
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.imageOpen' }));
        expect(await screen.findByRole('dialog')).toBeVisible();
    });

    it('shows a late screenshot in the first completed process and preserves a subsequent manual collapse', async () => {
        let resolveImages!: (value: Awaited<ReturnType<typeof listAgentImages>>) => void;
        vi.mocked(listAgentImages).mockReturnValue(new Promise(resolve => { resolveImages = resolve; }));
        const messages = [
            { id: 'question', role: 'user' as const, text: 'Look at the screen' },
            { id: 'thought', role: 'assistant' as const, text: '', reasoning: 'Capture the display.' },
            { id: 'capture', role: 'tool_call' as const, turnId: 'turn', toolCallId: 'capture-call', text: 'Capture tool' },
            { id: 'result', role: 'tool_result' as const, turnId: 'turn', toolCallId: 'capture-call', text: 'Capture result' },
            { id: 'answer', role: 'assistant' as const, text: 'Screen summary' },
        ];
        const evidence: AiAgentVisualEvidence[] = [];
        const view = render(<AgentImages sessionId="stored-run" evidence={evidence} messages={messages}
            renderMessage={renderMessage} renderReasoning={renderReasoning} renderToolGroup={renderToolGroup} />);
        const outer = screen.getByRole('button', { name: 'pages.aiAgent.activityGroup:2' });
        expect(outer.getAttribute('data-state')).toBe('closed');
        resolveImages({ data: [frame], success: true, code: 0 });
        const thumbnail = await screen.findByRole('img', { name: 'pages.aiAgent.visualEvidenceAlt' });
        expect(thumbnail).toBeVisible();
        expect(outer.closest('[data-slot="disclosure"]')?.contains(thumbnail)).toBe(true);
        expect(outer.getAttribute('data-state')).toBe('open');
        fireEvent.click(outer);
        expect(outer.getAttribute('data-state')).toBe('closed');
        view.rerender(<AgentImages sessionId="stored-run" evidence={evidence}
            messages={messages.map(message => message.id === 'answer' ? { ...message, text: 'Updated answer' } : message)}
            renderMessage={renderMessage} renderReasoning={renderReasoning} renderToolGroup={renderToolGroup} />);
        expect(outer.getAttribute('data-state')).toBe('closed');
        expect(screen.getByAltText('pages.aiAgent.visualEvidenceAlt').closest('[data-state="closed"]')).toBeTruthy();
        expect(getAgentImage).toHaveBeenCalledTimes(1);
    });

    it('keeps a single activity visible and folds two calls even when they share one tool group', () => {
        vi.mocked(listAgentImages).mockResolvedValue({ data: [], success: true, code: 0 });
        const view = render(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'first', role: 'assistant', text: 'First' },
            { id: 'only-call', role: 'tool_call', turnId: 'one', toolCallId: 'one', text: 'One call' },
            { id: 'second', role: 'assistant', text: 'Second' },
        ]} renderMessage={renderMessage} renderToolGroup={renderToolGroup} />);
        expect(screen.queryByRole('button', { name: /pages.aiAgent.activityGroup/ })).toBeNull();
        view.rerender(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'first', role: 'assistant', text: 'First' },
            { id: 'call-one', role: 'tool_call', turnId: 'one', toolCallId: 'one', text: 'One call' },
            { id: 'call-two', role: 'tool_call', turnId: 'one', toolCallId: 'two', text: 'Two calls' },
            { id: 'second', role: 'assistant', text: 'Second' },
        ]} renderMessage={renderMessage} renderToolGroup={renderToolGroup} />);
        expect(screen.getAllByRole('button', { name: 'pages.aiAgent.activityGroup:2' })).toHaveLength(1);
    });

    it('keeps prose sent with a tool call visible and groups the work after it', () => {
        const messages: AiAgentMessage[] = [
            { id: 'question', role: 'user', text: 'Check the disk' },
            { id: 'plan', role: 'assistant', text: 'I will check free space.', reasoning: 'Inspect the current usage.' },
            { id: 'call', role: 'tool_call', toolCallId: 'disk', text: 'Disk tool input', contextBoundaryIds: ['plan'] },
            { id: 'result', role: 'tool_result', toolCallId: 'disk', text: '41 GB free' },
            { id: 'thought', role: 'assistant', text: '', reasoning: 'Check the mount too.' },
            { id: 'mount', role: 'tool_call', toolCallId: 'mount', text: 'Mount tool input' },
        ];
        const renderConversation = (records: AiAgentMessage[]) => <AgentImages evidence={[]} messages={records}
            renderMessage={renderMessage} renderReasoning={renderReasoning} renderToolGroup={renderToolGroup} />;
        const view = render(renderConversation(messages));
        const group = screen.getByRole('button', { name: 'pages.aiAgent.activityGroup:3' });
        expect(group.getAttribute('data-state')).toBe('open');
        const panel = group.closest('[data-slot="disclosure"]');
        const prose = screen.getByText('I will check free space.');
        expect(panel?.contains(prose)).toBe(false);
        expect(prose.closest('[data-slot="disclosure"]')).toBeNull();
        const input = screen.getByText('Disk tool input');
        expect(panel?.contains(input)).toBe(true);
        expect(panel?.contains(screen.getByText('Check the mount too.'))).toBe(true);
        expect(prose.compareDocumentPosition(input) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

        view.rerender(renderConversation([...messages,
            { id: 'mount-result', role: 'tool_result', toolCallId: 'mount', text: '/data mounted' },
            { id: 'answer', role: 'assistant', text: 'The disk has 41 GB free.' },
        ]));
        expect(screen.getByRole('button', { name: 'pages.aiAgent.activityGroup:3' })).toBe(group);
        expect(group.getAttribute('data-state')).toBe('closed');
        expect(panel?.contains(screen.getByText('The disk has 41 GB free.'))).toBe(false);
        expect(panel?.contains(screen.getByText('I will check free space.'))).toBe(false);
    });

    it('does not group across a user message and keeps the last process open', () => {
        vi.mocked(listAgentImages).mockResolvedValue({ data: [], success: true, code: 0 });
        render(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'early', role: 'tool_call', turnId: 'start', toolCallId: 'early', text: 'Early call' },
            { id: 'first', role: 'assistant', text: 'First' },
            { id: 'call-one', role: 'tool_call', turnId: 'one', toolCallId: 'one', text: 'First call' },
            { id: 'question', role: 'user', text: 'New question' },
            { id: 'call-two', role: 'tool_call', turnId: 'two', toolCallId: 'two', text: 'Second call' },
            { id: 'second', role: 'assistant', text: 'Second' },
            { id: 'call-three', role: 'tool_call', turnId: 'three', toolCallId: 'three', text: 'Unfinished call' },
            { id: 'thought', role: 'assistant', text: '', reasoning: 'Still thinking' },
        ]} renderMessage={renderMessage} renderReasoning={renderReasoning} renderToolGroup={renderToolGroup} />);
        const groups = screen.getAllByRole('button', { name: /pages.aiAgent.activityGroup/ });
        expect(groups).toHaveLength(1);
        expect(groups[0].getAttribute('data-state')).toBe('open');
        const panel = groups[0].closest('[data-slot="disclosure"]');
        for (const text of ['Early call', 'First call', 'New question', 'Second call']) {
            expect(panel?.contains(screen.getByText(text))).toBe(false);
        }
        expect(panel?.contains(screen.getByText('Unfinished call'))).toBe(true);
        expect(panel?.contains(screen.getByText('Still thinking'))).toBe(true);
    });
    it('keeps a committed goal-review reason outside folded tool activity', () => {
        vi.mocked(listAgentImages).mockResolvedValue({ data: [], success: true, code: 0 });
        render(<AgentImages sessionId="stored-run" evidence={[]} messages={[
            { id: 'first', role: 'assistant', text: 'Proposing a goal' },
            { id: 'one', role: 'tool_call', toolCallId: 'one', text: 'One' },
            { id: 'two', role: 'tool_call', toolCallId: 'two', text: 'Two' },
            { id: 'decision', role: 'goal_decision', text: 'The goal matches your request', goalDecision: { status: 'approved', reviewer: 'approval_ai' } },
            { id: 'next', role: 'assistant', text: 'Starting the approved goal' },
        ]} renderMessage={renderMessage} renderToolGroup={renderToolGroup} />);
        expect(screen.getByText('The goal matches your request').closest('[data-state="closed"]')).toBeNull();
    });

});
