import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Download, FileDiff, Loader2 } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { DiffView } from '@/components/ui/diff-view';
import { recoveryErrorKey, requireRecoveryZip } from '@/lib/file-recovery-error';
import { diffLocalFileRecoveryEntry, exportDeviceFileRecovery, exportLocalFileRecovery, manageDeviceFileRecovery, queryLocalFileRecoveryEntries } from '@/services/clients';
import type { FileRecoveryCommand, FileRecoveryEntryDiffDto, FileRecoveryEntryDto, FileRecoveryEntryPageDto, FileRecoveryOutcome } from '@/services/types';

/** How a record detail reads its entries, diffs and per-entry exports. */
export type RecordRequests = {
    entries: (offset: number) => Promise<FileRecoveryEntryPageDto>;
    diff: (entry: number) => Promise<FileRecoveryEntryDiffDto>;
    exportEntry: (entry: number) => Promise<void>;
};

export type RecoveryTarget = { connection: string; device_id?: string | null };
type Identity = { authority?: string; osUser?: string };

/** Hands a recovery package to the browser as a download. */
export async function saveRecoveryPackage(data: unknown) {
    const zip = await requireRecoveryZip(data);
    const url = URL.createObjectURL(zip);
    const anchor = document.createElement('a');
    anchor.href = url; anchor.download = 'file-recovery.zip'; anchor.click();
    window.setTimeout(() => URL.revokeObjectURL(url), 60000);
}

/** Requests for a record on a device, through the owner's management route. */
export function remoteRecordRequests(target: RecoveryTarget, conversation: string, id: string, identity: Identity = {}): RecordRequests {
    const manage = async (command: FileRecoveryCommand): Promise<FileRecoveryOutcome> => {
        const { data } = await manageDeviceFileRecovery({ ...target, request: { command,
            expected_authority: identity.authority, expected_os_user: identity.osUser } });
        if (!data || typeof data !== 'object' || !('outcome' in data)) throw new Error('Device backup storage unavailable');
        return data.outcome;
    };
    return {
        entries: async offset => {
            const outcome = await manage({ operation: 'query_entries', recovery_id: id, conversation_id: conversation, offset });
            if (outcome.kind !== 'entries') throw new Error('Missing recovery entries');
            return outcome.page;
        },
        diff: async entry => {
            const outcome = await manage({ operation: 'diff_entry', recovery_id: id, conversation_id: conversation, entry });
            if (outcome.kind !== 'entry_diff') throw new Error('Missing recovery diff');
            return outcome.diff;
        },
        exportEntry: async entry => saveRecoveryPackage(await exportDeviceFileRecovery({ ...target, recovery_id: id,
            conversation_id: conversation, entry, expected_authority: identity.authority, expected_os_user: identity.osUser },
        { responseType: 'blob' })),
    };
}

/** Requests for a record of this OS user's local backups. */
export function localRecordRequests(id: string): RecordRequests {
    return {
        entries: async offset => {
            const { data } = await queryLocalFileRecoveryEntries({ recovery_id: id, offset });
            if (!data) throw new Error('Missing recovery entries');
            return data;
        },
        diff: async entry => {
            const { data } = await diffLocalFileRecoveryEntry({ recovery_id: id, entry });
            if (!data) throw new Error('Missing recovery diff');
            return data;
        },
        exportEntry: async entry => saveRecoveryPackage(await exportLocalFileRecovery({ recovery_id: id, entry }, { responseType: 'blob' })),
    };
}

/** Failures after which the record's material can no longer be shown. */
const GONE = ['error.material_unavailable', 'error.material_expired', 'error.material_cleaning', 'error.material_cleaned'];

type DiffState = { entry: number; diff?: FileRecoveryEntryDiffDto; status?: string };

/**
 * The files of one backup record, grouped by snapshot root, with the line
 * diff of a selected file. `onUnavailable` runs when the record stops being
 * available while it is open; the detail has then cleared what it loaded.
 */
