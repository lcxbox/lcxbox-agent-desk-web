import { changedFields, markSaved } from './settings-payload';
import { useSettingsDraft } from '@/features/flags/settings-drafts';
import {
    CONTEXT_WINDOW_TOKEN_PRESETS, isProfilePresetSelectable, loadingProfileChanged, MAX_MODEL_CONTEXT_TOKENS,
    MIN_MODEL_CONTEXT_TOKENS, modelProtocols as PROVIDERS, outputLimitFields,
    presetContract, presetProfile, presetProtocol, PROFILE_PRESETS, responsePreview, supportsNativeToolLoading,
} from '@/lib/model-protocol-options';
import {
    ACTIVE_GATEWAY_TARGET, type CreateProfileSubmission, endpointMatches, GatewayProfileBar,
} from '@/components/gateway-profile-bar';
import { ModelThinkingSettings, NativeToolLoadingSetting } from '@/components/model-thinking-settings';
import { PromptCacheSettings } from '@/components/prompt-cache-settings';
import { Textarea } from '@/components/ui/textarea';
import { useEffect, useRef, useState } from "react"
import { useForm, useWatch } from "react-hook-form"
import { zodResolver } from "@hookform/resolvers/zod"
import * as z from "zod"
import type { TFunction } from "i18next"
import { useTranslation } from "react-i18next"
import { useQueryClient } from "@tanstack/react-query"
import { Loader2, Save, PlugZap } from "lucide-react"

import { getModelProvider } from "@/services/clients"
import { getModelProviderQueryKey, useGetModelProvider } from "@/services/hooks/modelProviderController/useGetModelProvider"
import { useUpdateModelProvider } from "@/services/hooks/modelProviderController/useUpdateModelProvider"
import { useCreateModelProviderProfile } from "@/services/hooks/modelProviderController/useCreateModelProviderProfile"
import { useUpdateModelProviderProfile } from "@/services/hooks/modelProviderController/useUpdateModelProviderProfile"
import { useDeleteModelProviderProfile } from "@/services/hooks/modelProviderController/useDeleteModelProviderProfile"
import { useActivateModelProviderProfile } from "@/services/hooks/modelProviderController/useActivateModelProviderProfile"
import { useTestModelProvider } from "@/services/hooks/modelProviderController/useTestModelProvider"
import type {
    ModelGatewaySnapshotPublic, ModelProviderProfilesPublic, ModelProviderPublic, ModelProviderUpdate,
    ProviderTestParams, ResponseFormatMode, SavedMainGatewayProfilePublic,
} from "@/services/types"

import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Form, FormControl, FormDescription, FormField, FormItem, FormLabel, FormMessage } from "@/components/ui/form"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { useToast } from "@/hooks/use-toast"
import { RestResponseError } from "@/lib/kubb-client"
import { DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS } from '@/lib/output-token-settings';

import { PageTitle } from '@/features/layout/shell-header';
const RESPONSE_FORMATS = ["none", "json_object", "json_schema"] as const

// The execution modes the confirm-execute flow supports. `session_approved` /
// `automated` are frozen in the protocol but not selectable yet (the backend
// rejects them), so they are intentionally omitted here.
const MAX_STEPS_MIN = 1
const MAX_STEPS_MAX = 1000
const MAX_STEPS_DEFAULT = 200
const SAME_TOOL_LIMIT_MIN = 1
const SAME_TOOL_LIMIT_MAX = 500
const SAME_TOOL_LIMIT_DEFAULT = 100
const EXEC_APPROVAL_TIMEOUT_MIN_SECS = 30
const EXEC_APPROVAL_TIMEOUT_MAX_SECS = 1800
const EXEC_APPROVAL_TIMEOUT_DEFAULT_SECS = 120
const APPLICATION_SCOPE_USES_MIN = 1
const APPLICATION_SCOPE_USES_MAX = 16
const APPLICATION_SCOPE_USES_DEFAULT = 8

const providerSchema = z.object({
    wire_protocol: z.string().refine(value => PROVIDERS.includes(value as (typeof PROVIDERS)[number])),
    model: z.string(),
    base_url: z.string(),
    api_key: z.string(),
    clear_api_key: z.boolean(),
    supports_image_input: z.boolean(),
    reasoning_contract: z.string(),
    anthropic_prefix_binding: z.boolean(),
    native_tool_loading: z.boolean(),
    max_context_tokens: z.number().int().min(MIN_MODEL_CONTEXT_TOKENS).max(MAX_MODEL_CONTEXT_TOKENS),
    // The preset is an editor convenience, not part of the persisted profile.
    // Radix Select can briefly unregister it during hydration, so preserve the
    // hydrated custom-profile semantics instead of blocking an otherwise valid save.
    profile_preset: z.enum(PROFILE_PRESETS).catch("custom"),
    request_options_text: z.string().refine(value => {
        try {
            const parsed: unknown = JSON.parse(value)
            return parsed !== null && typeof parsed === "object" && !Array.isArray(parsed)
        } catch { return false }
    }),
    output_limit_field: z.string(),
    runtime_max_output_tokens: z.number().int().positive(),
    response_format: z.enum(RESPONSE_FORMATS),
    exec_enabled: z.boolean(),
    max_steps_per_turn: z
        .number()
        .int()
        .min(MAX_STEPS_MIN)
        .max(MAX_STEPS_MAX),
    max_same_tool_calls_per_turn: z
        .number()
        .int()
        .min(SAME_TOOL_LIMIT_MIN)
        .max(SAME_TOOL_LIMIT_MAX),
    exec_approval_timeout_secs: z
        .number()
        .int()
        .min(EXEC_APPROVAL_TIMEOUT_MIN_SECS)
        .max(EXEC_APPROVAL_TIMEOUT_MAX_SECS),
    application_scope_default_uses: z
        .number()
        .int()
        .min(APPLICATION_SCOPE_USES_MIN)
        .max(APPLICATION_SCOPE_USES_MAX),
})

type ProviderFormValues = z.infer<typeof providerSchema>

function pendingApiKey(values: ProviderFormValues): string | undefined {
    if (values.clear_api_key) return ""
    return values.api_key.trim() === "" ? undefined : values.api_key
}

function errorMessage(error: unknown, fallback: string): string {
    return error instanceof Error && error.message ? error.message : fallback
}

