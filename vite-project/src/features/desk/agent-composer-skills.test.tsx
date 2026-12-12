import { describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/react';
import '@/locales/i18n';
import type { InvocableSkillDto } from '@/services/types';
import {
    AgentSelectedSkillChips, AgentSlashSkillPopover, MAX_EXPLICIT_SKILLS_PER_ASK,
    addSelectedSkill, buildExplicitSkills, effectiveQuestionForSkills, filterInvocableSkills,
    matchSlashQuery, removeSlashQuery, type SelectedSkillDraft,
} from './agent-composer-skills';

const catalog: InvocableSkillDto[] = [
    { skillRef: 'bundled/review', name: 'review', scope: 'bundled', description: 'Review changes', argumentHint: '[path]' },
    { skillRef: 'platform/deploy', name: 'deploy', scope: 'platform', description: 'Deploy service', argumentHint: '<env>' },
    { skillRef: 'personal/notes', name: 'notes', scope: 'personal', description: 'Check notes' },
    { skillRef: 'personal/s4', name: 's4', scope: 'personal', description: 'Fourth' },
    { skillRef: 'personal/s5', name: 's5', scope: 'personal', description: 'Fifth' },
];

describe('agent composer slash skills', () => {
    it('matches and removes trailing slash queries cleanly without triggering mid-word slashes', () => {
        const match = matchSlashQuery('please run /rev');
        expect(match).toEqual({ startIndex: 11, query: 'rev' });
        expect(removeSlashQuery('please run /rev', match!)).toBe('please run');
        expect(matchSlashQuery('src/main.rs')).toBeNull();
        expect(matchSlashQuery('/review src/main.rs')).toBeNull();
    });

    it('filters catalog, caps selection at MAX_EXPLICIT_SKILLS_PER_ASK, and formats explicit skills & fallback question', () => {
        let selected: SelectedSkillDraft[] = [];
        for (const item of catalog) selected = addSelectedSkill(selected, item);
        expect(selected).toHaveLength(MAX_EXPLICIT_SKILLS_PER_ASK);

        const remaining = filterInvocableSkills(catalog, new Set(selected.map(s => s.skill.skillRef)), 'fif');
        expect(remaining.map(s => s.skillRef)).toEqual(['personal/s5']);

        const one: SelectedSkillDraft[] = [{ skill: catalog[0], arguments: '  src/auth.rs  ' }];
        expect(effectiveQuestionForSkills('   ', one)).toBe('/review src/auth.rs');
        expect(effectiveQuestionForSkills('Explain this', one)).toBe('Explain this');
        expect(buildExplicitSkills(one)).toEqual([{ skill_ref: 'bundled/review', arguments: 'src/auth.rs' }]);
        expect(buildExplicitSkills([{ skill: catalog[2], arguments: '  ' }])).toEqual([{ skill_ref: 'personal/notes' }]);
    });

    it('renders themed slash popover and selected skill chips with argument_hint placeholders', () => {
        const onSelect = vi.fn();
        const onChangeArguments = vi.fn();
        const onRemove = vi.fn();
        render(
            <>
                <AgentSlashSkillPopover skills={catalog.slice(0, 2)} activeIndex={0} onHover={vi.fn()} onSelect={onSelect} />
                <AgentSelectedSkillChips
                    items={[{ skill: catalog[0], arguments: '' }]}
                    onChangeArguments={onChangeArguments}
                    onRemove={onRemove}
                />
            </>,
        );

        fireEvent.mouseDown(screen.getByText('/deploy'));
        expect(onSelect).toHaveBeenCalledWith(catalog[1]);

        const argInput = screen.getByPlaceholderText('[path]');
        fireEvent.change(argInput, { target: { value: 'src/lib.rs' } });
        expect(onChangeArguments).toHaveBeenCalledWith('bundled/review', 'src/lib.rs');

        fireEvent.click(screen.getByRole('button', { name: /review/i }));
        expect(onRemove).toHaveBeenCalledWith('bundled/review');
    });
});
