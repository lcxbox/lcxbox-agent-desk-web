import { useSettingsDraft, useSettingsSaved } from '../flags/settings-drafts';
import { useCallback, useEffect, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card';
import { Label } from '@/components/ui/label';
import { Switch } from '@/components/ui/switch';
import { Textarea } from '@/components/ui/textarea';
import type { AgentDataSettingsView, UserInstructions } from '@/services/types';
import { AiAgentHubLayout } from './ai-agent-hub-layout';
import { agentSettingsErrorKey, getAgentDataSettings, getAgentPersonalization,
    saveAgentDataSettings, saveAgentPersonalization,
    validPersonalization } from './agent-data-api';

import { PageTitle } from '@/features/layout/shell-header';
const prefix = 'pages.aiAgent.personalization.';

// Server revisions remain the authority. An uncertain write is never retried
// with a fresh revision automatically; only an explicit reload replaces drafts.
function usePreference<T>(read: () => Promise<T>, write: (base: T, draft: T) => Promise<T>) {
    const settingsSaved = useSettingsSaved();
    const [base, setBase] = useState<T | null>(null);
    const [draft, setDraft] = useState<T | null>(null);
    const [busy, setBusy] = useState<'load' | 'save' | null>('load');
    const [error, setError] = useState('');
    const [saved, setSaved] = useState(false);
    const epoch = useRef(0);
    const posting = useRef(false);
    const reload = useCallback(async () => {
        if (posting.current) return;
        const own = ++epoch.current;
        setBusy('load'); setError(''); setSaved(false);
        try {
            const next = await read();
            if (own !== epoch.current) return;
            setBase(next); setDraft(next);
        } catch (cause) { if (own === epoch.current) setError(agentSettingsErrorKey(cause)); }
        finally { if (own === epoch.current) setBusy(null); }
    }, [read]);
    useEffect(() => { void reload(); return () => { epoch.current += 1; }; }, [reload]);
    const commit = async () => {
        if (!base || !draft || posting.current || busy) return;
        posting.current = true;
        const own = ++epoch.current;
        setBusy('save'); setError(''); setSaved(false);
        try {
            const next = await write(base, draft);
            if (own !== epoch.current) return;
            setBase(next); setDraft(next); setSaved(true); settingsSaved?.();
        } catch (cause) { if (own === epoch.current) setError(agentSettingsErrorKey(cause)); }
        finally { posting.current = false; if (own === epoch.current) setBusy(null); }
    };
    const edit = (next: T) => { setDraft(next); setSaved(false); };
    const dirty = base != null && JSON.stringify(base) !== JSON.stringify(draft);
    useSettingsDraft(dirty);
    return { base, draft, edit, busy, error, saved, reload, commit, dirty };
}

const writeInstructions = (base: UserInstructions, draft: UserInstructions) => saveAgentPersonalization({
    expected_revision: base.revision, content: draft.content,
});
const writeSettings = (base: AgentDataSettingsView, draft: AgentDataSettingsView) => saveAgentDataSettings({
    expected_revision: base.settings.revision,
    automatic_memory_enabled: draft.settings.automatic_memory_enabled,
    model_history_search_enabled: draft.settings.model_history_search_enabled,
    explanation_version: Math.max(1, draft.settings.explanation_version),
});

function PersonalInstructions({ maximumBytes }: { maximumBytes?: number }) {
    const { t } = useTranslation();
    const value = usePreference(getAgentPersonalization, writeInstructions);
    const bytes = new TextEncoder().encode(value.draft?.content ?? '').byteLength;
    const valid = value.draft != null && maximumBytes != null && validPersonalization(value.draft.content, maximumBytes);
    return <Card><CardHeader>
        <CardTitle>{t(`${prefix}instructionsTitle`)}</CardTitle>
    </CardHeader><CardContent className="space-y-4">
        {value.draft && <>
            <Label className="sr-only" htmlFor="agent-personal-instructions">{t(`${prefix}instructionsLabel`)}</Label>
            <Textarea id="agent-personal-instructions" data-setting-key="agent_user_instructions.content" rows={6} value={value.draft.content} disabled={!!value.busy}
                aria-describedby="agent-personal-instructions-help" aria-invalid={!valid}
                placeholder={t(`${prefix}instructionsPlaceholder`)}
                onChange={event => value.edit({ ...value.draft!, content: event.target.value })} />
            <p id="agent-personal-instructions-help" className="text-sm text-muted-foreground">
                {t(`${prefix}bytes`, { bytes, maximum: maximumBytes ?? 0 })}
            </p>
            {!valid && <p role="alert" className="text-sm text-destructive">{t(`${prefix}tooLong`)}</p>}
        </>}
        {value.error && <p role="alert" className="text-sm text-destructive">{t(value.error)}</p>}
        {value.saved && <p role="status" className="text-sm">{t(`${prefix}instructionsSaved`)}</p>}
        {value.busy === 'load' && <p role="status">{t(`${prefix}loading`)}</p>}
        <div className="flex flex-wrap gap-2">
            <Button disabled={!!value.busy || !value.dirty || !valid} onClick={() => { void value.commit(); }}>
                {t(`${prefix}saveInstructions`)}
            </Button>
            <Button variant="outline" disabled={!!value.busy} onClick={() => { void value.reload(); }}>{t(`${prefix}reload`)}</Button>
        </div>
    </CardContent></Card>;
}

function AgentDataPreferences({ value }: { value: ReturnType<typeof usePreference<AgentDataSettingsView>> }) {
    const { t } = useTranslation();
    const draft = value.draft;
    const valid = draft != null;
    const edit = (next: Partial<AgentDataSettingsView['settings']>) => {
        if (draft) value.edit({ ...draft, settings: { ...draft.settings, ...next } });
    };
    return <Card><CardHeader>
        <CardTitle>{t(`${prefix}dataTitle`)}</CardTitle>
    </CardHeader><CardContent className="space-y-5">
        {draft && <>
            <div className="flex items-center justify-between gap-4">
                <Label htmlFor="agent-automatic-memory">{t(`${prefix}automaticMemory`)}</Label>
                <Switch id="agent-automatic-memory" data-setting-key="agent_data_settings.automatic_memory_enabled" checked={draft.settings.automatic_memory_enabled} disabled={!!value.busy}
                    onCheckedChange={checked => edit({ automatic_memory_enabled: checked })} />
            </div>
            <div className="flex items-start justify-between gap-4">
                <div className="space-y-1"><Label htmlFor="agent-history-search">{t(`${prefix}historySearch`)}</Label>
                    <p id="agent-history-search-help" className="text-sm text-muted-foreground">{t(`${prefix}historySearchDescription`, { days: draft.policy.history_retention_days })}</p></div>
                <Switch id="agent-history-search" data-setting-key="agent_data_settings.model_history_search_enabled" checked={draft.settings.model_history_search_enabled} disabled={!!value.busy}
                    aria-describedby="agent-history-search-help" onCheckedChange={checked => edit({ model_history_search_enabled: checked })} />
            </div>
        </>}
        {value.error && <p role="alert" className="text-sm text-destructive">{t(value.error)}</p>}
        {value.saved && <p role="status" className="text-sm">{t(`${prefix}settingsSaved`)}</p>}
        {value.busy === 'load' && <p role="status">{t(`${prefix}loading`)}</p>}
        <div className="flex flex-wrap gap-2">
            <Button disabled={!!value.busy || !value.dirty || !valid} onClick={() => { void value.commit(); }}>{t(`${prefix}saveSettings`)}</Button>
            <Button variant="outline" disabled={!!value.busy} onClick={() => { void value.reload(); }}>{t(`${prefix}reload`)}</Button>
            <Button variant="link" asChild><Link to="/ai-agent/memories">{t(`${prefix}manageMemories`)}</Link></Button>
        </div>
    </CardContent></Card>;
}

export function AgentPreferences() {
    const preferences = usePreference(getAgentDataSettings, writeSettings);
    return <div className="space-y-4">
        <PersonalInstructions maximumBytes={preferences.base?.policy.limits?.memory?.user_instructions_bytes} />
        <AgentDataPreferences value={preferences} />
    </div>;
}

export default function AiAgentPersonalization() {
    const { t } = useTranslation();
    return <AiAgentHubLayout>
        <PageTitle className="text-2xl font-semibold">{t(`${prefix}title`)}</PageTitle>
        <AgentPreferences />
    </AiAgentHubLayout>;
}
