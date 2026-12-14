import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { commandRestoreApprovalBlocked, COMMAND_RESTORE_TOOL } from './agent-command-changes';
import { ELLIPSIS, inlineTextDiff, textPreviewHead, type DiffSegment } from './text-edit-diff';

type Operation = 'update' | 'delete';
export type TextEditReview = { old_text: string; new_text: string; replace_all?: boolean };

interface TextFileReview {
    fileName: string;
    sourceResultCallId: string;
    expectedSha256?: string | null;
    operation: Operation;
    edits?: TextEditReview[] | null;
    write?: string | null;
    oneShot: boolean;
    recoverable: boolean;
}

const MAX_EDITS = 32;
const TOOL_OPERATIONS: Record<string, Operation> = {
    update_text_file: 'update', delete_text_file: 'delete',
};
const sha256 = (value: unknown) => typeof value === 'string' && /^[0-9a-f]{64}$/.test(value);
const operation = (value: unknown): value is Operation => value === 'update' || value === 'delete';

/** Exact edits of an update: 1 to 32 non-empty matches, as the device accepts them. */
export function validTextEdits(value: unknown): value is TextEditReview[] {
    return Array.isArray(value) && value.length >= 1 && value.length <= MAX_EDITS && value.every(edit =>
        edit && typeof edit === 'object' && typeof edit.old_text === 'string' && edit.old_text.length > 0
        && typeof edit.new_text === 'string' && (edit.replace_all === undefined || typeof edit.replace_all === 'boolean'));
}

export function validTextFileReview(input: unknown): input is TextFileReview {
    if (!input || typeof input !== 'object') return false;
    const v = input as TextFileReview;
    if (typeof v.fileName !== 'string' || !v.fileName || typeof v.sourceResultCallId !== 'string' || !v.sourceResultCallId
        || !operation(v.operation) || v.oneShot !== true || v.recoverable !== true) return false;
    if (!sha256(v.expectedSha256)) return false;
    if (v.operation === 'delete') return v.edits == null && v.write == null;
    return v.write == null ? validTextEdits(v.edits) : typeof v.write === 'string' && v.edits == null;
}

export function fileApprovalBlocked(item: { toolName: string; suggestedMaxUses?: number; workDirectoryConfirmation?: unknown; textFileConfirmation?: unknown; restoreChangesConfirmation?: unknown }): boolean {
    if (item.toolName === 'create_work_directory') return !item.workDirectoryConfirmation || item.suggestedMaxUses !== 1;
    if (item.toolName === COMMAND_RESTORE_TOOL) return commandRestoreApprovalBlocked(item);
    const expected = TOOL_OPERATIONS[item.toolName];
    if (!expected) return false;
    return !validTextFileReview(item.textFileConfirmation) || item.textFileConfirmation.operation !== expected;
}

function DiffBlock({ segments, removed }: { segments: DiffSegment[]; removed: boolean }) {
    const { t } = useTranslation();
    const mark = removed ? 'bg-red-500/30 text-red-900 dark:text-red-100' : 'bg-green-500/30 text-green-900 dark:text-green-100';
    return <pre data-diff={removed ? 'removed' : 'added'} className={`max-h-60 overflow-auto whitespace-pre-wrap break-words rounded border-l-2 p-2 font-mono ${removed ? 'border-red-500 bg-red-500/10' : 'border-green-500 bg-green-500/10'}`}>
        {segments.length === 0 ? <span className="text-muted-foreground">{t('pages.aiAgent.fileConfirmEmpty')}</span>
            : segments.map((segment, index) => segment.changed
                ? <mark key={index} className={`rounded-sm ${mark}`}>{segment.text}</mark>
                : <span key={index} className="text-muted-foreground">{segment.text}</span>)}
    </pre>;
}

/** Exact edits as red/green blocks with the shared context collapsed, or the complete new content. */
export function TextFileChangeView({ edits, write }: { edits?: TextEditReview[] | null; write?: string | null }) {
    const { t } = useTranslation();
    const diffs = useMemo(() => edits?.map(edit => inlineTextDiff(edit.old_text, edit.new_text)) ?? [], [edits]);
    const head = useMemo(() => write == null ? null : textPreviewHead(write), [write]);
    const [expanded, setExpanded] = useState(false);
    return <div className="space-y-2">
        {edits?.map((edit, index) => {
            const heading = [edits.length > 1 ? t('pages.aiAgent.fileConfirmEditIndex', { index: index + 1, count: edits.length }) : null,
                edit.replace_all ? t('pages.aiAgent.fileConfirmReplaceEvery') : null].filter(Boolean).join(' · ');
            return <div key={index} data-testid="text-edit" className="space-y-1">
                {heading && <p className="font-medium">{heading}</p>}
                <DiffBlock segments={diffs[index].removed} removed />
                <DiffBlock segments={diffs[index].added} removed={false} />
            </div>;
        })}
        {write != null && <div className="space-y-1">
            <p className="font-medium">{t('pages.aiAgent.fileConfirmReplaceAll')}</p>
            <pre data-diff="write" className="max-h-60 overflow-auto whitespace-pre-wrap break-words rounded border-l-2 border-green-500 bg-green-500/10 p-2 font-mono">
                {write ? (head === null || expanded ? write : head + ELLIPSIS) : <span className="text-muted-foreground">{t('pages.aiAgent.fileConfirmEmpty')}</span>}
            </pre>
            {head !== null && <Button type="button" variant="link" size="sm" className="h-auto p-0 text-xs" onClick={() => setExpanded(value => !value)}>
                {t(expanded ? 'pages.aiAgent.fileConfirmShowLess' : 'pages.aiAgent.fileConfirmShowAll')}</Button>}
        </div>}
    </div>;
}

const TITLE: Record<Operation, string> = {
    update: 'pages.aiAgent.fileConfirmUpdate',
    delete: 'pages.aiAgent.fileConfirmDelete',
};

export function TextFileConfirmationCard({ value }: { value: TextFileReview }) {
    const { t } = useTranslation();
    return <div data-testid="text-file-confirmation" className="mt-3 max-w-full space-y-2 rounded-md border p-3 text-xs">
        <p className="font-semibold">{t(TITLE[value.operation])}: {value.fileName}</p>
        <p>{t('pages.aiAgent.fileConfirmOneShot')}</p>
        {value.operation === 'delete' && <p>{t('pages.aiAgent.fileConfirmRecoverable')}</p>}
        {value.operation === 'update' && <TextFileChangeView edits={value.edits} write={value.write} />}
        {value.expectedSha256 && <p className="break-all">SHA-256: {value.expectedSha256}</p>}
        <p className="break-all">source_result_call_id: {value.sourceResultCallId}</p>
    </div>;
}
