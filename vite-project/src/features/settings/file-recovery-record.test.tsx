import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { RestResponseError } from '@/lib/kubb-client';
import type { FileRecoveryEntryDiffDto, FileRecoveryEntryDto, FileRecoveryEntryPageDto } from '@/services/types';
import { FileRecoveryRecordDetail, localRecordRequests, remoteRecordRequests, type RecordRequests } from './file-recovery-record';

const api = vi.hoisted(() => ({ manage: vi.fn(), exportDevice: vi.fn(), entries: vi.fn(), diff: vi.fn(), exportLocal: vi.fn() }));
vi.mock('@/services/clients', () => ({ manageDeviceFileRecovery: api.manage, exportDeviceFileRecovery: api.exportDevice,
    queryLocalFileRecoveryEntries: api.entries, diffLocalFileRecoveryEntry: api.diff, exportLocalFileRecovery: api.exportLocal }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string, values?: Record<string, unknown>) => values ? `${key}:${JSON.stringify(values)}` : key }) }));

const entry = (index: number, root: number, path: string, extra: Partial<FileRecoveryEntryDto> = {}): FileRecoveryEntryDto => ({
    entry: index, root, path, change: 'modified', protected: true, size_bytes: 10, diff_available: true, export_available: true, ...extra });
const page = (entries: FileRecoveryEntryDto[], rootPaths: (string | null)[], next: number | null = null): FileRecoveryEntryPageDto =>
    ({ entries, root_paths: rootPaths as string[], next_offset: next, record_state: 'succeeded' });
const failure = (reason: string) => new RestResponseError('failed', 0, reason);

function requests(overrides: Partial<RecordRequests> = {}): RecordRequests {
    return { entries: vi.fn(), diff: vi.fn(), exportEntry: vi.fn().mockResolvedValue(undefined), ...overrides };
}
const groups = () => screen.getAllByTestId('file-recovery-root').map(group => ({
    header: group.querySelector('p')?.textContent ?? null,
    files: within(group).getAllByTestId('file-recovery-entry').map(row => row.querySelector('.font-mono')?.textContent),
}));

beforeEach(() => vi.clearAllMocks());

describe('FileRecoveryRecordDetail', () => {
    it('groups pages by root and keeps root paths a later page leaves out', async () => {
        const entries = vi.fn()
            .mockResolvedValueOnce(page([entry(0, 0, 'a.txt'), entry(1, 1, 'b.txt')], ['/srv/one', '/srv/one', null], 2))
            .mockResolvedValueOnce(page([entry(2, 0, 'c.txt'), entry(3, 2, 'd.txt')], [null, null, null]));
        render(<FileRecoveryRecordDetail requests={requests({ entries })} />);
        await screen.findByText('a.txt');
        fireEvent.click(screen.getByRole('button', { name: 'pages.fileRecovery.more' }));
        await screen.findByText('d.txt');
        expect(entries).toHaveBeenLastCalledWith(2);
        // The same path on two roots, and a root without a path, stay separate groups.
        expect(groups()).toEqual([
            { header: '/srv/one', files: ['a.txt', 'c.txt'] },
            { header: '/srv/one', files: ['b.txt'] },
            { header: 'pages.fileRecovery.detail.root:{"index":3}', files: ['d.txt'] },
        ]);
        expect(screen.queryByRole('button', { name: 'pages.fileRecovery.more' })).not.toBeInTheDocument();
    });

    it('shows a diff with line endings, a too-large notice and exports the chosen entry', async () => {
        const hunks: FileRecoveryEntryDiffDto = { entry: 0, root: 0, path: 'a.txt', change: 'modified', result: { kind: 'hunks', hunks: [{
            old_start: 1, new_start: 1, lines: [{ op: 'remove', text: 'x', ending: 'lf' }, { op: 'add', text: 'x', ending: 'crlf' },
                { op: 'add', text: 'end', ending: 'none' }] }] } };
        const tooLarge: FileRecoveryEntryDiffDto = { entry: 1, root: 0, path: 'big.log', change: 'modified', result: { kind: 'too_large' } };
        const diff = vi.fn().mockResolvedValueOnce(hunks).mockResolvedValueOnce(tooLarge);
        const exportEntry = vi.fn().mockResolvedValue(undefined);
        const entries = vi.fn().mockResolvedValue(page([entry(0, 0, 'a.txt'), entry(1, 0, 'big.log'),
            entry(2, 0, 'new.txt', { change: 'added', export_available: false })], []));
        render(<FileRecoveryRecordDetail requests={requests({ entries, diff, exportEntry })} />);
        const rows = await screen.findAllByTestId('file-recovery-entry');
        fireEvent.click(within(rows[0]).getByRole('button', { name: 'pages.fileRecovery.detail.diff' }));
        const view = await screen.findByRole('group', { name: 'a.txt' });
        expect(diff).toHaveBeenCalledWith(0);
        expect([...view.querySelectorAll('[data-ending]')].map(mark => mark.getAttribute('data-ending'))).toEqual(['crlf', 'none']);
        expect(within(view).getByLabelText('pages.fileRecovery.detail.endingNone')).toBeInTheDocument();
        fireEvent.click(within(rows[1]).getByRole('button', { name: 'pages.fileRecovery.detail.diff' }));
        expect(await screen.findByText('pages.fileRecovery.detail.tooLarge')).toBeInTheDocument();
        fireEvent.click(within(rows[1]).getByRole('button', { name: 'pages.fileRecovery.detail.exportBefore' }));
        await waitFor(() => expect(exportEntry).toHaveBeenCalledWith(1));
        // A new file has no previous version to export.
        expect(within(rows[2]).queryByRole('button', { name: 'pages.fileRecovery.detail.exportBefore' })).not.toBeInTheDocument();
    });

    it('lists only the files of a command restore and the saved previous version of an unknown outcome', async () => {
        const entries = vi.fn().mockResolvedValue(page([
            entry(0, 0, 'restored.txt', { change: null, protected: false, diff_available: false, export_available: false, size_bytes: null }),
            entry(1, 0, 'saved.txt', { change: null, protected: false, diff_available: false, export_available: true, size_bytes: null }),
        ], []));
        render(<FileRecoveryRecordDetail requests={requests({ entries })} />);
        const rows = await screen.findAllByTestId('file-recovery-entry');
        expect(rows[0].textContent).toBe('restored.txt');
        expect(rows[1].textContent).toContain('pages.fileRecovery.detail.beforeSaved');
        expect(screen.queryByText('pages.aiAgent.commandChanges.notProtected')).not.toBeInTheDocument();
        expect(screen.queryByRole('button', { name: 'pages.fileRecovery.detail.diff' })).not.toBeInTheDocument();
    });

    it('says an operation is still running, and clears and closes once the record is gone', async () => {
        const busy = vi.fn().mockRejectedValue(failure('busy'));
        const first = render(<FileRecoveryRecordDetail requests={requests({ entries: busy })} />);
        expect(await screen.findByRole('alert')).toHaveTextContent('pages.fileRecovery.detail.busy');
        first.unmount();

        const onUnavailable = vi.fn();
        const entries = vi.fn().mockResolvedValueOnce(page([entry(0, 0, 'private.txt')], ['/srv/private'], 1))
            .mockRejectedValueOnce(failure('material_expired'));
        render(<FileRecoveryRecordDetail requests={requests({ entries })} onUnavailable={onUnavailable} />);
        await screen.findByText('private.txt');
        fireEvent.click(screen.getByRole('button', { name: 'pages.fileRecovery.more' }));
        await waitFor(() => expect(onUnavailable).toHaveBeenCalledWith('error.material_expired'));
        expect(screen.queryByText('private.txt')).not.toBeInTheDocument();
        expect(screen.queryByText('/srv/private')).not.toBeInTheDocument();
    });
});

