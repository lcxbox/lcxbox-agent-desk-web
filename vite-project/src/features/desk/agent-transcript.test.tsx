import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { useState } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AgentTranscript } from './agent-transcript';
import type { AiAgentMessage } from './use-ai-agent-chat';
import { deleteAgentImage, getAgentImage, listAgentAttachments } from '@/services/clients';

const { renders, markdownRenders, markdownProps } = vi.hoisted(() => ({
    renders: { count: 0 },
    markdownRenders: new Map<string, number>(),
    markdownProps: [] as Record<string, unknown>[],
}));

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key, i18n: { language: 'en' } }) }));
vi.mock('@/services/clients', () => ({
    deleteAgentAttachments: vi.fn(), getAgentAttachment: vi.fn(),
    deleteAgentImage: vi.fn(), getAgentImage: vi.fn(),
    listAgentAttachments: vi.fn(), readAgentAttachment: vi.fn(),
}));
vi.mock('react-markdown', () => ({
    default: ({ children, ...rest }: { children: string; [key: string]: unknown }) => {
        markdownRenders.set(children, (markdownRenders.get(children) ?? 0) + 1);
        markdownProps.push(rest);
        return <div>{children}</div>;
    },
}));
vi.mock('./agent-images', () => ({
    AgentImages: ({ messages, renderMessage }: {
        messages: AiAgentMessage[];
        renderMessage: (message: AiAgentMessage) => unknown;
    }) => {
        renders.count += 1;
        return messages.map(renderMessage);
    },
}));
afterEach(() => { cleanup(); vi.clearAllMocks(); markdownRenders.clear(); markdownProps.length = 0; });

const first = [{ id: 'm1', role: 'assistant', text: 'hello' }] as unknown as AiAgentMessage[];
const second = [...first, { id: 'm2', role: 'assistant', text: 'again' }] as unknown as AiAgentMessage[];
const tools: never[] = [];

function Page() {
    const [draft, setDraft] = useState('');
    const [messages, setMessages] = useState(first);
    return <>
        <textarea aria-label="draft" value={draft} onChange={event => setDraft(event.target.value)} />
        <button type="button" onClick={() => setMessages(second)}>more</button>
        <AgentTranscript sessionId="session-1" messages={messages} tools={tools} running={false} />
    </>;
}

