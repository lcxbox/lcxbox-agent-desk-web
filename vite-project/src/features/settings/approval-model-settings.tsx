import { useSettingsDraft } from '@/features/flags/settings-drafts';
import { ApprovalRuntimeSettingsPanel } from '@/features/approval/runtime-settings';
import { ApprovalTraceSettingsPanel } from '@/features/approval/settings';
import {
    CONTEXT_WINDOW_TOKEN_PRESETS, MAX_MODEL_CONTEXT_TOKENS, MIN_MODEL_CONTEXT_TOKENS,
    modelProtocols, outputLimitFields,
} from '@/lib/model-protocol-options';
import {
    ACTIVE_GATEWAY_TARGET, type CreateProfileSubmission, endpointMatches, GatewayProfileBar,
} from '@/components/gateway-profile-bar';
import { ModelThinkingSettings } from '@/components/model-thinking-settings';
import { useEffect, useEffectEvent, useRef, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { Loader2 } from 'lucide-react';
import {
    activateApprovalModelProviderProfile,
    createApprovalModelProviderProfile,
    deleteApprovalModelProviderProfile,
    getApprovalModelProvider,
    getModelProvider,
    reuseAiGatewayForApproval,
    testApprovalModelProvider,
    updateApprovalModelProvider,
    updateApprovalModelProviderProfile,
} from '@/services/clients';
import type {
    ApprovalGatewaySnapshotPublic,
    ApprovalModelProfilesPublic,
    ApprovalModelProbeParams,
    ApprovalModelPublic,
    ApprovalModelReuseParams,
    ApprovalModelUpdate,
    ModelProviderPublic,
    SavedApprovalGatewayProfilePublic,
} from '@/services/types';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Switch } from '@/components/ui/switch';
import { Textarea } from '@/components/ui/textarea';
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select';
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from '@/components/ui/alert-dialog';
import { useToast } from '@/hooks/use-toast';
import { APPROVAL_MODEL_ERROR_KEYS, deskErrorKey, errorCodeOf } from '@/lib/desk-error-i18n';
import { changedFields } from './settings-payload';

import { PageTitle } from '@/features/layout/shell-header';

const LIMIT_FIELDS = [
    { name: 'runtime_max_output_tokens', labelKey: 'pages.aiModel.settings.runtimeBudget', minimum: 1, maximum: Number.MAX_SAFE_INTEGER },
    { name: 'max_context_tokens', labelKey: 'pages.aiModel.settings.maxContextTokens', minimum: MIN_MODEL_CONTEXT_TOKENS, maximum: MAX_MODEL_CONTEXT_TOKENS },
] as const;

type Editor = {
    enabled: boolean;
    wire_protocol: string;
    model: string;
    base_url: string;
    api_key: string;
    clear_api_key: boolean;
    request_options_text: string;
    reasoning_contract: string;
    anthropic_prefix_binding: boolean;
    output_limit_field: string;
    runtime_max_output_tokens: number;
    max_context_tokens: number;
};

function editorFromActive(config: ApprovalModelPublic): Editor {
    return {
        enabled: config.enabled,
        wire_protocol: config.wire_protocol ?? 'open_ai_chat_completions',
        model: config.model ?? '',
        base_url: config.base_url ?? '',
        api_key: '',
        clear_api_key: false,
        request_options_text: JSON.stringify(config.request_options, null, 2),
        reasoning_contract: config.reasoning_contract ?? 'conservative',
        anthropic_prefix_binding: config.anthropic_prefix_binding ?? false,
        output_limit_field: config.output_limit_field,
        runtime_max_output_tokens: config.runtime_max_output_tokens,
        max_context_tokens: config.max_context_tokens ?? 131072,
    };
}

function editorFromProfile(profile: SavedApprovalGatewayProfilePublic, active?: ApprovalModelPublic | null): Editor {
    return {
        enabled: active?.enabled ?? true,
        wire_protocol: profile.wire_protocol,
        model: profile.model,
        base_url: profile.base_url,
        api_key: '',
        clear_api_key: false,
        request_options_text: JSON.stringify(profile.request_options, null, 2),
        reasoning_contract: profile.reasoning_contract ?? 'conservative',
        anthropic_prefix_binding: profile.anthropic_prefix_binding ?? false,
        output_limit_field: profile.output_limit_field,
        runtime_max_output_tokens: profile.runtime_max_output_tokens,
        max_context_tokens: profile.max_context_tokens,
    };
}

