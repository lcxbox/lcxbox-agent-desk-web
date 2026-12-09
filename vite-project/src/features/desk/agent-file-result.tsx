import { AgentCodeBlock } from './agent-code-block';
import { recoveryErrorKey } from '@/lib/file-recovery-error';
import { formatLocalTime } from '@/lib/local-time';
import { Disclosure } from '@/components/ui/disclosure';
import { useTranslation } from 'react-i18next';
import { useRef, useState } from 'react';
import { Download, FileSearch, Loader2 } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { TextFileChangeView, validTextEdits, type TextEditReview } from './ai-agent-file-confirmation';

type FileReceipt = { operation: 'create' | 'update' | 'delete' | 'restore'; verified: boolean; fileName?: string; bytes?: number; digest?: string; referenceUnavailable?: boolean; exportable?: boolean; recovery?: { id: string; expiresAt: number; cleanupPending: boolean } };
const record = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null && !Array.isArray(value);
const digest = (value: unknown): value is string => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value);

function fileBackup(descriptor: unknown): FileReceipt['recovery'] {
    if (!record(descriptor) || !digest(descriptor.recovery_id)
        || !Number.isSafeInteger(descriptor.created_at_unix_ms) || (descriptor.created_at_unix_ms as number) <= 0
        || !Number.isSafeInteger(descriptor.expires_at_unix_ms) || (descriptor.expires_at_unix_ms as number) > 8.64e15
        || (descriptor.expires_at_unix_ms as number) <= (descriptor.created_at_unix_ms as number)
        || typeof descriptor.cleanup_pending !== 'boolean') return undefined;
    return { id: descriptor.recovery_id, expiresAt: descriptor.expires_at_unix_ms as number, cleanupPending: descriptor.cleanup_pending };
}

export function parseFileReceipt(text: string): FileReceipt | null {
    try {
        const completion: unknown = JSON.parse(text);
        if (!record(completion) || !record(completion.output) || !record(completion.output.value)) return null;
        const value = completion.output.value;
        if (completion.output.kind === 'batch_document_artifact' && completion.result === 'verified'
            && typeof value.file_name === 'string' && value.file_name.length > 0
            && digest(value.sha256) && digest(value.validation_sha256)
            && Number.isSafeInteger(value.byte_len) && (value.byte_len as number) > 0
            && Number.isSafeInteger(value.validation_byte_len) && (value.validation_byte_len as number) > 0) {
            return { operation: 'create', verified: true, fileName: value.file_name, bytes: value.byte_len as number, digest: value.sha256 };
        }
        if (completion.output.kind === 'file_artifact' || completion.output.kind === 'text_create') {
            const create = completion.output.kind === 'text_create';
            const artifact = create ? value.artifact : value;
            const recovery = create ? fileBackup(value.recovery) : undefined;
            if (create && !recovery) return null;
            if (create && artifact == null && completion.result === 'outcome_unknown') {
                return { operation: 'create', verified: false, exportable: false, recovery };
            }
            if (completion.result !== 'verified' || !record(artifact) || typeof artifact.file_name !== 'string'
                || !digest(artifact.digest_sha256) || !Number.isSafeInteger(artifact.size_bytes) || (artifact.size_bytes as number) < 0) return null;
            return { operation: 'create', verified: true, fileName: artifact.file_name, bytes: artifact.size_bytes as number,
                digest: artifact.digest_sha256, ...(recovery && { exportable: false, recovery }) };
        }
        // Only a restore that recreated a missing file has no previous content.
        const recreated = value.operation === 'restore' && value.original_sha256 == null && value.original_size_bytes === 0;
        if (completion.output.kind !== 'text_file_mutation' || !['update', 'delete', 'restore'].includes(String(value.operation))
            || typeof value.original_file_name !== 'string' || !value.original_file_name
            || !Number.isSafeInteger(value.original_size_bytes) || (value.original_size_bytes as number) < 0
            || typeof value.verified !== 'boolean' || !(recreated || digest(value.original_sha256))
            || completion.result !== (value.verified ? 'verified' : 'outcome_unknown')) return null;
        const recovery = fileBackup(value.recovery);
        if (!recovery) return null;
        const updated = value.updated_file;
        const operation = value.operation as 'update' | 'delete' | 'restore';
        if (value.verified && operation !== 'delete' && updated != null) {
            if (!record(updated) || typeof updated.file_name !== 'string' || !digest(updated.digest_sha256)
                || !Number.isSafeInteger(updated.size_bytes) || (updated.size_bytes as number) < 0) return null;
            return { operation, verified: true, fileName: updated.file_name, bytes: updated.size_bytes as number, digest: updated.digest_sha256, exportable: !recreated, recovery };
        }
        if (value.verified && operation === 'update') return { operation, verified: true, fileName: value.original_file_name, recovery, referenceUnavailable: true };
        if (updated != null) return null;
        return { operation, verified: value.verified, fileName: value.original_file_name, exportable: !recreated, recovery,
            ...(recreated ? {} : { bytes: value.original_size_bytes as number, digest: value.original_sha256 as string }) };
    } catch { return null; }
}