describe('agent transcript', () => {
    it('does not re-render while the owner types, only when its messages change', () => {
        render(<Page />);
        const initial = renders.count;
        for (const text of ['h', 'he', 'hel', 'hell', 'hello']) {
            fireEvent.change(screen.getByLabelText('draft'), { target: { value: text } });
        }
        expect(renders.count).toBe(initial);
        fireEvent.click(screen.getByRole('button', { name: 'more' }));
        expect(renders.count).toBeGreaterThan(initial);
    });

    it('keeps existing assistant MarkdownContent memoized when a new message is appended', () => {
        const msg1: AiAgentMessage = {
            id: 'm1',
            role: 'assistant',
            text: 'First reply',
            citations: [{
                answer_message_id: 'm1',
                answer_revision: 1,
                source_id: 'src_h1a',
                source_revision: 1,
            }],
        };
        const { rerender } = render(
            <AgentTranscript sessionId="session-1" messages={[msg1]} tools={tools} running={false} />,
        );
        expect(markdownRenders.get('First reply')).toBe(1);

        const nextMessages: AiAgentMessage[] = [
            msg1,
            { id: 'm2', role: 'assistant', text: 'Second reply' },
        ];
        rerender(<AgentTranscript sessionId="session-1" messages={nextMessages} tools={tools} running={false} />);
        expect(markdownRenders.get('First reply')).toBe(1);
        expect(markdownRenders.get('Second reply')).toBe(1);
    });

    it('opens AgentAttachments filtered to a clicked uploaded file under a user message', async () => {
        vi.mocked(listAgentAttachments).mockResolvedValue({
            success: true,
            code: 0,
            data: {
                attachments: [{
                    attachment_id: 'att-user-1',
                    message_id: 'u1',
                    origin: 'owner_upload',
                    tool_call_id: null,
                    file_name: 'crash.log',
                    part: 'owner_upload',
                    kind: 'text',
                    media_type: 'text/plain',
                    original_bytes: 120,
                    stored_bytes: 120,
                    source_truncated: false,
                    storage_truncated: false,
                    created_at_unix_ms: 1000,
                    last_accessed_at_unix_ms: 1000,
                    status: 'evicted',
                    unavailable_at_unix_ms: 2000,
                }],
                used_bytes: 0,
                capacity_bytes: 104857600,
                cursor: null,
            },
        });
        const uploaded: AiAgentMessage[] = [{
            id: 'u1',
            role: 'user',
            text: 'Check this log',
            uploads: [{
                attachmentId: 'att-user-1',
                fileName: 'crash.log',
                mediaType: 'text/plain',
                sizeBytes: 120,
                lineCount: 3,
            }],
        }];
        render(<AgentTranscript sessionId="session-1" messages={uploaded} tools={tools} running={false} />);
        fireEvent.click(screen.getByRole('button', { name: /crash\.log/ }));
        await screen.findByText(/pages\.aiAgent\.attachments\.evicted/);
        expect(listAgentAttachments).toHaveBeenCalledWith({ session: 'session-1', before: undefined }, expect.anything());
    });

    it('renders owner image thumbnails, opens lightbox, deletes image, and opens device file chips', async () => {
        URL.createObjectURL = vi.fn(() => 'blob:owner-img-1');
        URL.revokeObjectURL = vi.fn();
        vi.mocked(getAgentImage).mockResolvedValue(new Blob([new Uint8Array([1, 2, 3])], { type: 'image/webp' }) as never);
        vi.mocked(deleteAgentImage).mockResolvedValue({ success: true, code: 0, data: true } as never);
        const onOpenDeviceFile = vi.fn();
        const messages: AiAgentMessage[] = [{
            id: 'u-media',
            role: 'user',
            text: 'Check these',
            uploads: [{
                attachmentId: 'att-img-1',
                fileName: 'diagram.webp',
                kind: 'image',
                mediaType: 'image/webp',
                sizeBytes: 2048,
                width: 800,
                height: 600,
            }],
            deviceUploads: [{
                uploadId: 'du-1',
                deviceRef: 'dev-1',
                fileName: 'report.pdf',
                canonicalPath: '/tmp/sessions/s1/report.pdf',
                sizeBytes: 5_000_000,
            }],
        }];

        render(
            <AgentTranscript
                sessionId="session-1"
                messages={messages}
                tools={tools}
                running={false}
                onOpenDeviceFile={onOpenDeviceFile}
            />,
        );

        const img = await screen.findByAltText('diagram.webp');
        expect(img).toHaveAttribute('src', 'blob:owner-img-1');
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.imageOpen' }));
        await screen.findByText('diagram.webp');
        fireEvent.click(screen.getByRole('button', { name: 'Close' }));

        fireEvent.click(screen.getByRole('button', { name: /report\.pdf/ }));
        expect(onOpenDeviceFile).toHaveBeenCalledWith(expect.objectContaining({
            deviceRef: 'dev-1',
            name: 'report.pdf',
            path: '/tmp/sessions/s1/report.pdf',
        }));
    });

    it('renders unmatched earlier notices before messages and matched notices inline after their anchor message', () => {
        const msgs = [
            { id: 'm1', role: 'assistant', text: 'first visible reply' },
            { id: 'm2', role: 'assistant', text: 'second visible reply' },
        ] as unknown as AiAgentMessage[];
        const notices = [
            {
                id: 'n-earlier',
                turnId: 't-old',
                kind: 'compacted' as const,
                afterMessageId: 'unloaded-older-msg',
                createdAt: '2026-12-11T06:40:00Z',
            },
            {
                id: 'n-inline',
                turnId: 't-mid',
                kind: 'compacted' as const,
                afterMessageId: 'm1',
                createdAt: '2026-12-11T06:44:00Z',
            },
        ];
        render(<AgentTranscript sessionId="session-1" messages={msgs} tools={tools} running={false} notices={notices} />);

        const earlierButton = screen.getByRole('button', { name: 'pages.aiAgent.contextNotice.earlier' });
        const contextNotices = screen.getAllByTestId('agent-context-notice');
        expect(contextNotices).toHaveLength(2);
        const inlineNotice = contextNotices[1];
        const firstMsg = screen.getByText('first visible reply');
        const secondMsg = screen.getByText('second visible reply');

        expect(earlierButton.compareDocumentPosition(firstMsg) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
        expect(firstMsg.compareDocumentPosition(inlineNotice) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
        expect(inlineNotice.compareDocumentPosition(secondMsg) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    });

    it('forwards device-file props in live mode and omits them when readOnly', () => {
        const msgs = [{ id: 'm1', role: 'assistant', text: 'See /srv/app/a.log' }] as unknown as AiAgentMessage[];
        const onOpenDeviceFile = vi.fn();
        const fileScope = {
            revision: 1,
            directories: [{
                requestId: 'd1',
                deviceRef: 'dev-a',
                path: '/srv/app',
                canonicalPath: '/srv/app',
                mode: 'read_only' as const,
                state: 'approved' as const,
                createdAt: '2026-12-11T00:00:00Z',
            }],
        };
        const readTool = [{
            callId: 'c1',
            name: 'read_text_file',
            status: 'completed' as const,
            argumentsJson: JSON.stringify({ directory_request_id: 'd1', relative_path: 'a.log' }),
            output: JSON.stringify({ ReadContext: { FileContentRead: { display_name: 'a.log', content: 'ok' } } }),
        }];

        render(
            <AgentTranscript
                sessionId="session-1"
                messages={msgs}
                tools={readTool}
                running={false}
                deviceAliases={{ dev1: 'dev-a' }}
                fileScope={fileScope}
                defaultDeviceRef="dev-a"
                onOpenDeviceFile={onOpenDeviceFile}
            />,
        );
        const livePlugins = markdownProps.at(-1)?.remarkPlugins as [unknown, Record<string, unknown>][];
        expect(livePlugins?.some(entry => Array.isArray(entry) && Array.isArray(entry[1]?.knownDeviceFiles) && entry[1].knownDeviceFiles.length === 1)).toBe(true);

        render(
            <AgentTranscript
                sessionId="session-1"
                messages={msgs}
                tools={readTool}
                running={false}
                readOnly
                deviceAliases={{ dev1: 'dev-a' }}
                fileScope={fileScope}
                defaultDeviceRef="dev-a"
                onOpenDeviceFile={onOpenDeviceFile}
            />,
        );
        const readOnlyPlugins = markdownProps.at(-1)?.remarkPlugins as [unknown, Record<string, unknown>][];
        expect(readOnlyPlugins?.some(entry => Array.isArray(entry) && 'knownDeviceFiles' in (entry[1] ?? {}))).toBe(false);
    });
});