function parseEditorOptions(editor: Editor): Record<string, unknown> {
    const request_options: unknown = JSON.parse(editor.request_options_text);
    if (!request_options || typeof request_options !== 'object' || Array.isArray(request_options)) throw new Error();
    if (!editor.model.trim() || !editor.base_url.trim()
        || !modelProtocols.some(protocol => protocol === editor.wire_protocol)
        || !outputLimitFields(editor.wire_protocol).includes(editor.output_limit_field)
        || LIMIT_FIELDS.some(({ name, minimum, maximum }) => !Number.isSafeInteger(editor[name])
            || editor[name] < minimum || editor[name] > maximum)) {
        throw new Error();
    }
    return request_options as Record<string, unknown>;
}

function buildProbeParams(
    editor: Editor,
    selectedProfile: SavedApprovalGatewayProfilePublic | null,
    profiles: ApprovalModelProfilesPublic,
): ApprovalModelProbeParams {
    const request_options = parseEditorOptions(editor);
    if (editor.clear_api_key) throw new Error();
    const typedKey = editor.api_key.trim() === '' ? undefined : editor.api_key;
    const targetProfile = selectedProfile ?? (
        profiles.active_profile_id
            ? profiles.profiles.find(p => p.id === profiles.active_profile_id) ?? null
            : null
    );
    const canUseSavedProfile = !!targetProfile
        && targetProfile.api_key_set
        && !typedKey
        && endpointMatches(targetProfile.wire_protocol, targetProfile.base_url, editor.wire_protocol, editor.base_url);

    if (canUseSavedProfile) {
        return {
            target: 'saved_profile',
            profile_id: targetProfile.id,
            expected_profiles_revision: profiles.revision,
            model: editor.model,
            request_options,
            reasoning_contract: editor.reasoning_contract,
            anthropic_prefix_binding: editor.anthropic_prefix_binding,
            output_limit_field: editor.output_limit_field,
            runtime_max_output_tokens: editor.runtime_max_output_tokens,
            max_context_tokens: editor.max_context_tokens,
        };
    }
    return {
        target: 'draft',
        wire_protocol: editor.wire_protocol,
        model: editor.model,
        base_url: editor.base_url,
        request_options,
        reasoning_contract: editor.reasoning_contract,
        anthropic_prefix_binding: editor.anthropic_prefix_binding,
        output_limit_field: editor.output_limit_field,
        runtime_max_output_tokens: editor.runtime_max_output_tokens,
        max_context_tokens: editor.max_context_tokens,
        ...(typedKey ? { api_key: typedKey } : {}),
    };
}

function canReuseGateway(config: ModelProviderPublic | null): boolean {
    return !!config && !!config.model?.trim() && !!config.base_url?.trim() && config.api_key_set
        && modelProtocols.some(protocol => protocol === config.wire_protocol)
        && LIMIT_FIELDS.every(({ name, minimum, maximum }) => {
            const value = config[name];
            return typeof value === 'number' && Number.isSafeInteger(value) && value >= minimum && value <= maximum;
        });
}

function canProbeApprovalTarget(
    config: ApprovalModelPublic | null,
    selectedProfile: SavedApprovalGatewayProfilePublic | null,
    profiles: ApprovalModelProfilesPublic,
): boolean {
    const targetApiKeySet = selectedProfile ? selectedProfile.api_key_set : (config?.api_key_set ?? false);
    if (!targetApiKeySet) return false;
    const editor = selectedProfile
        ? editorFromProfile(selectedProfile, config)
        : (config && config.wire_protocol && config.max_context_tokens != null ? editorFromActive(config) : null);
    if (!editor) return false;
    try {
        buildProbeParams(editor, selectedProfile, profiles);
        return true;
    } catch {
        return false;
    }
}