export type TextFileChange = { edits?: TextEditReview[]; write?: string };

/** The exact change of an `update_text_file` call, from its arguments. */
export function parseTextFileChange(argumentsJson: string): TextFileChange | null {
    try {
        const args: unknown = JSON.parse(argumentsJson);
        if (!record(args) || !record(args.change)) return null;
        const change = args.change;
        if (change.kind === 'edit') return validTextEdits(change.edits) ? { edits: change.edits } : null;
        if (change.kind === 'write') return typeof change.content_utf8 === 'string' ? { write: change.content_utf8 } : null;
        return null;
    } catch { return null; }
}

export function AgentFileResult({ receipt, text, change, onExportBackup, onViewChanges }: { receipt: FileReceipt; text: string; change?: TextFileChange | null; onExportBackup?: (id: string) => Promise<void>; onViewChanges?: (id: string) => void }) {
    const { t } = useTranslation();
    const busyRef = useRef(false);
    const [exporting, setExporting] = useState(false);
    const [exportFailed, setExportFailed] = useState<string | null>(null);
    const download = async () => {
        if (!receipt.recovery || !onExportBackup || busyRef.current) return;
        busyRef.current = true;
        setExporting(true); setExportFailed(null);
        try { await onExportBackup(receipt.recovery.id); }
        catch (error) { setExportFailed(recoveryErrorKey(error)); }
        finally { busyRef.current = false; setExporting(false); }
    };
    return <Disclosure className="min-w-0" title={<>{t('pages.aiAgent.fileReceipt.title')} · {t(`pages.aiAgent.fileReceipt.${receipt.operation}`)} · {t(`pages.aiAgent.fileReceipt.${receipt.verified ? 'verified' : 'unknown'}`)}</>} summaryClassName="cursor-pointer font-medium">

        <dl className="mt-3 space-y-2 break-words">
            {receipt.fileName && <div><dt>{t('pages.aiAgent.fileReceipt.name')}</dt><dd>{receipt.fileName}</dd></div>}
            {receipt.bytes !== undefined && <div><dt>{t('pages.aiAgent.fileReceipt.bytes')}</dt><dd>{receipt.bytes}</dd></div>}
            {receipt.digest && <div><dt>SHA-256</dt><dd className="break-all font-mono text-xs">{receipt.digest}</dd></div>}
            {receipt.referenceUnavailable && <p>{t('pages.aiAgent.fileReceipt.referenceUnavailable')}</p>}
            {change && receipt.operation === 'update' && <TextFileChangeView edits={change.edits} write={change.write} />}
            {receipt.recovery && receipt.verified && <p>{t(receipt.operation === 'create' ? 'pages.aiAgent.fileReceipt.createdRestorable' : 'pages.aiAgent.fileReceipt.restorable')}</p>}
            {receipt.recovery && <div><dt>{t('pages.aiAgent.fileReceipt.recovery')}</dt><dd>{t('pages.aiAgent.fileReceipt.backupUntil', { time: formatLocalTime(new Date(receipt.recovery.expiresAt).toISOString()) })}</dd><p className="mt-1 text-xs text-muted-foreground">{t('pages.aiAgent.fileReceipt.recoveryHint')}</p>{receipt.recovery.cleanupPending && <p className="text-amber-700 dark:text-amber-300">{t('pages.aiAgent.fileReceipt.cleanupPending')}</p>}</div>}
            {!receipt.verified && <p className="text-amber-700 dark:text-amber-300">{t('pages.aiAgent.fileReceipt.unknownHint')}</p>}
        </dl>
        {receipt.recovery && ((onExportBackup && receipt.exportable !== false) || onViewChanges) && <div className="mt-3 space-y-2">
            <div className="flex flex-wrap gap-2">
                {onViewChanges && <Button type="button" size="sm" variant="outline" onClick={() => onViewChanges(receipt.recovery!.id)}>
                    <FileSearch className="size-4" />{t('pages.fileRecovery.viewChanges')}</Button>}
                {onExportBackup && receipt.exportable !== false && <Button type="button" size="sm" variant="outline" disabled={exporting} onClick={() => void download()}>
                    {exporting ? <Loader2 className="size-4 animate-spin" /> : <Download className="size-4" />}{t('pages.fileRecovery.export')}
                </Button>}
            </div>
            {exportFailed && <p role="alert" className="text-sm text-destructive">{t(`pages.fileRecovery.${exportFailed}`)}</p>}
        </div>}
        <Disclosure className="mt-3" title={<>{t('pages.aiAgent.commandReceipt.raw')}</>} summaryClassName="cursor-pointer text-xs"><AgentCodeBlock text={text} /></Disclosure>
    </Disclosure>;
}