function modelProviderErrorMessage(error: unknown, t: TFunction, fallback: string): string {
    if (!(error instanceof RestResponseError)) return errorMessage(error, fallback)

    const message = error.message.replace(/^Custom desk error\(-?\d+\):\s*/, "")
    if (message === "provider configuration revision conflict" || message === "provider profiles revision conflict") {
        return t("pages.aiModel.settings.updateRevisionConflictMessage")
    }
    const gatewayFailure = message.match(
        /^Test failed: model gateway returned status ([^:]+)(?::\s*([\s\S]*))?$/,
    )
    if (gatewayFailure) {
        const [, status, detail] = gatewayFailure
        return detail
            ? t("pages.aiModel.settings.testGatewayFailed", { status, detail })
            : t("pages.aiModel.settings.testGatewayFailedNoDetail", { status })
    }

    const testFailure = message.match(/^Test failed:\s*([\s\S]+)$/)
    if (testFailure) {
        return t("pages.aiModel.settings.testFailedWithReason", { reason: testFailure[1] })
    }
    return message || fallback
}

function formValuesFromActive(active?: ModelProviderPublic): ProviderFormValues {
    return {
        wire_protocol: active?.wire_protocol ?? (active ? "" : "open_ai_chat_completions"),
        model: active?.model ?? "",
        base_url: active?.base_url ?? "",
        api_key: "",
        clear_api_key: false,
        supports_image_input: active?.supports_image_input ?? false,
        max_context_tokens: active?.max_context_tokens ?? 0,
        reasoning_contract: active?.reasoning_contract ?? "conservative",
        anthropic_prefix_binding: active?.anthropic_prefix_binding ?? false,
        native_tool_loading: active?.native_tool_loading ?? false,
        profile_preset: "custom",
        request_options_text: JSON.stringify(active?.request_options ?? {}, null, 2),
        output_limit_field: active?.output_limit_field ?? "max_tokens",
        runtime_max_output_tokens: active?.runtime_max_output_tokens ?? DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS,
        response_format: active && RESPONSE_FORMATS.includes(active.response_format as (typeof RESPONSE_FORMATS)[number])
            ? active.response_format as (typeof RESPONSE_FORMATS)[number] : "json_object",
        exec_enabled: active?.exec_enabled ?? true,
        max_steps_per_turn: active?.max_steps_per_turn ?? MAX_STEPS_DEFAULT,
        max_same_tool_calls_per_turn:
            active?.max_same_tool_calls_per_turn ?? SAME_TOOL_LIMIT_DEFAULT,
        exec_approval_timeout_secs:
            active?.exec_approval_timeout_secs ?? EXEC_APPROVAL_TIMEOUT_DEFAULT_SECS,
        application_scope_default_uses:
            active?.application_scope_default_uses ?? APPLICATION_SCOPE_USES_DEFAULT,
    }
}

function formValuesFromProfile(profile: SavedMainGatewayProfilePublic, active?: ModelProviderPublic): ProviderFormValues {
    return {
        ...formValuesFromActive(active),
        wire_protocol: profile.wire_protocol,
        model: profile.model,
        base_url: profile.base_url,
        api_key: "",
        clear_api_key: false,
        supports_image_input: profile.supports_image_input,
        max_context_tokens: profile.max_context_tokens,
        reasoning_contract: profile.reasoning_contract,
        anthropic_prefix_binding: profile.anthropic_prefix_binding,
        request_options_text: JSON.stringify(profile.request_options ?? {}, null, 2),
        output_limit_field: profile.output_limit_field,
        runtime_max_output_tokens: profile.runtime_max_output_tokens,
        response_format: RESPONSE_FORMATS.includes(profile.response_format as (typeof RESPONSE_FORMATS)[number])
            ? profile.response_format as (typeof RESPONSE_FORMATS)[number] : "json_object",
    }
}

function buildActiveDiffPayload(
    baseline: ProviderFormValues,
    values: ProviderFormValues,
    hydrated: ModelProviderPublic,
    profiles: ModelProviderProfilesPublic,
): ModelProviderUpdate {
    const api_key = pendingApiKey(values)
    const initialEmpty = !hydrated.wire_protocol || !hydrated.model || !hydrated.base_url || hydrated.max_context_tokens == null
    const diff = changedFields(baseline, values)
    const payload: ModelProviderUpdate = {
        expected_connection_revision: hydrated.connection_revision,
        expected_profile_revision: hydrated.profile_revision,
        expected_configuration_revision: hydrated.configuration_revision,
        expected_profiles_revision: profiles.revision,
    }
    const include = <K extends keyof ProviderFormValues>(field: K) => initialEmpty || field in diff

    if (include("wire_protocol")) payload.wire_protocol = values.wire_protocol
    if (include("model")) payload.model = values.model
    if (include("base_url")) payload.base_url = values.base_url
    if (include("supports_image_input")) payload.supports_image_input = values.supports_image_input
    if (include("max_context_tokens")) payload.max_context_tokens = values.max_context_tokens
    if (include("reasoning_contract")) payload.reasoning_contract = values.reasoning_contract
    if (include("anthropic_prefix_binding")) payload.anthropic_prefix_binding = values.anthropic_prefix_binding
    if (include("output_limit_field")) payload.output_limit_field = values.output_limit_field
    if (include("runtime_max_output_tokens")) payload.runtime_max_output_tokens = values.runtime_max_output_tokens
    if (include("response_format")) payload.response_format = values.response_format
    if (include("exec_enabled")) payload.exec_enabled = values.exec_enabled
    if (include("max_steps_per_turn")) payload.max_steps_per_turn = values.max_steps_per_turn
    if (include("max_same_tool_calls_per_turn")) payload.max_same_tool_calls_per_turn = values.max_same_tool_calls_per_turn
    if (include("exec_approval_timeout_secs")) payload.exec_approval_timeout_secs = values.exec_approval_timeout_secs
    if (include("application_scope_default_uses")) payload.application_scope_default_uses = values.application_scope_default_uses

    const parsedBaselineOptions = (() => { try { return JSON.parse(baseline.request_options_text) } catch { return {} } })()
    const parsedNextOptions = JSON.parse(values.request_options_text)
    if (initialEmpty || JSON.stringify(parsedBaselineOptions) !== JSON.stringify(parsedNextOptions)) {
        payload.request_options = parsedNextOptions
    }
    if (api_key !== undefined) payload.api_key = api_key
    if (!loadingProfileChanged(baseline, values) && values.native_tool_loading !== (hydrated.native_tool_loading ?? false)) {
        payload.native_tool_loading = values.native_tool_loading
        payload.expected_native_tool_loading = hydrated.native_tool_loading
    }
    return payload
}