export function ApprovalModelSettings() {
    const { t } = useTranslation();
    const { toast } = useToast();
    const requestSeqRef = useRef(0);
    const [config, setConfig] = useState<ApprovalModelPublic | null>(null);
    const [profiles, setProfiles] = useState<ApprovalModelProfilesPublic>({
        revision: '1',
        active_profile_id: null,
        profiles: [],
    });
    const [selectedTarget, setSelectedTarget] = useState<string>(ACTIVE_GATEWAY_TARGET);
    const [editor, setEditor] = useState<Editor | null>(null);
    const [baseline, setBaseline] = useState<Editor | null>(null);
    const [loading, setLoading] = useState(true);
    const [busy, setBusy] = useState(false);
    const [gateway, setGateway] = useState<ModelProviderPublic | null>(null);
    const [gatewayLoading, setGatewayLoading] = useState(true);
    const [gatewayError, setGatewayError] = useState(false);
    const [reuseConfirmation, setReuseConfirmation] = useState<ApprovalModelReuseParams | null>(null);

    const selectedProfile = profiles.profiles.find(p => p.id === selectedTarget) ?? null;

    const applySnapshot = (
        fresh: ApprovalGatewaySnapshotPublic,
        targetOverride?: string,
        preserveConcurrentEdits = false,
    ) => {
        setConfig(fresh.active);
        setProfiles(fresh.profiles);
        const requested = targetOverride ?? selectedTarget;
        const matched = fresh.profiles.profiles.find(p => p.id === requested) ?? null;
        const resolved = requested !== ACTIVE_GATEWAY_TARGET && !matched ? ACTIVE_GATEWAY_TARGET : requested;
        setSelectedTarget(resolved);
        const nextBaseline = matched ? editorFromProfile(matched, fresh.active) : editorFromActive(fresh.active);
        setBaseline(nextBaseline);
        setEditor(current => {
            if (!preserveConcurrentEdits || !current || !baseline) return nextBaseline;
            const concurrent = changedFields(baseline, current);
            return { ...nextBaseline, ...concurrent };
        });
    };

    const succeed = (description: string) => toast({ title: t('pages.system.settings.success'), description });
    const failure = (caught: unknown, fallback: string) => {
        const key = deskErrorKey(APPROVAL_MODEL_ERROR_KEYS, errorCodeOf(caught));
        const detail = caught instanceof Error ? caught.message.replace(/^Custom desk error\(-?\d+\):\s*/, '') : '';
        toast({
            variant: 'destructive',
            title: fallback,
            description: key ? t(key, { tokens: config?.runtime_max_output_tokens }) : detail || fallback,
            duration: 15000,
        });
    };

    const loadFailure = useEffectEvent((error: unknown) => failure(error, t('pages.approvalModel.loadFailed')));
    useEffect(() => {
        let cancelled = false;
        void getApprovalModelProvider().then(result => {
            if (cancelled) return;
            if (!result.success || !result.data) { loadFailure(null); return; }
            applySnapshot(result.data, result.data.profiles.active_profile_id ?? ACTIVE_GATEWAY_TARGET);
        }).catch(caught => { if (!cancelled) loadFailure(caught); })
            .finally(() => { if (!cancelled) setLoading(false); });
        void getModelProvider().then(result => {
            if (cancelled) return;
            setGateway(result.success && result.data ? result.data.active : null);
            setGatewayError(!result.success || !result.data);
        }).catch(() => { if (!cancelled) { setGateway(null); setGatewayError(true); } })
            .finally(() => { if (!cancelled) setGatewayLoading(false); });
        return () => { cancelled = true; };
    }, [t]);

    const refetchLatestWithoutOverwritingDraft = async (seq: number) => {
        try {
            const fresh = await getApprovalModelProvider();
            if (seq !== requestSeqRef.current || !fresh.success || !fresh.data) return;
            setConfig(fresh.data.active);
            setProfiles(fresh.data.profiles);
        } catch {
            // Preserve current draft on transient refetch failure.
        }
    };

    const reload = async () => {
        const seq = ++requestSeqRef.current;
        setBusy(true); setGatewayLoading(true);
        try {
            const [approval, source] = await Promise.allSettled([getApprovalModelProvider(), getModelProvider()]);
            if (seq !== requestSeqRef.current) return;
            if (source.status === 'fulfilled' && source.value.success && source.value.data) {
                setGateway(source.value.data.active); setGatewayError(false);
            } else { setGateway(null); setGatewayError(true); }
            if (approval.status === 'rejected') throw approval.reason;
            const result = approval.value;
            if (!result.success || !result.data) throw new Error(result.message || t('pages.approvalModel.loadFailed'));
            applySnapshot(result.data);
        } catch (caught) { failure(caught, t('pages.approvalModel.loadFailed')); }
        finally { if (seq === requestSeqRef.current) { setBusy(false); setGatewayLoading(false); } }
    };

    const handleSelectTarget = (nextTarget: string) => {
        if (!config) return;
        setSelectedTarget(nextTarget);
        const profile = profiles.profiles.find(p => p.id === nextTarget) ?? null;
        const nextBaseline = profile ? editorFromProfile(profile, config) : editorFromActive(config);
        setBaseline(nextBaseline);
        setEditor(nextBaseline);
    };

    const dirty = !!baseline && !!editor && JSON.stringify(editor) !== JSON.stringify(baseline);
    useSettingsDraft(dirty);
    const canTest = !busy && !dirty && !(editor?.clear_api_key ?? false)
        && canProbeApprovalTarget(config, selectedProfile, profiles);

    const change = <K extends keyof Editor>(key: K, value: Editor[K]) => {
        setEditor(current => current && { ...current, [key]: value });
    };

    const save = async (event: FormEvent) => {
        event.preventDefault();
        if (!config || !editor || !baseline || busy) return;
        let request_options: Record<string, unknown>;
        try { request_options = parseEditorOptions(editor); }
        catch { failure(null, t('pages.approvalModel.invalid')); return; }

        const seq = ++requestSeqRef.current;
        const submittedKey = editor.clear_api_key ? '' : editor.api_key.trim() ? editor.api_key : undefined;
        setBusy(true);
        try {
            let result: { success?: boolean; data?: ApprovalGatewaySnapshotPublic | null; message?: string | null };
            if (selectedProfile) {
                const isActive = profiles.active_profile_id === selectedProfile.id;
                result = await updateApprovalModelProviderProfile(selectedProfile.id, {
                    expected_profiles_revision: profiles.revision,
                    ...(isActive ? {
                        expected_configuration_revision: config.configuration_revision,
                        expected_connection_revision: config.connection_revision,
                        expected_profile_revision: config.profile_revision,
                    } : {}),
                    name: selectedProfile.name,
                    wire_protocol: editor.wire_protocol,
                    model: editor.model,
                    base_url: editor.base_url,
                    ...(submittedKey !== undefined ? { api_key: submittedKey } : {}),
                    request_options,
                    reasoning_contract: editor.reasoning_contract,
                    anthropic_prefix_binding: editor.anthropic_prefix_binding,
                    output_limit_field: editor.output_limit_field,
                    runtime_max_output_tokens: editor.runtime_max_output_tokens,
                    max_context_tokens: editor.max_context_tokens,
                });
            } else {
                const diff = changedFields(baseline, editor);
                const initialEmpty = !config.wire_protocol || !config.model || !config.base_url || config.max_context_tokens == null;
                const include = <K extends keyof Editor>(field: K) => initialEmpty || field in diff;
                const payload: ApprovalModelUpdate = {
                    expected_configuration_revision: config.configuration_revision,
                    expected_connection_revision: config.connection_revision,
                    expected_profile_revision: config.profile_revision,
                    expected_profiles_revision: profiles.revision,
                    ...(include('enabled') ? { enabled: editor.enabled } : {}),
                    ...(include('wire_protocol') ? { wire_protocol: editor.wire_protocol } : {}),
                    ...(include('model') ? { model: editor.model } : {}),
                    ...(include('base_url') ? { base_url: editor.base_url } : {}),
                    ...(include('reasoning_contract') ? { reasoning_contract: editor.reasoning_contract } : {}),
                    ...(include('anthropic_prefix_binding') ? { anthropic_prefix_binding: editor.anthropic_prefix_binding } : {}),
                    ...(include('output_limit_field') ? { output_limit_field: editor.output_limit_field } : {}),
                    ...(include('runtime_max_output_tokens') ? { runtime_max_output_tokens: editor.runtime_max_output_tokens } : {}),
                    ...(include('max_context_tokens') ? { max_context_tokens: editor.max_context_tokens } : {}),
                    ...(initialEmpty || JSON.stringify(parseEditorOptions(baseline)) !== JSON.stringify(request_options)
                        ? { request_options }
                        : {}),
                    ...(submittedKey !== undefined ? { api_key: submittedKey } : {}),
                };
                result = await updateApprovalModelProvider(payload);
            }
            if (seq !== requestSeqRef.current) return;
            if (!result.success || !result.data) throw new Error(result.message || t('pages.approvalModel.saveFailed'));
            applySnapshot(result.data);
            succeed(t(selectedProfile
                ? 'pages.gatewayProfiles.profileUpdated'
                : (result.data.active.available ? 'pages.approvalModel.savedReady' : 'pages.approvalModel.saved')));
        } catch (caught) {
            if (seq === requestSeqRef.current) {
                const detail = caught instanceof Error ? caught.message : '';
                if (selectedProfile || !detail.includes('revision conflict')) {
                    void refetchLatestWithoutOverwritingDraft(seq);
                }
                failure(caught, t('pages.approvalModel.saveFailed'));
            }
        } finally {
            if (seq === requestSeqRef.current) setBusy(false);
        }
    };

    const handleCreateProfile = async (submission: CreateProfileSubmission) => {
        if (!config || !editor || busy) return;
        let request_options: Record<string, unknown>;
        try { request_options = parseEditorOptions(editor); }
        catch { failure(null, t('pages.approvalModel.invalid')); return; }

        const seq = ++requestSeqRef.current;
        const needActive = submission.activate || submission.api_key.mode === 'copy_from_active';
        setBusy(true);
        try {
            const result = await createApprovalModelProviderProfile({
                expected_profiles_revision: profiles.revision,
                ...(needActive ? {
                    expected_configuration_revision: config.configuration_revision,
                    expected_connection_revision: config.connection_revision,
                    expected_profile_revision: config.profile_revision,
                } : {}),
                activate: submission.activate,
                name: submission.name,
                wire_protocol: editor.wire_protocol,
                model: editor.model,
                base_url: editor.base_url,
                api_key: submission.api_key,
                request_options,
                reasoning_contract: editor.reasoning_contract,
                anthropic_prefix_binding: editor.anthropic_prefix_binding,
                output_limit_field: editor.output_limit_field,
                runtime_max_output_tokens: editor.runtime_max_output_tokens,
                max_context_tokens: editor.max_context_tokens,
            });
            if (seq !== requestSeqRef.current) return;
            if (!result.success || !result.data) throw new Error(result.message || t('pages.gatewayProfiles.actionFailed'));
            const created = result.data.profiles.profiles.find(
                p => !profiles.profiles.some(old => old.id === p.id),
            );
            applySnapshot(result.data, created?.id ?? ACTIVE_GATEWAY_TARGET);
            succeed(t('pages.gatewayProfiles.created'));
        } catch (caught) {
            if (seq === requestSeqRef.current) {
                void refetchLatestWithoutOverwritingDraft(seq);
                failure(caught, t('pages.gatewayProfiles.actionFailed'));
            }
        } finally {
            if (seq === requestSeqRef.current) setBusy(false);
        }
    };

    const handleActivateProfile = async (profileId: string) => {
        if (!config || busy) return;
        const seq = ++requestSeqRef.current;
        setBusy(true);
        try {
            const result = await activateApprovalModelProviderProfile(profileId, {
                expected_profiles_revision: profiles.revision,
                expected_configuration_revision: config.configuration_revision,
                expected_connection_revision: config.connection_revision,
                expected_profile_revision: config.profile_revision,
            });
            if (seq !== requestSeqRef.current) return;
            if (!result.success || !result.data) throw new Error(result.message || t('pages.gatewayProfiles.actionFailed'));
            applySnapshot(result.data, profileId);
            succeed(t('pages.gatewayProfiles.activated'));
        } catch (caught) {
            if (seq === requestSeqRef.current) {
                void refetchLatestWithoutOverwritingDraft(seq);
                failure(caught, t('pages.gatewayProfiles.actionFailed'));
            }
        } finally {
            if (seq === requestSeqRef.current) setBusy(false);
        }
    };

    const handleDeleteProfile = async (profileId: string) => {
        if (busy) return;
        const seq = ++requestSeqRef.current;
        setBusy(true);
        try {
            const result = await deleteApprovalModelProviderProfile(profileId, {
                expected_profiles_revision: profiles.revision,
            });
            if (seq !== requestSeqRef.current) return;
            if (!result.success || !result.data) throw new Error(result.message || t('pages.gatewayProfiles.actionFailed'));
            applySnapshot(result.data, ACTIVE_GATEWAY_TARGET);
            succeed(t('pages.gatewayProfiles.deleted'));
        } catch (caught) {
            if (seq === requestSeqRef.current) {
                void refetchLatestWithoutOverwritingDraft(seq);
                failure(caught, t('pages.gatewayProfiles.actionFailed'));
            }
        } finally {
            if (seq === requestSeqRef.current) setBusy(false);
        }
    };

    const test = async () => {
        if (!editor || !canTest) return;
        const seq = ++requestSeqRef.current;
        setBusy(true);
        try {
            const params = buildProbeParams(editor, selectedProfile, profiles);
            const result = await testApprovalModelProvider(params);
            if (seq !== requestSeqRef.current) return;
            if (!result.success || !result.data) throw new Error(result.message || t('pages.approvalModel.testFailed'));
            const { observation_status, latency_ms, validated_capabilities, attempts, format_retries } = result.data;
            if (observation_status === 'stale') {
                void refetchLatestWithoutOverwritingDraft(seq);
                throw new Error(t('pages.approvalModel.testStale'));
            }
            if (observation_status === 'candidate_only') {
                succeed(t('pages.aiModel.settings.probeCandidateOnly', { latency: latency_ms }));
                return;
            }
            const fresh = await getApprovalModelProvider();
            if (seq !== requestSeqRef.current) return;
            if (!fresh.success || !fresh.data) throw new Error(t('pages.approvalModel.loadFailed'));
            applySnapshot(fresh.data);
            succeed(t('pages.approvalModel.testPassed', {
                count: validated_capabilities.length,
                latency: latency_ms,
                attempts,
                retries: format_retries,
            }));
        } catch (caught) {
            if (seq === requestSeqRef.current) failure(caught, t('pages.approvalModel.testFailed'));
        } finally {
            if (seq === requestSeqRef.current) setBusy(false);
        }
    };

    const reuse = async (params: ApprovalModelReuseParams) => {
        if (busy) return;
        const seq = ++requestSeqRef.current;
        setBusy(true);
        setReuseConfirmation(null);
        try {
            const result = await reuseAiGatewayForApproval(params);
            if (seq !== requestSeqRef.current) return;
            if (!result.success || !result.data) throw new Error(result.message || t('pages.approvalModel.reuseFailed'));
            applySnapshot(result.data, ACTIVE_GATEWAY_TARGET);
            succeed(t('pages.approvalModel.reused'));
        } catch (caught) {
            if (seq === requestSeqRef.current) {
                void refetchLatestWithoutOverwritingDraft(seq);
                failure(caught, t('pages.approvalModel.reuseFailed'));
            }
        } finally {
            if (seq === requestSeqRef.current) setBusy(false);
        }
    };

    const requestReuse = () => {
        if (!config || busy || gatewayLoading || !canReuseGateway(gateway) || !gateway) return;
        const params: ApprovalModelReuseParams = {
            expected_configuration_revision: config.configuration_revision,
            expected_connection_revision: config.connection_revision,
            expected_profile_revision: config.profile_revision,
            expected_profiles_revision: profiles.revision,
            expected_source_connection_revision: gateway.connection_revision,
            expected_source_profile_revision: gateway.profile_revision,
        };
        if (config.wire_protocol || config.model?.trim() || config.base_url?.trim() || config.api_key_set) {
            setReuseConfirmation(params);
        } else {
            void reuse(params);
        }
    };

    if (loading) return <div className="flex justify-center p-8"><Loader2 className="h-8 w-8 animate-spin" aria-label={t('common.loading')} /></div>;
    const currentApiKeySet = selectedProfile ? selectedProfile.api_key_set : (config?.api_key_set ?? false);
    return <div className="w-full mx-auto max-w-4xl space-y-6 px-6 py-6">
        <div>
            <PageTitle className="text-3xl font-bold">{t('pages.approvalModel.title')}</PageTitle>
            <p className="mt-2 text-muted-foreground">{t('pages.approvalModel.description')}</p>
            <p className="mt-2 text-sm">{t('pages.approvalModel.steps')}</p>
        </div>
        <Button type="button" variant="outline" onClick={() => void reload()} disabled={busy}>{t('pages.approvalModel.reload')}</Button>
        {config && editor && <GatewayProfileBar
            profiles={profiles.profiles}
            activeProfileId={profiles.active_profile_id}
            selectedTarget={selectedTarget}
            dirty={dirty}
            busy={busy}
            draftProtocol={editor.wire_protocol}
            draftBaseUrl={editor.base_url}
            draftApiKey={editor.api_key}
            activeEndpoint={{
                wire_protocol: config.wire_protocol,
                base_url: config.base_url,
                api_key_set: config.api_key_set,
            }}
            canCreate={
                modelProtocols.some(p => p === editor.wire_protocol)
                && !!editor.model.trim()
                && !!editor.base_url.trim()
                && editor.max_context_tokens >= 4096
            }
            onSelectTarget={handleSelectTarget}
            onCreateProfile={handleCreateProfile}
            onActivateProfile={handleActivateProfile}
            onDeleteProfile={handleDeleteProfile}
        />}
        {config && editor && <Card>
            <CardHeader>
                <CardTitle>{t('pages.aiModel.settings.gateway')}</CardTitle>
                <CardDescription>{config.available ? t('pages.approvalModel.available')
                    : t(`pages.aiAgent.approvalModelReason.${config.unavailable_reason ?? 'unknown'}`)}</CardDescription>
            </CardHeader>
            <CardContent>
                <form onSubmit={event => void save(event)} className="space-y-6">
                    <fieldset disabled={busy} className="space-y-6">
                        {!selectedProfile && <div className="flex items-center justify-between gap-4">
                            <Label htmlFor="approval-enabled">{t('pages.approvalModel.enabled')}</Label>
                            <Switch id="approval-enabled" data-setting-key="approval_gateway.enabled" checked={editor.enabled} onCheckedChange={value => change('enabled', value)} disabled={busy} />
                        </div>}
                        <div className="space-y-2">
                            <Label htmlFor="approval-protocol">{t('pages.aiModel.settings.provider')}</Label>
                            <Select value={editor.wire_protocol} onValueChange={value => {
                                change('wire_protocol', value);
                                change('reasoning_contract', 'conservative');
                                change('anthropic_prefix_binding', false);
                                change('output_limit_field', outputLimitFields(value)[0]);
                                change('request_options_text', '{}');
                            }} disabled={busy}>
                                <SelectTrigger id="approval-protocol" data-setting-key="approval_gateway.wire_protocol"><SelectValue /></SelectTrigger>
                                <SelectContent>
                                    <SelectItem value="open_ai_chat_completions">{t('pages.aiModel.settings.provider.openaiCompatible')}</SelectItem>
                                    <SelectItem value="open_ai_responses">{t("pages.aiModel.settings.provider.responses")}</SelectItem>
                                    <SelectItem value="anthropic_messages">{t('pages.aiModel.settings.provider.anthropic')}</SelectItem>
                                </SelectContent>
                            </Select>
                        </div>
                        <div className="space-y-2">
                            <Label htmlFor="approval-model">{t('pages.aiModel.settings.model')}</Label>
                            <Input id="approval-model" data-setting-key="approval_gateway.model" value={editor.model} onChange={event => change('model', event.target.value)} required />
                        </div>
                        <div className="space-y-2">
                            <Label htmlFor="approval-url">{t('pages.aiModel.settings.baseUrl')}</Label>
                            <Input id="approval-url" data-setting-key="approval_gateway.base_url" value={editor.base_url} onChange={event => change('base_url', event.target.value)} required />
                            <p className="text-sm text-muted-foreground">{t(editor.wire_protocol === 'anthropic_messages' ? 'pages.aiModel.settings.baseUrl.anthropic' : editor.wire_protocol === 'open_ai_responses' ? 'pages.aiModel.settings.baseUrl.responses' : 'pages.aiModel.settings.baseUrl.openai')}</p>
                        </div>
                        <div className="space-y-2">
                            <Label htmlFor="approval-key">{t('pages.aiModel.settings.apiKey')}</Label>
                            <Input id="approval-key" data-setting-key="approval_gateway.api_key" type="password" autoComplete="off" value={editor.api_key}
                                placeholder={t(currentApiKeySet ? 'pages.aiModel.settings.apiKeySet' : 'pages.aiModel.settings.apiKeyUnset')}
                                disabled={editor.clear_api_key || busy} onChange={event => change('api_key', event.target.value)} />
                            <p className="text-sm text-muted-foreground">{t('pages.approvalModel.keyDescription')}</p>
                        </div>
                        {currentApiKeySet && <div className="flex items-center justify-between gap-4">
                            <Label htmlFor="approval-clear-key">{t('pages.aiModel.settings.clearApiKey')}</Label>
                            <Switch id="approval-clear-key" checked={editor.clear_api_key} onCheckedChange={value => change('clear_api_key', value)} disabled={busy} />
                        </div>}
                        <div className="space-y-2">
                            <Label htmlFor="approval-options">{t('pages.aiModel.settings.requestOptions')}</Label>
                            <Textarea id="approval-options" data-setting-key="approval_gateway.request_options" data-setting-field="request_options_text" className="min-h-32 font-mono" value={editor.request_options_text} onChange={event => change('request_options_text', event.target.value)} />
                        </div>
                        <div className="space-y-2">
                            <Label htmlFor="approval-output-field">{t('pages.aiModel.settings.outputLimitField')}</Label>
                            <Select key={editor.wire_protocol} value={editor.output_limit_field} onValueChange={value => change('output_limit_field', value)} disabled={busy}>
                                <SelectTrigger id="approval-output-field" data-setting-key="approval_gateway.output_limit_field"><SelectValue /></SelectTrigger>
                                <SelectContent>
                                    {outputLimitFields(editor.wire_protocol).map(limit => <SelectItem key={limit} value={limit}>{limit}</SelectItem>)}
                                </SelectContent>
                            </Select>
                        </div>
                        <div className="grid gap-4 md:grid-cols-2">
                            <ModelThinkingSettings protocol={editor.wire_protocol} contract={editor.reasoning_contract} prefixBinding={editor.anthropic_prefix_binding}
                                value={editor.request_options_text} onContractChange={value => change('reasoning_contract', value)}
                                onPrefixBindingChange={value => change('anthropic_prefix_binding', value)} onChange={value => change('request_options_text', value)} />
                            {LIMIT_FIELDS.map(({ name, labelKey, minimum, maximum }) => <div key={name} className="space-y-2">
                                <Label htmlFor={`approval-${name}`}>{t(labelKey)}</Label>
                                <Input id={`approval-${name}`} data-setting-key={`approval_gateway.${name}`} type="number" min={minimum} max={maximum} step={1} required value={editor[name]}
                                    onChange={event => change(name, Number(event.target.value))} />
                                {name === 'max_context_tokens' && <div className="flex flex-wrap gap-1.5 pt-1">
                                    {CONTEXT_WINDOW_TOKEN_PRESETS.map(preset => (
                                        <Button
                                            key={preset.value}
                                            type="button"
                                            size="sm"
                                            variant={editor.max_context_tokens === preset.value ? 'default' : 'outline'}
                                            className="h-7 px-2 text-xs"
                                            disabled={busy}
                                            onClick={() => change('max_context_tokens', preset.value)}
                                        >
                                            {preset.label}
                                        </Button>
                                    ))}
                                </div>}
                            </div>)}
                        </div>
                        <p className="text-sm text-muted-foreground">{t('pages.aiModel.settings.runtimeBudgetHint')}</p>
                    </fieldset>
                    <p className="text-sm text-muted-foreground">{t(gatewayLoading ? 'common.loading'
                        : gatewayError ? 'pages.approvalModel.reuseLoadFailed'
                            : canReuseGateway(gateway) ? 'pages.approvalModel.reuseDescription' : 'pages.approvalModel.reuseUnavailable')}</p>
                    <p id="approval-test-description" className="text-sm text-muted-foreground">{t(dirty ? 'pages.approvalModel.testSaveRequired'
                        : !canProbeApprovalTarget(config, selectedProfile, profiles) ? 'pages.approvalModel.testNeedsConfig' : 'pages.approvalModel.testDescription')}</p>
                    <div className="flex flex-wrap gap-3">
                        <Button type="submit" disabled={busy || !dirty}>{t('common.save')}</Button>
                        <Button type="button" variant="outline" onClick={requestReuse} disabled={busy || gatewayLoading || !canReuseGateway(gateway)}>
                            {t('pages.approvalModel.reuse')}
                        </Button>
                        <Button type="button" variant="outline" disabled={!canTest} aria-describedby="approval-test-description"
                            onClick={() => void test()}>{t('pages.approvalModel.test')}</Button>
                        {busy && <Loader2 className="h-5 w-5 animate-spin" aria-label={t('common.loading')} />}
                    </div>
                </form>
            </CardContent>
        </Card>}
        <ApprovalRuntimeSettingsPanel/>
        <ApprovalTraceSettingsPanel/>
        <AlertDialog open={reuseConfirmation !== null} onOpenChange={open => { if (!open) setReuseConfirmation(null); }}>
            <AlertDialogContent>
                <AlertDialogHeader>
                    <AlertDialogTitle>{t('pages.approvalModel.reuseConfirmTitle')}</AlertDialogTitle>
                    <AlertDialogDescription>{t('pages.approvalModel.reuseConfirmDescription')}</AlertDialogDescription>
                </AlertDialogHeader>
                <AlertDialogFooter>
                    <AlertDialogCancel>{t('common.cancel')}</AlertDialogCancel>
                    <AlertDialogAction disabled={busy} onClick={() => { if (reuseConfirmation) void reuse(reuseConfirmation); }}>
                        {t('pages.approvalModel.reuseConfirm')}
                    </AlertDialogAction>
                </AlertDialogFooter>
            </AlertDialogContent>
        </AlertDialog>
    </div>;
}
