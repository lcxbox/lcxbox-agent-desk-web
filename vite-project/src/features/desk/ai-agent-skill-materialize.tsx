import { useTranslation } from 'react-i18next';
import type { SkillBundleMaterializeConfirmationDto } from '@/services/types';

function formatBundleBytes(value: number) {
    if (value < 1024) return `${value} B`;
    if (value < 1024 * 1024) return `${(value / 1024).toFixed(1)} KiB`;
    return `${(value / (1024 * 1024)).toFixed(1)} MiB`;
}

export function validSkillMaterializeReview(input: unknown): input is SkillBundleMaterializeConfirmationDto {
    if (!input || typeof input !== 'object') return false;
    const value = input as SkillBundleMaterializeConfirmationDto;
    const text = (entry: unknown) => typeof entry === 'string' && entry.trim().length > 0 && !entry.includes('\0');
    const validSha = typeof value.bundleSha256 === 'string' && /^[0-9a-fA-F]{64}$/.test(value.bundleSha256);
    const validPaths = value.samplePaths == null || (
        Array.isArray(value.samplePaths)
        && value.samplePaths.every((entry) => text(entry))
    );
    return text(value.skillName)
        && text(value.targetDirectoryLabel)
        && typeof value.skillVersion === 'number' && Number.isInteger(value.skillVersion) && value.skillVersion >= 1
        && typeof value.includeAssets === 'boolean'
        && typeof value.fileCount === 'number' && Number.isInteger(value.fileCount) && value.fileCount >= 1
        && typeof value.assetCount === 'number' && Number.isInteger(value.assetCount) && value.assetCount >= 0
        && typeof value.totalBytes === 'number' && Number.isInteger(value.totalBytes) && value.totalBytes >= 0
        && validSha
        && validPaths;
}

export function SkillMaterializeConfirmationCard({ value }: { value: SkillBundleMaterializeConfirmationDto }) {
    const { t } = useTranslation();
    const paths = value.samplePaths ?? [];
    return <div className="mt-3 space-y-2 rounded-md border p-3 text-xs" data-testid="skill-materialize-confirmation">
        <p className="font-semibold">{t('pages.aiAgent.skillMaterializeConfirmTitle')}</p>
        <p>{t('pages.aiAgent.skillMaterializeScopeHint')}</p>
        <dl className="grid grid-cols-[max-content_1fr] gap-x-3 gap-y-1">
            <dt>{t('pages.aiAgent.skillMaterializeSkill')}</dt>
            <dd className="break-all font-mono">{value.skillName} (v{value.skillVersion})</dd>
            <dt>{t('pages.aiAgent.skillMaterializeTargetDir')}</dt>
            <dd className="break-all">{value.targetDirectoryLabel}</dd>
            <dt>{t('pages.aiAgent.skillMaterializeIncludeAssets')}</dt>
            <dd>{t(value.includeAssets ? 'common.yes' : 'common.no')}</dd>
            <dt>{t('pages.aiAgent.skillMaterializeCounts')}</dt>
            <dd>{t('pages.aiAgent.skillMaterializeCountsValue', {
                files: value.fileCount,
                assets: value.assetCount,
                size: formatBundleBytes(value.totalBytes),
            })}</dd>
            <dt>{t('pages.aiAgent.skillMaterializeDigest')}</dt>
            <dd className="break-all font-mono">{value.bundleSha256}</dd>
        </dl>
        {paths.length > 0 && <div>
            <p className="font-medium">{t('pages.aiAgent.skillMaterializeSamplePaths')}</p>
            <ul className="list-disc pl-5 font-mono" data-testid="skill-materialize-sample-paths">
                {paths.map((entry) => <li key={entry} className="break-all">{entry}</li>)}
            </ul>
        </div>}
    </div>;
}
