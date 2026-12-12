import { useTranslation } from 'react-i18next';
import { Badge } from '@/components/ui/badge';
import { DiffView } from '@/components/ui/diff-view';
import type {
    SkillFileDiff, SkillFileMeta, SkillPreview, SkillScanResult, SkillWarning,
} from '@/services/types';

const prefix = 'pages.agentSkills.';

/** A requested scan that found something or could not finish needs an explicit "save anyway". */
export function scanNeedsConfirmation(scan: SkillScanResult | null | undefined): boolean {
    return scan?.verdict === 'suspicious' || scan?.verdict === 'failed';
}

export function warningsNeedConfirmation(warnings: SkillWarning[]): boolean {
    return warnings.some(warning => warning.kind === 'possible_credential_example');
}

export function SkillFileList({ files }: { files: SkillFileMeta[] }) {
    const { t, i18n } = useTranslation();
    if (!files.length) return null;
    return <ul className="divide-y rounded-md border text-sm">
        {files.map(file => <li key={file.path} className="flex flex-wrap items-center gap-2 px-3 py-1.5">
            <span className="min-w-0 flex-1 break-all font-mono text-xs">{file.path}</span>
            <Badge variant="secondary">{t(`${prefix}kind.${file.kind}`)}</Badge>
            {file.isBinary && <Badge variant="outline">{file.mediaType ?? t(`${prefix}binaryAsset`)}</Badge>}
            {file.language && <Badge variant="outline">{file.language}</Badge>}
            <span className="text-xs tabular-nums text-muted-foreground">
                {t(`${prefix}bytes`, { value: new Intl.NumberFormat(i18n.language).format(file.sizeBytes) })}
            </span>
        </li>)}
    </ul>;
}

/** `recorded` shows the scan saved with a version rather than one deciding a save. */
export function ScanReport({ scan, recorded = false }: { scan: SkillScanResult | null | undefined; recorded?: boolean }) {
    const { t } = useTranslation();
    const verdict = scan?.verdict ?? 'unavailable';
    const serious = scanNeedsConfirmation(scan);
    return <section aria-label={t(`${prefix}scan.title`)} className="space-y-2">
        <p role={serious ? 'alert' : 'status'} className={serious ? 'text-sm font-medium text-destructive' : 'text-sm text-muted-foreground'}>
            {t(recorded ? `${prefix}scanBadge.${verdict}` : `${prefix}scan.${verdict}`)}
        </p>
        {!!scan?.findings.length && <ul className="space-y-1 text-sm">
            {scan.findings.map((finding, index) => <li key={index} className="rounded-md border border-destructive/40 px-3 py-2">
                <p className="font-mono text-xs">{finding.line ? `${finding.path}:${finding.line}` : finding.path}</p>
                <p><span className="font-medium">{finding.category}</span> · {finding.reason}</p>
            </li>)}
        </ul>}
        {!!scan?.unscanned?.length && <p className="text-sm text-muted-foreground">
            {t(`${prefix}scan.unscanned`, { files: scan.unscanned.join(', ') })}
        </p>}
    </section>;
}

/** Validation, AI scan and changes of a package that has not been saved yet. */
export function SkillPreviewReport({ preview, scanRequested, showChanges }: { preview: SkillPreview; scanRequested: boolean; showChanges: boolean }) {
    const { t } = useTranslation();
    return <div className="space-y-4">
        <SkillMetadata value={preview} />
        {scanRequested && <ScanReport scan={preview.scan} />}
        <section className="space-y-2">
            <p className="text-sm font-medium">{t(`${prefix}files`)}</p>
            <SkillFileList files={preview.files} />
            {!!preview.skipped.length && <ul aria-label={t(`${prefix}skipped`)} className="space-y-1 text-sm text-amber-700 dark:text-amber-400">
                {preview.skipped.map(file => <li key={file.path}>
                    {t(`${prefix}skippedFile`, { path: file.path, reason: t(`${prefix}skip.${file.reason}`) })}
                </li>)}
            </ul>}
            {preview.warnings.map(warning => <p key={warning.kind === 'possible_credential_example' ? `${warning.kind}:${warning.paths.join(',')}` : warning.kind}
                role={warning.kind === 'possible_credential_example' ? 'alert' : undefined}
                className="text-sm text-amber-700 dark:text-amber-400">
                {warning.kind === 'possible_credential_example'
                    ? t(`${prefix}warning.possible_credential_example`, { paths: warning.paths.join(', ') })
                    : t(`${prefix}warning.long_body`)}
            </p>)}
        </section>
        {showChanges && <section className="space-y-3" aria-label={t(`${prefix}changes`)}>
            <p className="text-sm font-medium">{t(`${prefix}changes`)}</p>
            <SkillDiffList diff={preview.diff} />
        </section>}
    </div>;
}

/** Server-computed per-file changes. */
export function SkillDiffList({ diff }: { diff: SkillFileDiff[] }) {
    const { t } = useTranslation();
    if (!diff.length) return <p className="text-sm text-muted-foreground">{t(`${prefix}noChanges`)}</p>;
    return <div className="space-y-3">
        {diff.map(file => <div key={file.path} className="space-y-1">
            <p className="flex items-center gap-2 text-sm">
                <span className="break-all font-mono text-xs">{file.path}</span>
                <Badge variant="outline">{t(`${prefix}change.${file.change}`)}</Badge>
            </p>
            <DiffView hunks={file.hunks} aria-label={file.path} />
            {file.truncated && <p className="text-xs text-muted-foreground">{t(`${prefix}diffTruncated`)}</p>}
        </div>)}
    </div>;
}

export function SkillMetadata({ value }: { value: Pick<SkillPreview, 'interface' | 'dependencies'> }) {
    const { t } = useTranslation();
    const { interface: info, dependencies: deps } = value;
    if (!info && !deps) return null;
    return <section className="space-y-1 break-words rounded-md border p-3 text-sm">
        {info?.displayName && <p className="flex items-center gap-2 font-medium">
            {info.brandColor && <span className="size-3 rounded-full" style={{ backgroundColor: info.brandColor }} />}
            {info.displayName}
        </p>}
        {info?.shortDescription && <p>{info.shortDescription}</p>}
        {deps?.mcpServers?.map(server => <p key={server.name}>
            {t(`${prefix}mcp`, { name: server.name })} · {t(`${prefix}dependency.${server.status ?? 'unknown'}`)}
            {server.description && <> — {server.description}</>}
        </p>)}
        {!!deps?.cliBins?.length && <p>{t(`${prefix}cli`, { names: deps.cliBins.join(', ') })}</p>}
        {!!deps?.envVars?.length && <p>{t(`${prefix}env`, { names: deps.envVars.join(', ') })}</p>}
        {deps?.notes?.map(note => <p key={note} className="text-muted-foreground">{note}</p>)}
    </section>;
}
