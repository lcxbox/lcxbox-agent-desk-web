import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import type { ReactNode } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AgentSubagentApprovalNotice, AgentSubagents, AgentConversationTabs } from './agent-subagents';
import type { useAiAgentSubagents } from './use-ai-agent-subagents';
import type { PersistedSnapshot, AiAgentMessage } from './use-ai-agent-chat';
import type { AiAgentSubAgentSummary, AiAgentSubAgentTask } from '@/services/types';
import { tMock } from '@/test-utils/i18n-mock';

const lifecycle = vi.hoisted(() => ({ attachments: [] as string[], images: [] as string[] }));
vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
vi.mock('@/hooks/use-mobile', () => ({ useIsMobile: () => false }));
vi.mock('./agent-attachments', async () => {
    const { useEffect } = await import('react');
    return {
        AgentAttachments: ({ sessionId }: { sessionId: string }) => {
            useEffect(() => () => { lifecycle.attachments.push(sessionId); }, [sessionId]);
            return <div data-testid="child-materials" data-session={sessionId} />;
        },
        AgentResultAttachments: ({ sessionId }: { sessionId: string }) =>
            <div data-testid="child-result-materials" data-session={sessionId} />,
    };
});
vi.mock('./agent-images', async () => {
    const { useEffect } = await import('react');
    return { AgentImages: ({ sessionId, messages, renderMessage }: { sessionId: string;
        messages: AiAgentMessage[]; renderMessage: (message: AiAgentMessage) => ReactNode }) => {
        useEffect(() => () => { lifecycle.images.push(sessionId); }, [sessionId]);
        return <div data-testid="child-images" data-session={sessionId}>{messages.map(renderMessage)}</div>;
    } };
});

const summary = (id: string, extra: Partial<AiAgentSubAgentSummary> = {}): AiAgentSubAgentSummary => ({
    subagent_id: id, child_session_id: `child-${id}`, name: `Research ${id}`, device_refs: null, version: 1,
    unfinished_tasks: 1, active_turn: false, pending_question: false, pending_approval: false, waiting_device_ref: null, unread_tasks: 0,
    created_at: `2026-11-26T00:00:0${id.length}Z`, updated_at: '2026-11-26T00:00:09Z', ...extra });
const task = (id: string, state: AiAgentSubAgentTask['state']): AiAgentSubAgentTask => ({
    task_id: id, subagent_id: 'a', title: `Task ${id}`, details: 'Check the free space',
    acceptance_criteria: ['Report the free space'], state, revision: 2, ended_seq: null, owner_read: false,
    result: state === 'done' ? { summary: '120 GB free', evidence_refs: [] } : null,
    created_at: '2026-11-26T00:00:00Z', updated_at: '2026-11-26T00:00:01Z' });

function agentsFor(selected: AiAgentSubAgentSummary | null, subagents = selected ? [selected] : []): ReturnType<typeof useAiAgentSubagents> {
    const session: PersistedSnapshot | null = selected && { sessionId: selected.child_session_id, seq: 1, active: false,
        inputRevision: 1, controlRevision: 1, mainStopped: false, messages: [],
        contextAttachments: [{ id: 'context', kind: 'interactive_session', capabilityId: 'desktop.ui.inspect',
            providerId: 'desktop.ui', state: 'active', expiresAtUnixMs: 100, createdAtUnixMs: 1,
            displaySummary: `Context ${selected.subagent_id}` }],
        subagents: { parent_session_id: 'root', subagent_id: selected.subagent_id, subagents: [] } };
    return {
        ready: true, subagents, selected, open: vi.fn(), openById: vi.fn(), close: vi.fn(),
        detail: session, detailLoading: false, error: null, updating: false,
        tasks: [task('done-task', 'done'), task('open-task', 'in_progress')], hasMoreTasks: false, tasksLoading: false,
        loadMoreTasks: vi.fn(), cancelTask: vi.fn().mockResolvedValue(true), deleteSubagent: vi.fn().mockResolvedValue(true),
        decidePermission: vi.fn(), updateDirectory: vi.fn(), revokeGrant: vi.fn(),
        cancelProviderTask: vi.fn(), cancelCommandTask: vi.fn(), historyLoading: false, hasMoreMessages: false,
        loadOlderMessages: vi.fn(), refresh: vi.fn(), childTools: [],
        childMessages: selected ? [{ id: `receipt-${selected.subagent_id}`, role: 'tool_result', text: `Original output ${selected.subagent_id}` }] : [],
    };
}

afterEach(() => { cleanup(); lifecycle.attachments.length = 0; lifecycle.images.length = 0; vi.clearAllMocks(); });

it("shows a subagent's tasks with results and cancels only unfinished ones", () => {
    const agents = agentsFor(summary('a'));
    render(<AgentSubagents agents={agents} connected canDecide />);
    expect(screen.getByText('Task done-task')).toBeVisible();
    expect(screen.getByText('120 GB free')).toBeVisible();
    const cancels = screen.getAllByRole('button', { name: tMock('pages.aiAgent.subagents.cancelTask') });
    expect(cancels).toHaveLength(1);
    fireEvent.click(cancels[0]);
    expect(agents.cancelTask).toHaveBeenCalledExactlyOnceWith(agents.tasks[1]);
    expect(screen.getByText('Original output a')).toBeVisible();
});

