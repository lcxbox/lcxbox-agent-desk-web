import { render } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import type { SkillBundleMaterializeConfirmationDto } from '@/services/types';
import { SkillMaterializeConfirmationCard, validSkillMaterializeReview } from './ai-agent-skill-materialize';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));

const review: SkillBundleMaterializeConfirmationDto = {
    skillName: 'brand-kit',
    skillVersion: 2,
    targetDirectoryLabel: 'Work / Brand',
    includeAssets: true,
    fileCount: 3,
    assetCount: 1,
    totalBytes: 4096,
    bundleSha256: 'a'.repeat(64),
    samplePaths: ['SKILL.md', 'assets/logo.png'],
};

describe('skill bundle materialization confirmation', () => {
    it('rejects incomplete or invalid bundle digests and versions', () => {
        expect(validSkillMaterializeReview(review)).toBe(true);
        for (const invalid of [
            null,
            {},
            { ...review, skillName: '  ' },
            { ...review, targetDirectoryLabel: '' },
            { ...review, skillVersion: 0 },
            { ...review, fileCount: 0 },
            { ...review, assetCount: -1 },
            { ...review, totalBytes: -1 },
            { ...review, bundleSha256: 'not-sha' },
            { ...review, samplePaths: ['ok', 'bad\0path'] },
        ]) {
            expect(validSkillMaterializeReview(invalid)).toBe(false);
        }
    });

    it('renders the skill identity, directory label, digest and sample paths safely', () => {
        const { container } = render(<SkillMaterializeConfirmationCard value={review} />);
        expect(container.textContent).toContain('skillMaterializeConfirmTitle');
        expect(container.textContent).toContain('brand-kit (v2)');
        expect(container.textContent).toContain('Work / Brand');
        expect(container.textContent).toContain(review.bundleSha256);
        expect(container.querySelector('[data-testid="skill-materialize-sample-paths"]')?.textContent).toContain('assets/logo.png');
    });
});
