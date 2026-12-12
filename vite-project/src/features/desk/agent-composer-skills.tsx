import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import { Sparkles, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import type { ExplicitSkillInvocation, InvocableSkillDto } from '@/services/types';

export const MAX_EXPLICIT_SKILLS_PER_ASK = 4;

export type SelectedSkillDraft = {
    skill: InvocableSkillDto;
    arguments: string;
};

export type SlashQueryMatch = {
    startIndex: number;
    query: string;
};

export function matchSlashQuery(text: string): SlashQueryMatch | null {
    if (!text) return null;
    const slash = text.lastIndexOf('/');
    if (slash < 0) return null;
    if (slash > 0 && !/\s/.test(text[slash - 1])) return null;
    const after = text.slice(slash + 1);
    if (/\s/.test(after)) return null;
    return { startIndex: slash, query: after };
}

export function removeSlashQuery(text: string, match: SlashQueryMatch): string {
    return text.slice(0, match.startIndex).trimEnd();
}

export function filterInvocableSkills(
    skills: readonly InvocableSkillDto[],
    selectedRefs: ReadonlySet<string>,
    query: string,
): InvocableSkillDto[] {
    const q = query.trim().toLowerCase();
    return skills.filter(item => {
        if (selectedRefs.has(item.skillRef)) return false;
        if (!q) return true;
        return item.name.toLowerCase().includes(q)
            || item.skillRef.toLowerCase().includes(q)
            || item.description.toLowerCase().includes(q);
    });
}

export function addSelectedSkill(
    selected: readonly SelectedSkillDraft[],
    skill: InvocableSkillDto,
): SelectedSkillDraft[] {
    if (selected.length >= MAX_EXPLICIT_SKILLS_PER_ASK || selected.some(item => item.skill.skillRef === skill.skillRef)) {
        return [...selected];
    }
    return [...selected, { skill, arguments: '' }];
}

export function buildExplicitSkills(
    selected: readonly SelectedSkillDraft[],
    serializedArguments?: readonly string[],
): ExplicitSkillInvocation[] {
    return selected.slice(0, MAX_EXPLICIT_SKILLS_PER_ASK).map((item, index) => {
        const raw = serializedArguments && index < serializedArguments.length ? serializedArguments[index] : item.arguments;
        const trimmed = raw.trim();
        return trimmed ? { skill_ref: item.skill.skillRef, arguments: trimmed } : { skill_ref: item.skill.skillRef };
    });
}

export function effectiveQuestionForSkills(
    question: string,
    selected: readonly SelectedSkillDraft[],
): string {
    const trimmed = question.trim();
    if (trimmed) return trimmed;
    if (!selected.length) return '';
    return selected.map(item => {
        const args = item.arguments.trim();
        return args ? `/${item.skill.name} ${args}` : `/${item.skill.name}`;
    }).join(' ');
}

export function AgentSlashSkillPopover({
    skills,
    activeIndex,
    onHover,
    onSelect,
}: {
    skills: readonly InvocableSkillDto[];
    activeIndex: number;
    onHover: (index: number) => void;
    onSelect: (skill: InvocableSkillDto) => void;
}) {
    const { t } = useTranslation();
    const listId = useId();
    if (!skills.length) return null;
    return (
        <div
            id={listId}
            role="listbox"
            aria-label={t('pages.aiAgent.skills.listbox')}
            data-testid="agent-slash-skill-popover"
            className="max-h-56 overflow-y-auto rounded-md border bg-popover p-1 text-popover-foreground shadow-md"
        >
            {skills.slice(0, 8).map((skill, index) => {
                const active = index === activeIndex;
                return (
                    <button
                        key={skill.skillRef}
                        type="button"
                        role="option"
                        aria-selected={active}
                        onMouseDown={event => { event.preventDefault(); onSelect(skill); }}
                        onMouseEnter={() => onHover(index)}
                        className={`flex w-full flex-col gap-0.5 rounded-sm px-2.5 py-1.5 text-left text-xs transition-colors ${
                            active ? 'bg-accent text-accent-foreground' : 'hover:bg-accent/60'
                        }`}
                    >
                        <div className="flex min-w-0 items-center gap-1.5">
                            <Sparkles className="h-3.5 w-3.5 shrink-0 text-primary" aria-hidden="true" />
                            <span className="font-medium">/{skill.name}</span>
                            <span className="rounded bg-muted px-1 py-0.5 text-[10px] text-muted-foreground">
                                {t(`pages.aiAgent.skills.scope.${skill.scope}`)}
                            </span>
                            {skill.argumentHint && (
                                <span className="truncate font-mono text-[11px] text-muted-foreground">
                                    {skill.argumentHint}
                                </span>
                            )}
                        </div>
                        {skill.description && (
                            <span className="truncate text-[11px] text-muted-foreground">{skill.description}</span>
                        )}
                    </button>
                );
            })}
        </div>
    );
}

export function AgentSelectedSkillChips({
    items,
    disabled,
    onChangeArguments,
    onRemove,
}: {
    items: readonly SelectedSkillDraft[];
    disabled?: boolean;
    onChangeArguments: (skillRef: string, value: string) => void;
    onRemove: (skillRef: string) => void;
}) {
    const { t } = useTranslation();
    if (!items.length) return null;
    return (
        <div className="space-y-1.5" data-testid="agent-composer-skills">
            <div className="flex flex-wrap gap-1.5">
                {items.map(item => (
                    <div
                        key={item.skill.skillRef}
                        className="flex min-w-0 max-w-full flex-1 basis-56 flex-col gap-1 rounded-md border bg-muted/40 px-2 py-1.5 text-xs"
                    >
                        <div className="flex items-center gap-1.5">
                            <Sparkles className="h-3.5 w-3.5 shrink-0 text-primary" aria-hidden="true" />
                            <span className="truncate font-medium">/{item.skill.name}</span>
                            <span className="shrink-0 rounded bg-background px-1 py-0.5 text-[10px] text-muted-foreground">
                                {t(`pages.aiAgent.skills.scope.${item.skill.scope}`)}
                            </span>
                            <Button
                                type="button"
                                variant="ghost"
                                size="icon"
                                className="ml-auto h-5 w-5 shrink-0"
                                aria-label={`${t('pages.aiAgent.skills.remove')} ${item.skill.name}`}
                                title={t('pages.aiAgent.skills.remove')}
                                disabled={disabled}
                                onClick={() => onRemove(item.skill.skillRef)}
                            >
                                <X className="h-3 w-3" aria-hidden="true" />
                            </Button>
                        </div>
                        <Input
                            value={item.arguments}
                            disabled={disabled}
                            onChange={event => onChangeArguments(item.skill.skillRef, event.target.value)}
                            placeholder={item.skill.argumentHint ?? t('pages.aiAgent.skills.argumentsPlaceholder')}
                            aria-label={`${item.skill.name} ${t('pages.aiAgent.skills.argumentsPlaceholder')}`}
                            className="h-7 bg-background px-2 text-xs"
                        />
                    </div>
                ))}
            </div>
        </div>
    );
}
