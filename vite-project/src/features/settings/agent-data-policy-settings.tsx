import {
    ADVANCED_FIELDS, ALL_FIELDS, HISTORY_FIELDS, MEMORY_FIELDS, readPath, writePath, type FieldSpec,
} from '@/features/flags/flat-policy-limits';
import { useSettingsDraft } from '@/features/flags/settings-drafts';
import { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Disclosure } from '@/components/ui/disclosure';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { errorCodeOf } from '@/lib/desk-error-i18n';
import { formatBytes } from '@/lib/utils';
import { getAgentDataPolicy, updateAgentDataPolicy } from '@/services/clients';
import {
    deskErrorCodeEnum,
    type AgentDataPolicy,
    type AgentDataPolicyUpdate,
    type PolicyAssessment,
    type PolicyIssue,
    type PolicyView,
    type PolicyWriteData,
} from '@/services/types';

export type SavePolicyResult =
    | { kind: 'saved'; view: PolicyView }
    | { kind: 'invalid'; issues: PolicyIssue[] }
    | { kind: 'conflict'; currentRevision?: number };

export interface AgentDataPolicyApi {
    load(): Promise<PolicyView>;
    save(request: AgentDataPolicyUpdate): Promise<SavePolicyResult>;
}

export interface PolicyTransportResponse<T> {
    success: boolean;
    code: number;
    message?: string | null;
    data?: T;
}

function extractFailureResult(code: number | undefined, data: unknown): SavePolicyResult | null {
    if (code === deskErrorCodeEnum.REVISION_CONFLICT) {
        const currentRevision =
            data && typeof data === 'object' && 'current_revision' in data
            && typeof (data as { current_revision?: unknown }).current_revision === 'number'
                ? (data as { current_revision: number }).current_revision
                : undefined;
        return { kind: 'conflict', currentRevision };
    }
    if (code === deskErrorCodeEnum.INVALID_PARAMS) {
        const issues =
            data && typeof data === 'object' && 'issues' in data
            && Array.isArray((data as { issues?: unknown }).issues)
                ? (data as PolicyAssessment).issues
                : [];
        return { kind: 'invalid', issues };
    }
    return null;
}

export function createAgentDataPolicyApi(
    getPolicy: () => Promise<PolicyTransportResponse<PolicyView>>,
    postPolicy: (request: AgentDataPolicyUpdate) => Promise<PolicyTransportResponse<PolicyWriteData>>,
): AgentDataPolicyApi {
    return {
        async load() {
            const response = await getPolicy();
            if (!response.success || !response.data) {
                throw new Error(response.message || 'AI data policy unavailable');
            }
            return response.data;
        },
        async save(request) {
            try {
                const response = await postPolicy(request);
                if (!response.success) {
                    const mapped = extractFailureResult(response.code, response.data);
                    if (mapped) return mapped;
                    throw new Error(response.message || 'Save failed');
                }
                const payload = response.data;
                if (payload && typeof payload === 'object' && 'policy' in payload) {
                    return { kind: 'saved', view: payload };
                }
                if (payload && typeof payload === 'object' && 'current_revision' in payload) {
                    return { kind: 'conflict', currentRevision: payload.current_revision };
                }
                if (payload && typeof payload === 'object' && 'issues' in payload) {
                    return { kind: 'invalid', issues: payload.issues };
                }
                throw new Error('Unexpected save response');
            } catch (error) {
                const mapped = extractFailureResult(
                    errorCodeOf(error),
                    (error as { data?: unknown } | null)?.data,
                );
                if (mapped) return mapped;
                throw error;
            }
        },
    };
}

function buildDraftMap(policy: AgentDataPolicy): Record<string, string> {
    const draft: Record<string, string> = {};
    for (const spec of ALL_FIELDS) {
        const value = readPath(policy, spec.path);
        if (typeof value === 'number') {
            draft[spec.path] = String(value);
        }
    }
    return draft;
}

function parseInteger(raw: string): number | null {
    const trimmed = raw.trim();
    if (!/^\d+$/.test(trimmed)) return null;
    const parsed = Number(trimmed);
    return Number.isSafeInteger(parsed) ? parsed : null;
}

type Status = '' | 'loadFailed' | 'saved' | 'saveFailed' | 'conflict' | 'invalidForm';