export function AiModelSettings() {
    const { data: providerResponse, isLoading, refetch } = useGetModelProvider()
    if (isLoading) {
        return (
            <div className="flex h-full items-center justify-center">
                <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
            </div>
        )
    }

    return <ProviderEditor initial={providerResponse?.data ?? undefined} refetchProvider={refetch} />
}

function ProviderEditor({
    initial,
    refetchProvider,
}: {
    initial?: ModelGatewaySnapshotPublic
    refetchProvider?: () => Promise<{ data?: { success?: boolean; data?: ModelGatewaySnapshotPublic | null } }>
}) {
    const { t } = useTranslation()
    const { toast } = useToast()
    const queryClient = useQueryClient()
    const requestSeqRef = useRef(0)
    const [snapshot, setSnapshot] = useState<ModelGatewaySnapshotPublic | undefined>(initial)
    const hydrated = snapshot?.active
    const profiles = snapshot?.profiles ?? { revision: "1", active_profile_id: null, profiles: [] }
    const [selectedTarget, setSelectedTarget] = useState<string>(
        initial?.profiles?.active_profile_id ?? ACTIVE_GATEWAY_TARGET,
    )
    const selectedProfile = profiles.profiles.find(p => p.id === selectedTarget) ?? null
    const observationVisible = selectedTarget === ACTIVE_GATEWAY_TARGET
        || selectedTarget === profiles.active_profile_id
    const observation = observationVisible
        ? (initial?.active?.connection_revision === hydrated?.connection_revision
            && initial?.active?.profile_revision === hydrated?.profile_revision
            ? (initial?.active?.probe_observation ?? hydrated?.probe_observation)
            : hydrated?.probe_observation)
        : undefined
    const { mutateAsync: updateProvider, isPending: isProviderUpdating } = useUpdateModelProvider()
    const { mutateAsync: createProfile, isPending: isProfileCreating } = useCreateModelProviderProfile()
    const { mutateAsync: updateProfile, isPending: isProfileUpdating } = useUpdateModelProviderProfile()
    const { mutateAsync: deleteProfile, isPending: isProfileDeleting } = useDeleteModelProviderProfile()
    const { mutateAsync: activateProfile, isPending: isProfileActivating } = useActivateModelProviderProfile()
    const { mutateAsync: testProvider, isPending: isTesting } = useTestModelProvider()
    const isBusy = isProviderUpdating || isProfileCreating || isProfileUpdating || isProfileDeleting || isProfileActivating

    const apiKeySet = selectedProfile ? selectedProfile.api_key_set : (hydrated?.api_key_set ?? false)

    const initialDefaults = selectedProfile
        ? formValuesFromProfile(selectedProfile, hydrated)
        : formValuesFromActive(hydrated)

    const form = useForm<ProviderFormValues>({
        resolver: zodResolver(providerSchema),
        defaultValues: initialDefaults,
    })

    useEffect(() => {
        if (!initial) return
        setSnapshot(prev => prev ?? initial)
    }, [initial])

    const draft = useWatch({ control: form.control }) as ProviderFormValues
    useSettingsDraft(form.formState.isDirty)

    const applySnapshot = (
        next: ModelGatewaySnapshotPublic,
        targetOverride?: string,
        submittedValues?: ProviderFormValues,
    ) => {
        setSnapshot(next)
        const nextTarget = targetOverride ?? selectedTarget
        const profile = next.profiles.profiles.find(p => p.id === nextTarget)
        const resolvedTarget = nextTarget !== ACTIVE_GATEWAY_TARGET && !profile
            ? ACTIVE_GATEWAY_TARGET
            : nextTarget
        if (resolvedTarget !== selectedTarget) setSelectedTarget(resolvedTarget)
        const normalized = profile
            ? formValuesFromProfile(profile, next.active)
            : formValuesFromActive(next.active)
        if (submittedValues) {
            markSaved(form, normalized, submittedValues)
        } else {
            form.reset(normalized)
        }
    }

    const refetchLatestSnapshot = async (seq: number) => {
        try {
            const fresh = refetchProvider ? (await refetchProvider())?.data : await getModelProvider()
            if (seq !== requestSeqRef.current) return
            if (fresh?.success && fresh.data) {
                await queryClient.cancelQueries({ queryKey: getModelProviderQueryKey() })
                queryClient.setQueryData(getModelProviderQueryKey(), fresh)
                setSnapshot(fresh.data)
            }
        } catch {
            // Keep existing draft when refetch fails.
        }
    }

    const handleSelectTarget = (nextTarget: string) => {
        setSelectedTarget(nextTarget)
        const profile = profiles.profiles.find(p => p.id === nextTarget)
        const normalized = profile
            ? formValuesFromProfile(profile, hydrated)
            : formValuesFromActive(hydrated)
        form.reset(normalized)
    }

    const onSubmit = async (values: ProviderFormValues) => {
        if (values.max_steps_per_turn < values.max_same_tool_calls_per_turn) {
            form.setError("max_steps_per_turn", {
                type: "validate",
                message: t("pages.aiModel.settings.maxStepsPerTurn.notBelowSameTool"),
            })
            return
        }
        const seq = ++requestSeqRef.current
        const api_key = pendingApiKey(values)

        try {
            let response: { success?: boolean; data?: ModelGatewaySnapshotPublic | null; message?: string | null }
            if (selectedProfile) {
                const isActive = profiles.active_profile_id === selectedProfile.id
                response = await updateProfile({
                    id: selectedProfile.id,
                    data: {
                        expected_profiles_revision: profiles.revision,
                        ...(isActive && hydrated ? {
                            expected_connection_revision: hydrated.connection_revision,
                            expected_profile_revision: hydrated.profile_revision,
                            expected_configuration_revision: hydrated.configuration_revision,
                        } : {}),
                        name: selectedProfile.name,
                        wire_protocol: values.wire_protocol,
                        model: values.model,
                        supports_image_input: values.supports_image_input,
                        base_url: values.base_url,
                        ...(api_key !== undefined ? { api_key } : {}),
                        request_options: JSON.parse(values.request_options_text),
                        reasoning_contract: values.reasoning_contract,
                        anthropic_prefix_binding: values.anthropic_prefix_binding,
                        output_limit_field: values.output_limit_field,
                        runtime_max_output_tokens: values.runtime_max_output_tokens,
                        max_context_tokens: values.max_context_tokens,
                        response_format: values.response_format as ResponseFormatMode,
                    },
                })
            } else {
                const baseline = (form.formState.defaultValues as ProviderFormValues | undefined) ?? initialDefaults
                const payload = hydrated
                    ? buildActiveDiffPayload(baseline, values, hydrated, profiles)
                    : {
                        wire_protocol: values.wire_protocol,
                        model: values.model,
                        base_url: values.base_url,
                        max_context_tokens: values.max_context_tokens,
                        request_options: JSON.parse(values.request_options_text),
                        reasoning_contract: values.reasoning_contract,
                        anthropic_prefix_binding: values.anthropic_prefix_binding,
                        output_limit_field: values.output_limit_field,
                        runtime_max_output_tokens: values.runtime_max_output_tokens,
                        response_format: values.response_format as ResponseFormatMode,
                        exec_enabled: values.exec_enabled,
                        max_steps_per_turn: values.max_steps_per_turn,
                        max_same_tool_calls_per_turn: values.max_same_tool_calls_per_turn,
                        exec_approval_timeout_secs: values.exec_approval_timeout_secs,
                        application_scope_default_uses: values.application_scope_default_uses,
                        supports_image_input: values.supports_image_input,
                        api_key,
                    }
                response = await updateProvider({ data: payload })
            }
            if (!response.success || !response.data) {
                throw new Error(response.message || t("pages.aiModel.settings.updateFailedMessage"))
            }
            if (seq !== requestSeqRef.current) return
            await queryClient.cancelQueries({ queryKey: getModelProviderQueryKey() })
            queryClient.setQueryData(getModelProviderQueryKey(), response)
            setSnapshot(response.data)
            const nextProfile = selectedProfile
                ? response.data.profiles.profiles.find(p => p.id === selectedProfile.id)
                : undefined
            const nextTarget = selectedProfile && !nextProfile
                ? ACTIVE_GATEWAY_TARGET
                : selectedTarget
            if (nextTarget !== selectedTarget) setSelectedTarget(nextTarget)
            const normalized = nextProfile
                ? formValuesFromProfile(nextProfile, response.data.active)
                : formValuesFromActive(response.data.active)
            markSaved(form, normalized, values)
            toast({
                title: t("pages.system.settings.success"),
                description: t(selectedProfile ? "pages.gatewayProfiles.profileUpdated" : "pages.aiModel.settings.updateSucceedMessage"),
            })
        } catch (error) {
            if (seq === requestSeqRef.current) {
                void refetchLatestSnapshot(seq)
            }
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: modelProviderErrorMessage(error, t, t("pages.aiModel.settings.updateFailedMessage")),
            })
        }
    }

    const handleCreateProfile = async (submission: CreateProfileSubmission) => {
        if (!hydrated) return
        if (!(await form.trigger())) return
        const values = form.getValues()
        const seq = ++requestSeqRef.current
        const needActive = submission.activate || submission.api_key.mode === "copy_from_active"
        try {
            const response = await createProfile({
                data: {
                    expected_profiles_revision: profiles.revision,
                    ...(needActive ? {
                        expected_connection_revision: hydrated.connection_revision,
                        expected_profile_revision: hydrated.profile_revision,
                        expected_configuration_revision: hydrated.configuration_revision,
                    } : {}),
                    activate: submission.activate,
                    name: submission.name,
                    wire_protocol: values.wire_protocol,
                    model: values.model,
                    supports_image_input: values.supports_image_input,
                    base_url: values.base_url,
                    api_key: submission.api_key,
                    request_options: JSON.parse(values.request_options_text),
                    reasoning_contract: values.reasoning_contract,
                    anthropic_prefix_binding: values.anthropic_prefix_binding,
                    output_limit_field: values.output_limit_field,
                    runtime_max_output_tokens: values.runtime_max_output_tokens,
                    max_context_tokens: values.max_context_tokens,
                    response_format: values.response_format as ResponseFormatMode,
                },
            })
            if (!response.success || !response.data) {
                throw new Error(response.message || t("pages.gatewayProfiles.actionFailed"))
            }
            if (seq !== requestSeqRef.current) return
            await queryClient.cancelQueries({ queryKey: getModelProviderQueryKey() })
            queryClient.setQueryData(getModelProviderQueryKey(), response)
            const created = response.data.profiles.profiles.find(
                p => !profiles.profiles.some(old => old.id === p.id),
            )
            applySnapshot(response.data, created?.id ?? ACTIVE_GATEWAY_TARGET, values)
            toast({ title: t("pages.system.settings.success"), description: t("pages.gatewayProfiles.created") })
        } catch (error) {
            if (seq === requestSeqRef.current) void refetchLatestSnapshot(seq)
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: modelProviderErrorMessage(error, t, t("pages.gatewayProfiles.actionFailed")),
            })
        }
    }

    const handleActivateProfile = async (profileId: string) => {
        if (!hydrated) return
        const seq = ++requestSeqRef.current
        try {
            const response = await activateProfile({
                id: profileId,
                data: {
                    expected_profiles_revision: profiles.revision,
                    expected_connection_revision: hydrated.connection_revision,
                    expected_profile_revision: hydrated.profile_revision,
                    expected_configuration_revision: hydrated.configuration_revision,
                },
            })
            if (!response.success || !response.data) {
                throw new Error(response.message || t("pages.gatewayProfiles.actionFailed"))
            }
            if (seq !== requestSeqRef.current) return
            await queryClient.cancelQueries({ queryKey: getModelProviderQueryKey() })
            queryClient.setQueryData(getModelProviderQueryKey(), response)
            applySnapshot(response.data, profileId)
            toast({ title: t("pages.system.settings.success"), description: t("pages.gatewayProfiles.activated") })
        } catch (error) {
            if (seq === requestSeqRef.current) void refetchLatestSnapshot(seq)
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: modelProviderErrorMessage(error, t, t("pages.gatewayProfiles.actionFailed")),
            })
        }
    }

    const handleDeleteProfile = async (profileId: string) => {
        const seq = ++requestSeqRef.current
        try {
            const response = await deleteProfile({
                id: profileId,
                params: { expected_profiles_revision: profiles.revision },
            })
            if (!response.success || !response.data) {
                throw new Error(response.message || t("pages.gatewayProfiles.actionFailed"))
            }
            if (seq !== requestSeqRef.current) return
            await queryClient.cancelQueries({ queryKey: getModelProviderQueryKey() })
            queryClient.setQueryData(getModelProviderQueryKey(), response)
            applySnapshot(response.data, ACTIVE_GATEWAY_TARGET)
            toast({ title: t("pages.system.settings.success"), description: t("pages.gatewayProfiles.deleted") })
        } catch (error) {
            if (seq === requestSeqRef.current) void refetchLatestSnapshot(seq)
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: modelProviderErrorMessage(error, t, t("pages.gatewayProfiles.actionFailed")),
            })
        }
    }

    const onTestConnection = async () => {
        const seq = ++requestSeqRef.current
        try {
            if (!(await form.trigger())) return
            const values = form.getValues()
            if (values.clear_api_key) return
            const typedKey = values.api_key.trim() === "" ? undefined : values.api_key
            const targetProfile = selectedProfile ?? (
                profiles.active_profile_id
                    ? profiles.profiles.find(p => p.id === profiles.active_profile_id) ?? null
                    : null
            )
            const canUseSavedProfile = !!targetProfile
                && targetProfile.api_key_set
                && !typedKey
                && endpointMatches(targetProfile.wire_protocol, targetProfile.base_url, values.wire_protocol, values.base_url)

            const payload: ProviderTestParams = canUseSavedProfile
                ? {
                    target: "saved_profile",
                    profile_id: targetProfile.id,
                    expected_profiles_revision: profiles.revision,
                    model: values.model,
                    supports_image_input: values.supports_image_input,
                    request_options: JSON.parse(values.request_options_text),
                    reasoning_contract: values.reasoning_contract,
                    anthropic_prefix_binding: values.anthropic_prefix_binding,
                    output_limit_field: values.output_limit_field,
                    runtime_max_output_tokens: values.runtime_max_output_tokens,
                    max_context_tokens: values.max_context_tokens,
                    response_format: values.response_format as ResponseFormatMode,
                }
                : {
                    target: "draft",
                    wire_protocol: values.wire_protocol,
                    model: values.model,
                    supports_image_input: values.supports_image_input,
                    base_url: values.base_url,
                    request_options: JSON.parse(values.request_options_text),
                    reasoning_contract: values.reasoning_contract,
                    anthropic_prefix_binding: values.anthropic_prefix_binding,
                    output_limit_field: values.output_limit_field,
                    runtime_max_output_tokens: values.runtime_max_output_tokens,
                    max_context_tokens: values.max_context_tokens,
                    response_format: values.response_format as ResponseFormatMode,
                    ...(typedKey ? { api_key: typedKey } : {}),
                }
            const res = await testProvider({ data: payload })
            if (seq !== requestSeqRef.current) return
            if (res?.success === false) {
                toast({
                    variant: "destructive",
                    title: t("pages.aiModel.settings.testFailed"),
                    description: res.message ?? t("pages.aiModel.settings.testFailed"),
                })
                return
            }
            const latency = res?.data?.latency_ms
            const status = res?.data?.observation_status
            const validatedCapabilities = res?.data?.validated_capabilities ?? []
            if (status === "stale") {
                void refetchLatestSnapshot(seq)
                toast({
                    variant: "destructive",
                    title: t("pages.aiModel.settings.testSucceed"),
                    description: t("pages.aiModel.settings.probeStale", { latency }),
                })
                return
            }
            if (status === "candidate_only") {
                toast({
                    title: validatedCapabilities.includes("image_input")
                        ? t("pages.aiModel.settings.testImageSucceed")
                        : t("pages.aiModel.settings.testSucceed"),
                    description: t("pages.aiModel.settings.probeCandidateOnly", { latency }),
                })
                return
            }
            void refetchLatestSnapshot(seq)
            toast({
                title: validatedCapabilities.includes("image_input")
                    ? t("pages.aiModel.settings.testImageSucceed")
                    : t("pages.aiModel.settings.testSucceed"),
                description: t("pages.aiModel.settings.testLatency", { latency }),
            })
        } catch (error) {
            if (seq !== requestSeqRef.current) return
            toast({
                variant: "destructive",
                title: t("pages.aiModel.settings.testFailed"),
                description: modelProviderErrorMessage(
                    error,
                    t,
                    t("pages.aiModel.settings.testFailed"),
                ),
            })
        }
    }

    return (
        <div className="w-full mx-auto max-w-4xl space-y-6 px-6 py-6">
            <div>
                <PageTitle className="text-3xl font-bold tracking-tight">{t("pages.aiModel.settings.title")}</PageTitle>
                <p className="text-muted-foreground">
                    {t("pages.aiModel.settings.description")}
                </p>
                <p className="mt-2 text-sm text-amber-600 dark:text-amber-500">
                    {t("pages.aiModel.settings.tlsHint")}
                </p>
                {hydrated && (
                    <p className="mt-2 text-xs text-muted-foreground">
                        {t("pages.aiModel.settings.revisions", {
                            connection: hydrated.connection_revision,
                            profile: hydrated.profile_revision,
                        })}
                        {" · "}
                        {observation
                            ? t(observation.current
                                ? "pages.aiModel.settings.observationCurrent"
                                : "pages.aiModel.settings.observationStale", { time: observation.tested_at })
                            : t("pages.aiModel.settings.observationMissing")}
                    </p>
                )}
            </div>

            <GatewayProfileBar
                profiles={profiles.profiles}
                activeProfileId={profiles.active_profile_id}
                selectedTarget={selectedTarget}
                dirty={form.formState.isDirty}
                busy={isBusy || isTesting}
                draftProtocol={draft.wire_protocol}
                draftBaseUrl={draft.base_url}
                draftApiKey={draft.api_key}
                activeEndpoint={{
                    wire_protocol: hydrated?.wire_protocol,
                    base_url: hydrated?.base_url,
                    api_key_set: hydrated?.api_key_set ?? false,
                }}
                canCreate={
                    PROVIDERS.includes(draft.wire_protocol as (typeof PROVIDERS)[number])
                    && !!draft.model.trim()
                    && !!draft.base_url.trim()
                    && draft.max_context_tokens >= MIN_MODEL_CONTEXT_TOKENS
                }
                onSelectTarget={handleSelectTarget}
                onCreateProfile={handleCreateProfile}
                onActivateProfile={handleActivateProfile}
                onDeleteProfile={handleDeleteProfile}
            />

            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.aiModel.settings.gateway")}</CardTitle>
                    <CardDescription>
                        {t("pages.aiModel.settings.gateway.description")}
                    </CardDescription>
                </CardHeader>
                <CardContent>
                    <Form {...form}>
                        <form onSubmit={form.handleSubmit(onSubmit)} className="space-y-6">
                            <div className="grid gap-6 md:grid-cols-2">
                                <FormField
                                    control={form.control}
                                    name="wire_protocol"
                                    render={({ field }) => (
                                        <FormItem>
                                            <FormLabel>{t("pages.aiModel.settings.provider")}</FormLabel>
                                            <Select
                                                key={field.value || "provider-empty"}
                                                onValueChange={value => {
                                                    field.onChange(value)
                                                    form.setValue('reasoning_contract', 'conservative', { shouldDirty: true })
                                                    form.setValue('anthropic_prefix_binding', false, { shouldDirty: true })
                                                    form.setValue('output_limit_field', outputLimitFields(value)[0], { shouldDirty: true })
                                                    form.setValue('request_options_text', '{}', { shouldDirty: true })
                                                    form.setValue('profile_preset', 'custom')
                                                }}
                                                value={field.value}
                                            >
                                                <FormControl>
                                                    <SelectTrigger>
                                                        <SelectValue />
                                                    </SelectTrigger>
                                                </FormControl>
                                                <SelectContent>
                                                    <SelectItem value="open_ai_chat_completions">{t("pages.aiModel.settings.provider.openaiCompatible")}</SelectItem>
                                                    <SelectItem value="open_ai_responses">{t("pages.aiModel.settings.provider.responses")}</SelectItem>
                                                    <SelectItem value="anthropic_messages">{t("pages.aiModel.settings.provider.anthropic")}</SelectItem>
                                                    {!PROVIDERS.includes(field.value as (typeof PROVIDERS)[number]) && field.value && (
                                                        <SelectItem value={field.value} disabled>
                                                            {t("pages.aiModel.settings.provider.unsupported", { protocol: field.value })}
                                                        </SelectItem>
                                                    )}
                                                </SelectContent>
                                            </Select>
                                            <FormDescription>
                                                {t("pages.aiModel.settings.provider.description")}
                                            </FormDescription>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="model"
                                    render={({ field }) => (
                                        <FormItem>
                                            <FormLabel>{t("pages.aiModel.settings.model")}</FormLabel>
                                            <FormControl>
                                                <Input placeholder="gpt-4o-mini" {...field} />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                            </div>

                            <FormField
                                control={form.control}
                                name="base_url"
                                render={({ field }) => {
                                    const isAnthropic = draft.wire_protocol === "anthropic_messages"
                                    return (
                                        <FormItem>
                                            <FormLabel>{t("pages.aiModel.settings.baseUrl")}</FormLabel>
                                            <FormControl>
                                                <Input
                                                    placeholder={isAnthropic ? "https://api.anthropic.com" : "https://api.openai.com/v1"}
                                                    {...field}
                                                />
                                            </FormControl>
                                            <FormDescription>
                                                {isAnthropic
                                                    ? t("pages.aiModel.settings.baseUrl.anthropic")
                                                    : draft.wire_protocol === "open_ai_responses"
                                                        ? t("pages.aiModel.settings.baseUrl.responses")
                                                        : t("pages.aiModel.settings.baseUrl.openai")}
                                            </FormDescription>
                                            <FormMessage />
                                        </FormItem>
                                    )
                                }}
                            />

                            <FormField
                                control={form.control}
                                name="api_key"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>{t("pages.aiModel.settings.apiKey")}</FormLabel>
                                        <FormControl>
                                            <Input
                                                type="password"
                                                autoComplete="off"
                                                placeholder={
                                                    apiKeySet
                                                        ? t("pages.aiModel.settings.apiKeySet")
                                                        : t("pages.aiModel.settings.apiKeyUnset")
                                                }
                                                disabled={draft.clear_api_key}
                                                {...field}
                                            />
                                        </FormControl>
                                        <FormDescription>
                                            {t("pages.aiModel.settings.apiKey.description")}
                                        </FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />

                            {apiKeySet && (
                                <FormField
                                    control={form.control}
                                    name="clear_api_key"
                                    render={({ field }) => (
                                        <FormItem className="flex flex-row items-center justify-between rounded-lg border p-3 shadow-sm">
                                            <div className="space-y-0.5">
                                                <FormLabel>{t("pages.aiModel.settings.clearApiKey")}</FormLabel>
                                                <FormDescription>
                                                    {t("pages.aiModel.settings.clearApiKey.description")}
                                                </FormDescription>
                                            </div>
                                            <FormControl>
                                                <Switch checked={field.value} onCheckedChange={field.onChange} />
                                            </FormControl>
                                        </FormItem>
                                    )}
                                />
                            )}

                            <FormField
                                control={form.control}
                                name="supports_image_input"
                                render={({ field }) => (
                                    <FormItem className="flex flex-row items-center justify-between rounded-lg border p-3 shadow-sm">
                                        <div className="space-y-0.5">
                                            <FormLabel>
                                                {t("pages.aiModel.settings.supportsImageInput")}
                                            </FormLabel>
                                            <FormDescription>
                                                {t("pages.aiModel.settings.supportsImageInput.description")}
                                            </FormDescription>
                                        </div>
                                        <FormControl>
                                            <Switch
                                                checked={field.value}
                                                onCheckedChange={field.onChange}
                                            />
                                        </FormControl>
                                    </FormItem>
                                )}
                            />

                            <div className="grid gap-6 md:grid-cols-2">
                                <FormField
                                    control={form.control}
                                    name="profile_preset"
                                    render={({ field }) => (
                                        <FormItem>
                                            <FormLabel>{t("pages.aiModel.settings.profilePreset")}</FormLabel>
                                            <Select
                                                value={field.value}
                                                onValueChange={(value: (typeof PROFILE_PRESETS)[number]) => {
                                                    field.onChange(value)
                                                    if (value !== "custom") {
                                                        const profile = presetProfile(value)
                                                        form.setValue("request_options_text", JSON.stringify(profile.requestOptions, null, 2), { shouldDirty: true })
                                                        form.setValue("reasoning_contract", presetContract(value), { shouldDirty: true })
                                                        form.setValue("anthropic_prefix_binding", false, { shouldDirty: true })
                                                        form.setValue("output_limit_field", outputLimitFields(presetProtocol(value))[0], { shouldDirty: true })
                                                        form.setValue("wire_protocol", presetProtocol(value), { shouldDirty: true })
                                                    }
                                                }}
                                            >
                                                <FormControl><SelectTrigger><SelectValue /></SelectTrigger></FormControl>
                                                <SelectContent>
                                                    {PROFILE_PRESETS.map(preset => (
                                                        <SelectItem
                                                            key={preset}
                                                            value={preset}
                                                            disabled={!isProfilePresetSelectable(preset)}
                                                        >
                                                            {t(`pages.aiModel.settings.preset.${preset}`)}
                                                        </SelectItem>
                                                    ))}
                                                </SelectContent>
                                            </Select>
                                            <FormDescription>
                                                {t("pages.aiModel.settings.preset.manualOutputHint")}
                                            </FormDescription>
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="output_limit_field"
                                    render={({ field }) => (
                                        <FormItem>
                                            <FormLabel>{t("pages.aiModel.settings.outputLimitField")}</FormLabel>
                                            <Select key={draft.wire_protocol} value={field.value} onValueChange={field.onChange}>
                                                <FormControl><SelectTrigger><SelectValue /></SelectTrigger></FormControl>
                                                <SelectContent>
                                                    {outputLimitFields(draft.wire_protocol).map(limit => <SelectItem key={limit} value={limit}>{limit}</SelectItem>)}
                                                </SelectContent>
                                            </Select>
                                        </FormItem>
                                    )}
                                />
                            </div>

                            <ModelThinkingSettings protocol={draft.wire_protocol} contract={draft.reasoning_contract} prefixBinding={draft.anthropic_prefix_binding}
                                value={draft.request_options_text} onContractChange={value => form.setValue('reasoning_contract', value, { shouldDirty: true })}
                                onPrefixBindingChange={value => form.setValue('anthropic_prefix_binding', value, { shouldDirty: true })} onChange={value => { form.setValue('request_options_text', value, { shouldDirty: true }); form.setValue('profile_preset', 'custom'); }} />
                            {supportsNativeToolLoading(draft.wire_protocol) && <NativeToolLoadingSetting
                                checked={draft.native_tool_loading}
                                disabled={!hydrated?.model || !hydrated.base_url || !apiKeySet || draft.anthropic_prefix_binding ||
                                    loadingProfileChanged(form.formState.defaultValues, draft)}
                                onChange={value => form.setValue('native_tool_loading', value, { shouldDirty: true })}
                            />}
                            {draft.wire_protocol === 'anthropic_messages' && <PromptCacheSettings
                                value={draft.request_options_text}
                                onChange={value => { form.setValue('request_options_text', value, { shouldDirty: true }); form.setValue('profile_preset', 'custom'); }}
                            />}
                            <FormField
                                control={form.control}
                                name="request_options_text"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>{t("pages.aiModel.settings.requestOptions")}</FormLabel>
                                        <FormControl>
                                            <Textarea
                                                className="min-h-32 w-full rounded-md border bg-background px-3 py-2 font-mono text-xs"
                                                {...field}
                                                onChange={event => {
                                                    field.onChange(event)
                                                    form.setValue("profile_preset", "custom")
                                                }}
                                            />
                                        </FormControl>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />

                            <div className="grid gap-6 md:grid-cols-2">
                                <FormField control={form.control} name="runtime_max_output_tokens" render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>{t("pages.aiModel.settings.runtimeBudget")}</FormLabel>
                                        <FormControl><Input type="number" min={1} {...field} onChange={event => field.onChange(Number(event.target.value))} /></FormControl>
                                        <FormDescription>{t("pages.aiModel.settings.runtimeBudgetHint")}</FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )} />
                            </div>

                            <div className="space-y-2">
                                <div className="text-sm font-medium leading-none">
                                    {t("pages.aiModel.settings.requestPreview")}
                                </div>
                                <pre className="max-h-40 overflow-auto rounded-md bg-muted p-3 text-xs">{JSON.stringify({
                                    model: draft.model,
                                    ...responsePreview(draft.wire_protocol, draft.reasoning_contract),
                                    [draft.output_limit_field]: draft.runtime_max_output_tokens,
                                    ...(() => { try { const options = JSON.parse(draft.request_options_text || "{}"); delete options.prompt_cache; return options } catch { return {} } })(),
                                }, null, 2)}</pre>
                            </div>

                            <div className="grid gap-6 md:grid-cols-2">
                                <FormField
                                    control={form.control}
                                    name="response_format"
                                    render={({ field }) => (
                                        <FormItem>
                                            <FormLabel>{t("pages.aiModel.settings.responseFormat")}</FormLabel>
                                            <Select
                                                key={field.value || "response-format-empty"}
                                                onValueChange={field.onChange}
                                                value={field.value}
                                            >
                                                <FormControl>
                                                    <SelectTrigger>
                                                        <SelectValue />
                                                    </SelectTrigger>
                                                </FormControl>
                                                <SelectContent>
                                                    <SelectItem value="none">{t("pages.aiModel.settings.responseFormat.none")}</SelectItem>
                                                    <SelectItem value="json_object">{t("pages.aiModel.settings.responseFormat.jsonObject")}</SelectItem>
                                                    <SelectItem value="json_schema">{t("pages.aiModel.settings.responseFormat.jsonSchema")}</SelectItem>
                                                </SelectContent>
                                            </Select>
                                            <FormDescription>
                                                {t("pages.aiModel.settings.responseFormat.description")}
                                            </FormDescription>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="max_context_tokens"
                                    render={({ field }) => (
                                        <FormItem>
                                            <FormLabel>{t("pages.aiModel.settings.maxContextTokens")}</FormLabel>
                                            <FormControl>
                                                <Input
                                                    type="number"
                                                    min={MIN_MODEL_CONTEXT_TOKENS}
                                                    max={MAX_MODEL_CONTEXT_TOKENS}
                                                    {...field}
                                                    value={field.value ?? ""}
                                                    onChange={e => field.onChange(e.target.value === "" ? 0 : Number(e.target.value))}
                                                />
                                            </FormControl>
                                            <div className="flex flex-wrap gap-1.5 pt-1">
                                                {CONTEXT_WINDOW_TOKEN_PRESETS.map(preset => (
                                                    <Button
                                                        key={preset.value}
                                                        type="button"
                                                        size="sm"
                                                        variant={field.value === preset.value ? "default" : "outline"}
                                                        className="h-7 px-2 text-xs"
                                                        onClick={() => field.onChange(preset.value)}
                                                    >
                                                        {preset.label}
                                                    </Button>
                                                ))}
                                            </div>
                                            <FormDescription>
                                                {t("pages.aiModel.settings.maxContextTokens.description")}
                                            </FormDescription>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                            </div>

                            <FormField
                                control={form.control}
                                name="exec_enabled"
                                render={({ field }) => (
                                    <FormItem className="flex flex-row items-center justify-between rounded-lg border p-3 shadow-sm">
                                        <div className="space-y-0.5">
                                            <FormLabel>{t("pages.aiModel.settings.execEnabled")}</FormLabel>
                                            <FormDescription>
                                                {t("pages.aiModel.settings.execEnabled.description")}
                                            </FormDescription>
                                        </div>
                                        <FormControl>
                                            <Switch
                                                aria-label={t("pages.aiModel.settings.execEnabled")}
                                                checked={field.value}
                                                onCheckedChange={field.onChange}
                                            />
                                        </FormControl>
                                    </FormItem>
                                )}
                            />

                            <FormField
                                control={form.control}
                                name="max_steps_per_turn"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>
                                            {t("pages.aiModel.settings.maxStepsPerTurn")}
                                        </FormLabel>
                                        <FormControl>
                                            <Input
                                                type="number"
                                                min={MAX_STEPS_MIN}
                                                max={MAX_STEPS_MAX}
                                                step={1}
                                                {...field}
                                                value={field.value}
                                                onChange={(event) =>
                                                    field.onChange(Number(event.target.value))
                                                }
                                            />
                                        </FormControl>
                                        <FormDescription>
                                            {t(
                                                "pages.aiModel.settings.maxStepsPerTurn.description",
                                                {
                                                    min: MAX_STEPS_MIN,
                                                    max: MAX_STEPS_MAX,
                                                    defaultValue: MAX_STEPS_DEFAULT,
                                                },
                                            )}
                                        </FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />

                            <FormField
                                control={form.control}
                                name="max_same_tool_calls_per_turn"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>
                                            {t("pages.aiModel.settings.maxSameToolCallsPerTurn")}
                                        </FormLabel>
                                        <FormControl>
                                            <Input
                                                type="number"
                                                min={SAME_TOOL_LIMIT_MIN}
                                                max={SAME_TOOL_LIMIT_MAX}
                                                step={1}
                                                {...field}
                                                value={field.value}
                                                onChange={(event) =>
                                                    field.onChange(Number(event.target.value))
                                                }
                                            />
                                        </FormControl>
                                        <FormDescription>
                                            {t(
                                                "pages.aiModel.settings.maxSameToolCallsPerTurn.description",
                                                {
                                                    min: SAME_TOOL_LIMIT_MIN,
                                                    max: SAME_TOOL_LIMIT_MAX,
                                                    defaultValue: SAME_TOOL_LIMIT_DEFAULT,
                                                },
                                            )}
                                        </FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />

                            <FormField
                                control={form.control}
                                name="exec_approval_timeout_secs"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>
                                            {t("pages.aiModel.settings.execApprovalTimeout")}
                                        </FormLabel>
                                        <FormControl>
                                            <Input
                                                type="number"
                                                min={EXEC_APPROVAL_TIMEOUT_MIN_SECS}
                                                max={EXEC_APPROVAL_TIMEOUT_MAX_SECS}
                                                step={1}
                                                {...field}
                                                value={field.value}
                                                onChange={(event) =>
                                                    field.onChange(Number(event.target.value))
                                                }
                                            />
                                        </FormControl>
                                        <FormDescription>
                                            {t(
                                                "pages.aiModel.settings.execApprovalTimeout.description",
                                                {
                                                    min: EXEC_APPROVAL_TIMEOUT_MIN_SECS,
                                                    max: EXEC_APPROVAL_TIMEOUT_MAX_SECS,
                                                    defaultValue: EXEC_APPROVAL_TIMEOUT_DEFAULT_SECS,
                                                },
                                            )}
                                        </FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />

                            <FormField
                                control={form.control}
                                name="application_scope_default_uses"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>
                                            {t("pages.aiModel.settings.applicationScopeUses")}
                                        </FormLabel>
                                        <FormControl>
                                            <Input
                                                type="number"
                                                min={APPLICATION_SCOPE_USES_MIN}
                                                max={APPLICATION_SCOPE_USES_MAX}
                                                step={1}
                                                {...field}
                                                value={field.value}
                                                onChange={(event) =>
                                                    field.onChange(Number(event.target.value))
                                                }
                                            />
                                        </FormControl>
                                        <FormDescription>
                                            {t(
                                                "pages.aiModel.settings.applicationScopeUses.description",
                                                {
                                                    min: APPLICATION_SCOPE_USES_MIN,
                                                    max: APPLICATION_SCOPE_USES_MAX,
                                                    defaultValue: APPLICATION_SCOPE_USES_DEFAULT,
                                                },
                                            )}
                                        </FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />

                            {(() => {
                                const supportedProtocol = PROVIDERS.includes(draft.wire_protocol as (typeof PROVIDERS)[number])
                                const hasTypedKey = (draft.api_key ?? "").trim().length > 0
                                const endpointForKeyCheck = selectedProfile
                                    ? { wire_protocol: selectedProfile.wire_protocol, base_url: selectedProfile.base_url }
                                    : (hydrated?.wire_protocol && hydrated?.base_url
                                        ? { wire_protocol: hydrated.wire_protocol, base_url: hydrated.base_url }
                                        : null)
                                const canReuseStoredKeyForProbe = apiKeySet
                                    && !draft.clear_api_key
                                    && !!endpointForKeyCheck
                                    && endpointMatches(
                                        endpointForKeyCheck.wire_protocol,
                                        endpointForKeyCheck.base_url,
                                        draft.wire_protocol ?? "",
                                        draft.base_url ?? "",
                                    )
                                const probeMissingKey = !hasTypedKey && !canReuseStoredKeyForProbe
                                const showMissingKeyHint = supportedProtocol && !draft.clear_api_key && probeMissingKey
                                const canTestConnection = !isTesting
                                    && !isBusy
                                    && !form.formState.isSubmitting
                                    && !draft.clear_api_key
                                    && supportedProtocol
                                    && !probeMissingKey
                                return (
                                    <div className="space-y-2">
                                        {showMissingKeyHint && (
                                            <p id="model-test-key-hint" className="text-right text-sm text-muted-foreground">
                                                {t("pages.aiModel.settings.testNeedsApiKey")}
                                            </p>
                                        )}
                                        <div className="flex justify-end gap-2">
                                            <Button
                                                type="button"
                                                variant="outline"
                                                onClick={onTestConnection}
                                                disabled={!canTestConnection}
                                                aria-describedby={showMissingKeyHint ? "model-test-key-hint" : undefined}
                                            >
                                                {isTesting ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <PlugZap className="mr-2 h-4 w-4" />}
                                                {t("pages.aiModel.settings.testConnection")}
                                            </Button>
                                            <Button type="submit" disabled={isBusy || form.formState.isSubmitting || !supportedProtocol}>
                                                {isBusy || form.formState.isSubmitting ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <Save className="mr-2 h-4 w-4" />}
                                                {t("pages.system.settings.save")}
                                            </Button>
                                        </div>
                                    </div>
                                )
                            })()}
                        </form>
                    </Form>
                </CardContent>
            </Card>

        </div>
    )
}