export function FileRecoveryRecordDetail({ requests, onUnavailable }: { requests: RecordRequests; onUnavailable?: (status: string) => void }) {
    const { t } = useTranslation();
    const active = useRef(true);
    const running = useRef(false);
    const [entries, setEntries] = useState<FileRecoveryEntryDto[]>([]);
    const [rootPaths, setRootPaths] = useState<(string | null)[]>([]);
    const [next, setNext] = useState<number | null>(null);
    const [loaded, setLoaded] = useState(false);
    const [busy, setBusy] = useState(false);
    const [status, setStatus] = useState<string | null>(null);
    const [shown, setShown] = useState<DiffState | null>(null);
    const run = async (action: () => Promise<void>) => {
        if (!active.current || running.current) return;
        running.current = true;
        setBusy(true); setStatus(null);
        try { await action(); } catch (error) {
            if (!active.current) return;
            const key = recoveryErrorKey(error);
            if (GONE.includes(key)) {
                setEntries([]); setRootPaths([]); setNext(null); setShown(null);
                onUnavailable?.(key);
            }
            setStatus(key);
        } finally {
            running.current = false;
            if (active.current) setBusy(false);
        }
    };
    const load = (offset: number) => run(async () => {
        const page = await requests.entries(offset);
        if (!active.current) return;
        setEntries(current => offset === 0 ? page.entries : [...current, ...page.entries]);
        // A later page names only the roots it uses; known paths stay.
        setRootPaths(current => {
            const paths: (string | null)[] = page.root_paths;
            const merged = offset === 0 ? [] : [...current];
            paths.forEach((path, root) => { if (path != null) merged[root] = path; });
            return merged;
        });
        setNext(page.next_offset ?? null);
        setLoaded(true);
    });
    useEffect(() => {
        active.current = true;
        void load(0);
        return () => { active.current = false; };
        // Load once per mounted record.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, []);
    const showDiff = (entry: number) => {
        if (shown?.entry === entry) { setShown(null); return; }
        setShown({ entry });
        void run(async () => {
            const diff = await requests.diff(entry);
            if (active.current) setShown(current => current?.entry === entry ? { entry, diff } : current);
        });
    };
    const exportEntry = (entry: number) => void run(() => requests.exportEntry(entry));
    const roots = [...new Set(entries.map(entry => entry.root))].sort((a, b) => a - b);
    const endingLabels = { crlf: t('pages.fileRecovery.detail.endingCrlf'), none: t('pages.fileRecovery.detail.endingNone') };
    return <div data-testid="file-recovery-record" className="space-y-3 text-sm">
        {!loaded && busy && <Loader2 className="size-4 animate-spin" aria-label={t('pages.fileRecovery.detail.loading')} />}
        {roots.map(root => <section key={root} data-testid="file-recovery-root" className="space-y-1">
            {(rootPaths[root] != null || roots.length > 1) && <p className="break-all font-mono text-xs text-muted-foreground">
                {rootPaths[root] ?? t('pages.fileRecovery.detail.root', { index: root + 1 })}</p>}
            <ul className="space-y-1">
                {entries.filter(entry => entry.root === root).map(entry => <li key={entry.entry} data-testid="file-recovery-entry" className="space-y-2">
                    <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                        {entry.change && <span className="shrink-0">{t(`pages.aiAgent.commandChanges.kind.${entry.change}`)}</span>}
                        <span className="min-w-0 flex-1 break-all font-mono text-xs">{entry.path}</span>
                        {entry.change && !entry.protected && <span className="text-amber-700 dark:text-amber-300">{t('pages.aiAgent.commandChanges.notProtected')}</span>}
                        {!entry.change && entry.export_available && <span className="text-muted-foreground">{t('pages.fileRecovery.detail.beforeSaved')}</span>}
                        {entry.diff_available && <Button size="sm" variant="ghost" disabled={busy} aria-expanded={shown?.entry === entry.entry}
                            onClick={() => showDiff(entry.entry)}><FileDiff className="size-4" />{t('pages.fileRecovery.detail.diff')}</Button>}
                        {entry.export_available && <Button size="sm" variant="ghost" disabled={busy}
                            onClick={() => exportEntry(entry.entry)}><Download className="size-4" />{t('pages.fileRecovery.detail.exportBefore')}</Button>}
                    </div>
                    {shown?.entry === entry.entry && shown.diff && (shown.diff.result.kind === 'hunks'
                        ? <DiffView aria-label={entry.path} endingLabels={endingLabels} hunks={shown.diff.result.hunks.map(hunk => ({
                            oldStart: hunk.old_start, newStart: hunk.new_start, lines: hunk.lines }))} />
                        : <p role="status" className="text-amber-700 dark:text-amber-300">{t('pages.fileRecovery.detail.tooLarge')}</p>)}
                </li>)}
            </ul>
        </section>)}
        {loaded && entries.length === 0 && !status && <p className="text-muted-foreground">{t('pages.fileRecovery.detail.empty')}</p>}
        {next != null && <Button size="sm" variant="outline" disabled={busy} onClick={() => void load(next)}>{t('pages.fileRecovery.more')}</Button>}
        {status && <p role="alert" className="text-destructive">{t(status === 'error.busy' ? 'pages.fileRecovery.detail.busy' : `pages.fileRecovery.${status}`)}</p>}
    </div>;
}
