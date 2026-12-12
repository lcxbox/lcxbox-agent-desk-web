import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { AgentFilePreviewHost, useAgentFilePreview } from './agent-file-preview';
import { MarkdownContent } from '@/components/markdown-content';

const transfer = vi.hoisted(() => ({
    preparePreview: vi.fn(),
    downloadFile: vi.fn().mockResolvedValue(undefined),
    transfers: [] as Array<{ transferId: string; status: string }>,
    closeConnection: vi.fn(),
}));
vi.mock('@/features/file-manager/use-file-transfer', () => ({ useFileTransfer: () => transfer }));
vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
afterEach(cleanup);

const resolveTarget = () => ({ connectionId: 'active' });

function Conversation() {
    const preview = useAgentFilePreview({ resolveTarget });
    return <>
        <MarkdownContent disableLinks defaultDeviceRef="device" onOpenDeviceFile={preview.openDeviceFile}>
            {'[Notes](device-file:///home/notes.md)'}
        </MarkdownContent>
        <AgentFilePreviewHost {...preview.hostProps} />
    </>;
}

it('opens an unsized file link in the shared preview and keeps its download alive after closing', async () => {
    const blob = vi.fn().mockResolvedValue({ arrayBuffer: async () => new TextEncoder().encode('# Project').buffer });
    transfer.preparePreview.mockResolvedValue({ blob });
    const view = render(<Conversation />);
    const link = screen.getByRole('button', { name: 'Notes' });
    fireEvent.click(link);
    expect(await screen.findByRole('heading', { name: 'Project' })).toBeVisible();
    expect(blob.mock.calls[0][0]).toBe('/home/notes.md');
    fireEvent.click(screen.getByRole('button', { name: 'Source' }));
    await waitFor(() => expect(document.querySelector('.cm-content')).toHaveTextContent('# Project'));
    expect(transfer.preparePreview).toHaveBeenCalledOnce();
    expect(blob).toHaveBeenCalledOnce();
    fireEvent.click(screen.getByRole('button', { name: 'Download' }));
    expect(transfer.downloadFile).toHaveBeenCalledWith('/home/notes.md', 'notes.md');
    transfer.transfers.push({ transferId: 'current', status: 'transferring' });
    view.rerender(<Conversation />);
    fireEvent.click(screen.getByRole('button', { name: 'Close' }));
    await waitFor(() => expect(link).toHaveFocus());
    expect(transfer.closeConnection).not.toHaveBeenCalled();
    transfer.transfers = [];
    view.rerender(<Conversation />);
    expect(transfer.closeConnection).toHaveBeenCalledOnce();
});
