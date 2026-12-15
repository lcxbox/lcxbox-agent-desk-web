import { useSettingsDraft } from '@/features/flags/settings-drafts';
import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Switch } from '@/components/ui/switch';
import type { AutomationPolicy } from '@/services/types';

const path = '/api/admin/system/automation-policy';
const minimum = 1;
const maximum = 500;

function validLimit(value: number): boolean {
    return Number.isSafeInteger(value) && value >= minimum && value <= maximum;
}

function validPolicy(value: AutomationPolicy | undefined): value is AutomationPolicy {
    return !!value && value.schemaVersion === 1 && Number.isSafeInteger(value.revision)
        && value.revision >= 0 && validLimit(value.maxAutoTurnsPerChain)
        && typeof value.autoTriggerEnabled === 'boolean';
}

export default function AutomationPolicySettings() {
    const { t } = useTranslation();
    const [current, setCurrent] = useState<AutomationPolicy | null>(null);
    const [input, setInput] = useState('');
    const [enabled, setEnabled] = useState(true);
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState('');
    const [saved, setSaved] = useState(false);
    const adopt = (policy: AutomationPolicy) => {
        setCurrent(policy);
        setInput(String(policy.maxAutoTurnsPerChain));
        setEnabled(policy.autoTriggerEnabled);
    };
    const reload = async () => {
        setBusy(true); setError(''); setSaved(false);
        try {
            const response = await fetch(path, { credentials: 'include', cache: 'no-store' });
            const body = await response.json();
            if (!response.ok || !body?.success || !validPolicy(body.data)) throw new Error(body?.message ?? t('pages.aiAgent.automationPolicyLoadFailed'));
            adopt(body.data);
        } catch (cause) {
            setCurrent(null);
            setError(cause instanceof Error ? cause.message : t('pages.aiAgent.automationPolicyLoadFailed'));
        } finally { setBusy(false); }
    };
    useEffect(() => { void reload(); }, []);
    const next = Number(input);
    const valid = validLimit(next);
    const dirty = !!current
        && (current.maxAutoTurnsPerChain !== next || current.autoTriggerEnabled !== enabled);
    useSettingsDraft(dirty || (!current && !!input));
    const save = async () => {
        if (!current || !valid || !dirty || busy) return;
        setBusy(true); setError(''); setSaved(false);
        try {
            const response = await fetch(path, {
                method: 'PUT', credentials: 'include', cache: 'no-store',
                headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
                body: JSON.stringify({
                    expectedRevision: current.revision,
                    maxAutoTurnsPerChain: next,
                    autoTriggerEnabled: enabled,
                }),
            });
            const body = await response.json();
            if (!response.ok || !body?.success || !validPolicy(body.data)) throw new Error(body?.message ?? t('pages.aiAgent.automationPolicySaveFailed'));
            adopt(body.data); setSaved(true);
        } catch (cause) {
            setCurrent(null);
            setError(cause instanceof Error ? cause.message : t('pages.aiAgent.automationPolicySaveFailed'));
        } finally { setBusy(false); }
    };
    return <Card>
        <CardHeader><CardTitle>{t('pages.aiAgent.automationPolicyTitle')}</CardTitle></CardHeader>
        <CardContent className="space-y-4">
            <p className="text-sm text-muted-foreground">{t('pages.aiAgent.automationPolicyDescription')}</p>
            <div className="flex flex-wrap items-center gap-3">
                <label htmlFor="auto-trigger-enabled" className="min-w-56">{t('pages.aiAgent.automationPolicyEnabled')}</label>
                <Switch id="auto-trigger-enabled" data-setting-key="automation_policy.auto_trigger_enabled" checked={enabled} disabled={!current || busy}
                    onCheckedChange={(value) => { setSaved(false); setEnabled(value); }} />
            </div>
            <div className="flex flex-wrap items-center gap-3">
                <label htmlFor="max-auto-turns-per-chain" className="min-w-56">{t('pages.aiAgent.automationPolicyMaxTurns')}</label>
                <Input id="max-auto-turns-per-chain" data-setting-key="automation_policy.max_auto_turns_per_chain" className="w-32" type="number" min={minimum} max={maximum} step={1}
                    value={input} disabled={!current || busy}
                    onChange={(event) => { setSaved(false); setInput(event.target.value); }} />
            </div>
            {error && <p role="alert" className="text-destructive">{error}</p>}
            {current && !valid && <p role="alert" className="text-destructive">{t('pages.aiAgent.automationPolicyInvalid')}</p>}
            {saved && <p role="status">{t('pages.aiAgent.automationPolicySaved')}</p>}
            <div className="flex gap-2">
                <Button onClick={() => void save()} disabled={!current || busy || !valid || !dirty}>{t('pages.aiAgent.goalBudgetSave')}</Button>
                <Button variant="outline" onClick={() => void reload()} disabled={busy}>{t('pages.aiAgent.goalBudgetReload')}</Button>
            </div>
        </CardContent>
    </Card>;
}