export function AgentDataPolicyEditor({ api }: { api: AgentDataPolicyApi }) {
    const { t } = useTranslation();
    const [loaded, setLoaded] = useState<PolicyView | null>(null);
    const [draft, setDraft] = useState<Record<string, string>>({});
    const [busy, setBusy] = useState(false);
    const [status, setStatus] = useState<Status>('');
    const [conflictRevision, setConflictRevision] = useState<number | undefined>(undefined);
    const [warnings, setWarnings] = useState<PolicyIssue[]>([]);
    const [errors, setErrors] = useState<PolicyIssue[]>([]);
    const [invalidFields, setInvalidFields] = useState<Set<string>>(() => new Set());

    const applyView = useCallback((view: PolicyView) => {
        setLoaded(view);
        setDraft(buildDraftMap(view.policy));
        setWarnings(view.issues.filter(issue => issue.level === 'warning'));
        setErrors(view.issues.filter(issue => issue.level === 'error'));
        setInvalidFields(new Set());
        setConflictRevision(undefined);
    }, []);

    const load = useCallback(async () => {
        setBusy(true);
        setStatus('');
        try {
            applyView(await api.load());
        } catch {
            setLoaded(null);
            setStatus('loadFailed');
        } finally {
            setBusy(false);
        }
    }, [api, applyView]);

    useEffect(() => {
        void load();
    }, [load]);

    const onChangeField = (path: string, value: string) => {
        setDraft(prev => ({ ...prev, [path]: value }));
        setInvalidFields(prev => {
            if (!prev.has(path)) return prev;
            const next = new Set(prev);
            next.delete(path);
            return next;
        });
        if (status === 'saved' || status === 'saveFailed' || status === 'invalidForm') {
            setStatus('');
        }
        setErrors([]);
    };

    const save = async () => {
        if (!loaded) return;
        const badFields = new Set<string>();
        let nextPolicy: Record<string, unknown> = structuredClone(loaded.policy) as Record<string, unknown>;

        for (const spec of ALL_FIELDS) {
            const raw = draft[spec.path];
            if (raw === undefined) continue;
            const parsed = parseInteger(raw);
            if (parsed === null || parsed < 0) {
                badFields.add(spec.path);
                continue;
            }
            nextPolicy = writePath(nextPolicy, spec.path, parsed);
        }

        if (badFields.size > 0) {
            setInvalidFields(badFields);
            setStatus('invalidForm');
            return;
        }

        const expectedRevision = loaded.policy.revision;
        nextPolicy.revision = expectedRevision;

        setBusy(true);
        setStatus('');
        setErrors([]);
        try {
            const result = await api.save({
                expected_revision: expectedRevision,
                policy: nextPolicy as AgentDataPolicy,
            });
            if (result.kind === 'saved') {
                applyView(result.view);
                setStatus('saved');
            } else if (result.kind === 'invalid') {
                const serverErrors = result.issues.filter(issue => issue.level === 'error');
                const shown = serverErrors.length > 0 ? serverErrors : result.issues;
                setErrors(shown);
                setInvalidFields(new Set(shown.flatMap(issue => issue.fields)));
            } else {
                setConflictRevision(result.currentRevision);
                setStatus('conflict');
            }
        } catch {
            setStatus('saveFailed');
        } finally {
            setBusy(false);
        }
    };

    const dirty =
        loaded !== null &&
        Object.entries(buildDraftMap(loaded.policy)).some(([path, val]) => draft[path] !== val);

    useSettingsDraft(dirty);
    const renderField = (spec: FieldSpec) => {
        const raw = draft[spec.path] ?? '';
        const parsed = parseInteger(raw);
        const isInvalid =
            invalidFields.has(spec.path) || errors.some(issue => issue.fields.includes(spec.path));
        const inputId = `ai-data-policy-${spec.path.replaceAll('.', '-')}`;
        const label = spec.labelKey ? t(spec.labelKey) : spec.path;

        return (
            <div key={spec.path} className="space-y-1.5">
                <div className="flex flex-wrap items-center justify-between gap-2">
                    <Label htmlFor={inputId}>{label}</Label>
                    {!spec.labelKey && (
                        <span className="font-mono text-xs text-muted-foreground">{spec.path}</span>
                    )}
                </div>
                <Input
                    id={inputId} data-setting-key={`agent_data_policy.${spec.path}`}
                    type="text"
                    inputMode="numeric"
                    value={raw}
                    disabled={busy}
                    aria-invalid={isInvalid || undefined}
                    onChange={event => onChangeField(spec.path, event.target.value)}
                />
                {spec.hintKey && (
                    <p className="text-xs text-muted-foreground">{t(spec.hintKey)}</p>
                )}
                {spec.isBytes && parsed !== null && (
                    <p className="text-xs text-muted-foreground">
                        {t('pages.aiAgentDataPolicy.bytesFormatted', {
                            formatted: formatBytes(parsed),
                            bytes: parsed,
                        })}
                    </p>
                )}
            </div>
        );
    };

    return (
        <div className="p-4 max-w-4xl space-y-4">
            <Card>
                <CardHeader className="flex-row flex-wrap items-start justify-between gap-2 space-y-0">
                    <div className="space-y-1">
                        <CardTitle>{t('pages.aiAgentDataPolicy.title')}</CardTitle>
                        <CardDescription>{t('pages.aiAgentDataPolicy.description')}</CardDescription>
                    </div>
                    {loaded && (
                        <Badge variant="outline">
                            {t('pages.aiAgentDataPolicy.revisionLabel', {
                                revision: loaded.policy.revision,
                            })}
                        </Badge>
                    )}
                </CardHeader>
                <CardContent className="space-y-6">
                    {busy && !loaded && status === '' && (
                        <p role="status" className="text-sm text-muted-foreground">
                            {t('pages.aiAgentDataPolicy.loading')}
                        </p>
                    )}

                    {status === 'loadFailed' && (
                        <div className="flex flex-wrap items-center gap-2">
                            <p role="alert" className="text-sm text-destructive">
                                {t('pages.aiAgentDataPolicy.loadFailed')}
                            </p>
                            <Button
                                variant="outline"
                                size="sm"
                                disabled={busy}
                                onClick={() => void load()}
                            >
                                {t('pages.aiAgentDataPolicy.reload')}
                            </Button>
                        </div>
                    )}

                    {loaded && (
                        <>
                            {warnings.length > 0 && (
                                <div className="rounded-md border border-border bg-muted/40 p-3 space-y-1">
                                    <p className="text-sm font-medium">
                                        {t('pages.aiAgentDataPolicy.warningsTitle')}
                                    </p>
                                    <ul className="list-disc pl-5 text-xs text-muted-foreground space-y-0.5">
                                        {warnings.map((issue, index) => (
                                            <li key={`${issue.code}-${index}`}>{issue.message}</li>
                                        ))}
                                    </ul>
                                </div>
                            )}

                            {errors.length > 0 && (
                                <div
                                    role="alert"
                                    className="rounded-md border border-destructive/40 bg-destructive/10 p-3 space-y-1"
                                >
                                    <p className="text-sm font-medium text-destructive">
                                        {t('pages.aiAgentDataPolicy.errorsTitle')}
                                    </p>
                                    <ul className="list-disc pl-5 text-xs text-destructive space-y-0.5">
                                        {errors.map((issue, index) => (
                                            <li key={`${issue.code}-${index}`}>{issue.message}</li>
                                        ))}
                                    </ul>
                                </div>
                            )}

                            <section className="space-y-3">
                                <h3 className="text-sm font-semibold">
                                    {t('pages.aiAgentDataPolicy.section.memoryRetention')}
                                </h3>
                                <div className="grid gap-4 sm:grid-cols-2">
                                    {MEMORY_FIELDS.map(renderField)}
                                </div>
                            </section>

                            <section className="space-y-3">
                                <h3 className="text-sm font-semibold">
                                    {t('pages.aiAgentDataPolicy.section.historyPresentation')}
                                </h3>
                                <div className="grid gap-4 sm:grid-cols-2">
                                    {HISTORY_FIELDS.map(renderField)}
                                </div>
                            </section>

                            <Disclosure title={t('pages.aiAgentDataPolicy.section.advancedLimits')}>
                                <p className="mb-3 text-xs text-muted-foreground">
                                    {t('pages.aiAgentDataPolicy.advancedHint')}
                                </p>
                                <div className="grid gap-4 sm:grid-cols-2">
                                    {ADVANCED_FIELDS.map(renderField)}
                                </div>
                            </Disclosure>

                            <div className="flex flex-wrap items-center gap-2">
                                <Button
                                    disabled={busy || !dirty || status === 'conflict'}
                                    onClick={() => void save()}
                                >
                                    {t(
                                        busy
                                            ? 'pages.aiAgentDataPolicy.saving'
                                            : 'pages.aiAgentDataPolicy.save',
                                    )}
                                </Button>
                                <Button
                                    variant="outline"
                                    disabled={busy}
                                    onClick={() => void load()}
                                >
                                    {t('pages.aiAgentDataPolicy.reload')}
                                </Button>
                            </div>

                            {status === 'invalidForm' && (
                                <p role="alert" className="text-sm text-destructive">
                                    {t('pages.aiAgentDataPolicy.invalidForm')}
                                </p>
                            )}

                            {status === 'conflict' && (
                                <div className="flex flex-wrap items-center gap-2">
                                    <p role="alert" className="text-sm text-destructive">
                                        {conflictRevision != null
                                            ? t('pages.aiAgentDataPolicy.conflict', {
                                                  revision: conflictRevision,
                                              })
                                            : t('pages.aiAgentDataPolicy.conflictUnknown')}
                                    </p>
                                    <Button
                                        variant="outline"
                                        size="sm"
                                        disabled={busy}
                                        onClick={() => void load()}
                                    >
                                        {t('pages.aiAgentDataPolicy.reload')}
                                    </Button>
                                </div>
                            )}

                            {status === 'saveFailed' && (
                                <p role="alert" className="text-sm text-destructive">
                                    {t('pages.aiAgentDataPolicy.saveFailed')}
                                </p>
                            )}

                            <div role="status" aria-live="polite">
                                {status === 'saved' && (
                                    <p className="text-sm">{t('pages.aiAgentDataPolicy.saved')}</p>
                                )}
                            </div>
                        </>
                    )}
                </CardContent>
            </Card>
        </div>
    );
}

const ossApi = createAgentDataPolicyApi(
    () => getAgentDataPolicy(),
    (request) => updateAgentDataPolicy(request),
);

export default function AgentDataPolicySettingsPage() {
    return <AgentDataPolicyEditor api={ossApi} />;
}