it("opens a child's backup record under the child's durable session", () => {
    const agents = agentsFor(summary('a'));
    const receipt = { result: 'verified', output: { kind: 'text_file_mutation', value: { operation: 'delete', original_file_name: 'notes.txt',
        original_size_bytes: 3, original_sha256: 'a'.repeat(64), recovery: { recovery_id: 'b'.repeat(64), created_at_unix_ms: 1,
            expires_at_unix_ms: 1000, cleanup_pending: false }, verified: true, updated_file: null } } };
    agents.childMessages = [{ id: 'receipt', role: 'tool_result', text: JSON.stringify(receipt) }];
    const viewChanges = vi.fn();
    render(<AgentSubagents agents={agents} connected canDecide viewChanges={viewChanges} />);
    fireEvent.click(screen.getByRole('button', { name: tMock('pages.fileRecovery.viewChanges') }));
    expect(viewChanges).toHaveBeenCalledExactlyOnceWith('child-a', 'b'.repeat(64));
});

it('deletes a subagent only after confirmation', async () => {
    const agents = agentsFor(summary('a'));
    render(<AgentSubagents agents={agents} connected canDecide />);
    fireEvent.click(screen.getByRole('button', { name: tMock('pages.aiAgent.subagents.delete') }));
    expect(agents.deleteSubagent).not.toHaveBeenCalled();
    const dialog = await screen.findByRole('alertdialog');
    fireEvent.click(within(dialog).getByRole('button', { name: tMock('pages.aiAgent.subagents.delete') }));
    expect(agents.deleteSubagent).toHaveBeenCalledOnce();
});

it('disables owner controls while disconnected', () => {
    const agents = agentsFor(summary('a'));
    render(<AgentSubagents agents={agents} connected={false} canDecide />);
    expect(screen.getByRole('button', { name: tMock('pages.aiAgent.subagents.delete') })).toBeDisabled();
    expect(screen.getByRole('button', { name: tMock('pages.aiAgent.subagents.cancelTask') })).toBeDisabled();
});

it('opens the shared child context on demand without a task control action', async () => {
    const agents = agentsFor(summary('a'));
    render(<AgentSubagents agents={agents} connected canDecide />);
    fireEvent.keyDown(screen.getByRole('button', { name: tMock('pages.aiAgent.workspace.actions') }), { key: 'Enter' });
    fireEvent.click(await screen.findByRole('menuitem', { name: tMock('pages.aiAgent.contextTitle') }));
    expect(await screen.findByText('Context a')).toBeVisible();
    expect(agents.cancelTask).not.toHaveBeenCalled();
});

it('lists subagents waiting for the owner and opens the chosen one', () => {
    const waiting = summary('b', { pending_question: true });
    const agents = agentsFor(null, [summary('a'), waiting]);
    render(<AgentSubagentApprovalNotice agents={agents} />);
    fireEvent.click(screen.getByRole('button', { name: tMock('pages.aiAgent.subagents.viewApproval', { name: 'Research b' }) }));
    expect(agents.open).toHaveBeenCalledExactlyOnceWith(waiting);
});

it('shows one tab per subagent, owner needs first, with unfinished and unread marks', () => {
    const quiet = summary('a', { unfinished_tasks: 0, unread_tasks: 2 });
    const waiting = summary('bb', { pending_approval: true });
    const agents = agentsFor(null, [quiet, waiting]);
    render(<AgentConversationTabs agents={agents} />);
    const tabs = screen.getAllByRole('tab');
    expect(tabs.map(tab => tab.textContent)).toEqual([tMock('pages.aiAgent.subagents.mainConversation') + '',
        expect.stringContaining('Research bb'), expect.stringContaining('Research a')]);
    expect(within(tabs[2]).getByLabelText(tMock('pages.aiAgent.subagents.unread'))).toBeInTheDocument();
    expect(within(tabs[1]).getByText('1')).toBeInTheDocument();
    fireEvent.click(tabs[2]);
    expect(agents.open).toHaveBeenCalledExactlyOnceWith(quiet);
    fireEvent.click(tabs[0]);
    expect(agents.close).toHaveBeenCalledOnce();
});

it('hides the tabs when the conversation has no subagents', () => {
    render(<AgentConversationTabs agents={agentsFor(null, [])} />);
    expect(screen.queryByRole('tablist')).toBeNull();
});

it('shows active turn and waiting device cues with accessible labels', () => {
    const running = summary('run', { active_turn: true });
    const waiting = summary('wait', { waiting_device_ref: 'dev-alpha' });
    const agents = agentsFor(null, [running, waiting]);
    render(<AgentConversationTabs agents={agents} />);
    const tabs = screen.getAllByRole('tab');
    expect(within(tabs[1]).getByLabelText(tMock('pages.aiAgent.subagents.activeTurn'))).toBeInTheDocument();
    expect(within(tabs[2]).getByLabelText(tMock('pages.aiAgent.subagents.waitingDevice', { device: 'dev-alpha' }))).toBeInTheDocument();
});