describe('record requests', () => {
    it('reads a device record through the management route with explicit entries', async () => {
        const remote = remoteRecordRequests({ connection: 'desk', device_id: 'device' }, 'conversation', 'record', { authority: 'auth', osUser: 'user' });
        api.manage.mockResolvedValueOnce({ data: { authority: 'auth', os_user: 'user', outcome: { kind: 'entries', page: page([], []) } } })
            .mockResolvedValueOnce({ data: { authority: 'auth', os_user: 'user', outcome: { kind: 'entry_diff', diff: { entry: 1 } } } });
        await remote.entries(100);
        expect(await remote.diff(1)).toEqual({ entry: 1 });
        expect(api.manage.mock.calls.map(call => call[0])).toEqual([
            { connection: 'desk', device_id: 'device', request: { expected_authority: 'auth', expected_os_user: 'user',
                command: { operation: 'query_entries', recovery_id: 'record', conversation_id: 'conversation', offset: 100 } } },
            { connection: 'desk', device_id: 'device', request: { expected_authority: 'auth', expected_os_user: 'user',
                command: { operation: 'diff_entry', recovery_id: 'record', conversation_id: 'conversation', entry: 1 } } },
        ]);
        const click = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {});
        try {
            api.exportDevice.mockResolvedValueOnce(new Blob(['zip'], { type: 'application/zip' }));
            await act(() => remote.exportEntry(1));
            expect(api.exportDevice).toHaveBeenCalledWith({ connection: 'desk', device_id: 'device', recovery_id: 'record',
                conversation_id: 'conversation', entry: 1, expected_authority: 'auth', expected_os_user: 'user' }, { responseType: 'blob' });
            api.exportLocal.mockResolvedValueOnce(new Blob(['zip'], { type: 'application/zip' }));
            await act(() => localRecordRequests('record').exportEntry(1));
            expect(api.exportLocal).toHaveBeenCalledWith({ recovery_id: 'record', entry: 1 }, { responseType: 'blob' });
            expect(click).toHaveBeenCalledTimes(2);
        } finally { click.mockRestore(); }
        api.entries.mockResolvedValueOnce({ data: page([], []) });
        await localRecordRequests('record').entries(5);
        expect(api.entries).toHaveBeenCalledWith({ recovery_id: 'record', offset: 5 });
        api.diff.mockResolvedValueOnce({ data: { entry: 2 } });
        await localRecordRequests('record').diff(2);
        expect(api.diff).toHaveBeenCalledWith({ recovery_id: 'record', entry: 2 });
    });
});
