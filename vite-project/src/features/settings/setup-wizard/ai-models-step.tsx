import { useEffect, useState } from "react"
import { useQueryClient } from "@tanstack/react-query"
import { useTranslation } from "react-i18next"
import { ChevronDown, ChevronUp, Loader2, PlugZap, Save } from "lucide-react"

import { AsyncButton } from "@/components/async-button"
import {
    AlertDialog,
    AlertDialogAction,
    AlertDialogCancel,
    AlertDialogContent,
    AlertDialogDescription,
    AlertDialogFooter,
    AlertDialogHeader,
    AlertDialogTitle,
} from "@/components/ui/alert-dialog"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Collapsible, CollapsibleContent } from "@/components/ui/collapsible"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import {
    Select,
    SelectContent,
    SelectItem,
    SelectTrigger,
    SelectValue,
} from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { useToast } from "@/hooks/use-toast"
import { RestResponseError } from "@/lib/kubb-client"
import { APPROVAL_MODEL_ERROR_KEYS, deskErrorKey, errorCodeOf } from "@/lib/desk-error-i18n"
import {
    CONTEXT_WINDOW_TOKEN_PRESETS,
    MIN_MODEL_CONTEXT_TOKENS,
    modelProtocols,
    outputLimitFields,
} from "@/lib/model-protocol-options"
import { DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS } from "@/lib/output-token-settings"
import {
    canReuseGatewayForApproval,
    hasExistingApprovalConfig,
} from "@/features/settings/setup-wizard-logic"
import { queryAiAgentSettingsQueryKey } from "@/services/hooks/aiModelController/useQueryAiAgentSettings"
import { useUpdateAiAgentSettings } from "@/services/hooks/aiModelController/useUpdateAiAgentSettings"
import { getModelProviderQueryKey } from "@/services/hooks/modelProviderController/useGetModelProvider"
import { useUpdateModelProvider } from "@/services/hooks/modelProviderController/useUpdateModelProvider"
import { useTestModelProvider } from "@/services/hooks/modelProviderController/useTestModelProvider"
import { getApprovalModelProviderQueryKey } from "@/services/hooks/approvalModelProviderController/useGetApprovalModelProvider"
import { useUpdateApprovalModelProvider } from "@/services/hooks/approvalModelProviderController/useUpdateApprovalModelProvider"
import { useTestApprovalModelProvider } from "@/services/hooks/approvalModelProviderController/useTestApprovalModelProvider"
import { useReuseAiGatewayForApproval } from "@/services/hooks/approvalModelProviderController/useReuseAiGatewayForApproval"
import {
    deskErrorCodeEnum,
    type AiAgentSettings,
    type ApprovalGatewaySnapshotPublic,
    type ApprovalModelProbeParams,
    type ApprovalModelReuseParams,
    type ModelGatewaySnapshotPublic,
    type ProviderTestParams,
    type ResponseFormatMode,
} from "@/services/types"
import { StatusBadge } from "./shared"

type MainModelDraft = {
    wire_protocol: string
    base_url: string
    api_key: string
    model: string
    max_context_tokens: number
    runtime_max_output_tokens: number
    output_limit_field: string
    response_format: ResponseFormatMode
    supports_image_input: boolean
}

type ApprovalModelDraft = {
    wire_protocol: string
    base_url: string
    api_key: string
    model: string
    max_context_tokens: number
    runtime_max_output_tokens: number
    output_limit_field: string
    reasoning_contract: string
    anthropic_prefix_binding: boolean
    request_options: Record<string, unknown>
}

interface AiModelsStepProps {
    aiAgentData: AiAgentSettings | undefined
    mainSnapshot: ModelGatewaySnapshotPublic | undefined
    approvalSnapshot: ApprovalGatewaySnapshotPublic | undefined
    refetchAiAgent: () => Promise<unknown>
    refetchMainModel: () => Promise<unknown>
    refetchApprovalModel: () => Promise<unknown>
}

export function AiModelsStep({
    aiAgentData,
    mainSnapshot,
    approvalSnapshot,
    refetchAiAgent,
    refetchMainModel,
    refetchApprovalModel,
}: AiModelsStepProps) {
    const { t } = useTranslation()
    const { toast } = useToast()
    const queryClient = useQueryClient()

    const updateAiAgent = useUpdateAiAgentSettings()
    const updateModelProvider = useUpdateModelProvider()
    const testModelProvider = useTestModelProvider()
    const updateApprovalModel = useUpdateApprovalModelProvider()
    const testApprovalModel = useTestApprovalModelProvider()
    const reuseApprovalModel = useReuseAiGatewayForApproval()

    const mainActive = mainSnapshot?.active
    const approvalActive = approvalSnapshot?.active
    const approvalProfiles = approvalSnapshot?.profiles

    const [modelDraft, setModelDraft] = useState<MainModelDraft>({
        wire_protocol: "open_ai_chat_completions",
        base_url: "",
        api_key: "",
        model: "",
        max_context_tokens: 131072,
        runtime_max_output_tokens: DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS,
        output_limit_field: outputLimitFields("open_ai_chat_completions")[0],
        response_format: "json_object",
        supports_image_input: false,
    })
    const [modelDirty, setModelDirty] = useState(false)
    const [showMainAdvanced, setShowMainAdvanced] = useState(false)

    const [approvalDraft, setApprovalDraft] = useState<ApprovalModelDraft>({
        wire_protocol: "open_ai_chat_completions",
        base_url: "",
        api_key: "",
        model: "",
        max_context_tokens: 131072,
        runtime_max_output_tokens: DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS,
        output_limit_field: outputLimitFields("open_ai_chat_completions")[0],
        reasoning_contract: "conservative",
        anthropic_prefix_binding: false,
        request_options: {},
    })
    const [approvalDirty, setApprovalDirty] = useState(false)
    const [showApprovalForm, setShowApprovalForm] = useState(false)
    const [showApprovalAdvanced, setShowApprovalAdvanced] = useState(false)
    const [reuseConfirmParams, setReuseConfirmParams] = useState<ApprovalModelReuseParams | null>(null)

    useEffect(() => {
        if (!mainActive || modelDirty) return
        const protocol = mainActive.wire_protocol || "open_ai_chat_completions"
        const validFields = outputLimitFields(protocol)
        setModelDraft({
            wire_protocol: protocol,
            base_url: mainActive.base_url ?? "",
            api_key: "",
            model: mainActive.model ?? "",
            max_context_tokens: mainActive.max_context_tokens ?? 131072,
            runtime_max_output_tokens:
                mainActive.runtime_max_output_tokens ?? DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS,
            output_limit_field: validFields.includes(mainActive.output_limit_field)
                ? mainActive.output_limit_field
                : validFields[0],
            response_format: (mainActive.response_format || "json_object") as ResponseFormatMode,
            supports_image_input: mainActive.supports_image_input ?? false,
        })
    }, [mainActive, modelDirty])

    useEffect(() => {
        if (!approvalActive || approvalDirty) return
        const protocol = approvalActive.wire_protocol || "open_ai_chat_completions"
        const validFields = outputLimitFields(protocol)
        setApprovalDraft({
            wire_protocol: protocol,
            base_url: approvalActive.base_url ?? "",
            api_key: "",
            model: approvalActive.model ?? "",
            max_context_tokens: approvalActive.max_context_tokens ?? 131072,
            runtime_max_output_tokens:
                approvalActive.runtime_max_output_tokens ?? DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS,
            output_limit_field: validFields.includes(approvalActive.output_limit_field)
                ? approvalActive.output_limit_field
                : validFields[0],
            reasoning_contract: approvalActive.reasoning_contract ?? "conservative",
            anthropic_prefix_binding: approvalActive.anthropic_prefix_binding ?? false,
            request_options: (approvalActive.request_options as Record<string, unknown>) ?? {},
        })
        if (hasExistingApprovalConfig(approvalActive) && !approvalActive.available) {
            setShowApprovalForm(true)
        }
    }, [approvalActive, approvalDirty])

    const mainKeyRequired = Boolean(
        mainActive?.api_key_set
        && !modelDraft.api_key.trim()
        && (
            modelDraft.wire_protocol !== mainActive.wire_protocol
            || modelDraft.base_url.trim() !== (mainActive.base_url ?? "")
        ),
    )

    const approvalKeyRequired = Boolean(
        approvalActive?.api_key_set
        && !approvalDraft.api_key.trim()
        && (
            approvalDraft.wire_protocol !== approvalActive.wire_protocol
            || approvalDraft.base_url.trim() !== (approvalActive.base_url ?? "")
        ),
    )

    const handleAiAgentEnabledChange = async (enabled: boolean) => {
        if (!aiAgentData) return
        try {
            const response = await updateAiAgent.mutateAsync({
                data: { enabled, expected_revision: aiAgentData.revision },
            })
            if (!response.success || !response.data) {
                throw new Error(response.message ?? "update failed")
            }
            queryClient.setQueryData(queryAiAgentSettingsQueryKey(), response)
            await queryClient.invalidateQueries({ queryKey: queryAiAgentSettingsQueryKey() })
            await refetchAiAgent()
            toast({
                title: t("pages.system.settings.success"),
                description: t(
                    enabled ? "pages.aiPolicy.aiAgent.enabled" : "pages.aiPolicy.aiAgent.disabled",
                ),
            })
        } catch {
            await refetchAiAgent()
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.aiPolicy.aiAgent.updateFailed"),
            })
        }
    }

    const handleSaveMainModel = async () => {
        if (!mainActive || !mainSnapshot || mainKeyRequired) return
        const typedKey = modelDraft.api_key.trim()
        const protocolChanged = modelDraft.wire_protocol !== mainActive.wire_protocol
        const initialEmpty = !mainActive.wire_protocol || !mainActive.model || !mainActive.base_url
        const validOutputFields = outputLimitFields(modelDraft.wire_protocol)
        const effectiveOutputLimitField = validOutputFields.includes(modelDraft.output_limit_field)
            ? modelDraft.output_limit_field
            : validOutputFields[0]
        try {
            const response = await updateModelProvider.mutateAsync({
                data: {
                    expected_connection_revision: mainActive.connection_revision,
                    expected_profile_revision: mainActive.profile_revision,
                    expected_configuration_revision: mainActive.configuration_revision,
                    expected_profiles_revision: mainSnapshot.profiles.revision,
                    wire_protocol: modelDraft.wire_protocol,
                    base_url: modelDraft.base_url.trim(),
                    model: modelDraft.model.trim(),
                    max_context_tokens: modelDraft.max_context_tokens,
                    supports_image_input: modelDraft.supports_image_input,
                    output_limit_field: effectiveOutputLimitField,
                    runtime_max_output_tokens: modelDraft.runtime_max_output_tokens,
                    response_format: modelDraft.response_format,
                    ...(protocolChanged || initialEmpty
                        ? {
                              reasoning_contract: "conservative",
                              anthropic_prefix_binding: false,
                              request_options: {},
                          }
                        : {}),
                    ...(typedKey ? { api_key: typedKey } : {}),
                },
            })
            if (!response.success || !response.data) {
                throw new Error(response.message || t("pages.aiModel.settings.updateFailedMessage"))
            }
            setModelDirty(false)
            setModelDraft((prev) => ({ ...prev, api_key: "" }))
            queryClient.setQueryData(getModelProviderQueryKey(), response)
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.aiModel.settings.updateSucceedMessage"),
            })
        } catch (error) {
            const isConflict =
                error instanceof RestResponseError
                && (
                    error.code === deskErrorCodeEnum.PRECONDITION_FAILED
                    || error.code === deskErrorCodeEnum.REVISION_CONFLICT
                )
            if (isConflict) {
                setModelDirty(false)
            }
            void refetchMainModel()
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: isConflict
                    ? t("pages.setupWizard.aiModels.conflict")
                    : error instanceof Error && error.message
                      ? error.message
                      : t("pages.aiModel.settings.updateFailedMessage"),
            })
        }
    }

    const handleTestMainModel = async () => {
        if (!mainActive || !mainSnapshot || mainKeyRequired) return
        const typedKey = modelDraft.api_key.trim()
        const protocolChanged = modelDraft.wire_protocol !== mainActive.wire_protocol
        const initialEmpty = !mainActive.wire_protocol || !mainActive.model || !mainActive.base_url
        const validOutputFields = outputLimitFields(modelDraft.wire_protocol)
        const effectiveOutputLimitField = validOutputFields.includes(modelDraft.output_limit_field)
            ? modelDraft.output_limit_field
            : validOutputFields[0]
        const effectiveReasoningContract =
            protocolChanged || initialEmpty
                ? "conservative"
                : mainActive.reasoning_contract ?? "conservative"
        const effectivePrefixBinding =
            protocolChanged || initialEmpty
                ? false
                : mainActive.anthropic_prefix_binding ?? false
        const effectiveRequestOptions =
            protocolChanged || initialEmpty ? {} : mainActive.request_options ?? {}
        const activeProfile = mainSnapshot.profiles.active_profile_id
            ? mainSnapshot.profiles.profiles.find(
                  (p) => p.id === mainSnapshot.profiles.active_profile_id,
              ) ?? null
            : null
        const canUseSavedProfile =
            Boolean(activeProfile)
            && Boolean(activeProfile?.api_key_set)
            && !typedKey
            && activeProfile?.wire_protocol === modelDraft.wire_protocol
            && activeProfile?.base_url === modelDraft.base_url.trim()
        const payload: ProviderTestParams = canUseSavedProfile && activeProfile
            ? {
                  target: "saved_profile",
                  profile_id: activeProfile.id,
                  expected_profiles_revision: mainSnapshot.profiles.revision,
                  model: modelDraft.model.trim(),
                  supports_image_input: modelDraft.supports_image_input,
                  request_options: effectiveRequestOptions,
                  reasoning_contract: effectiveReasoningContract,
                  anthropic_prefix_binding: effectivePrefixBinding,
                  output_limit_field: effectiveOutputLimitField,
                  runtime_max_output_tokens: modelDraft.runtime_max_output_tokens,
                  max_context_tokens: modelDraft.max_context_tokens,
                  response_format: modelDraft.response_format,
              }
            : {
                  target: "draft",
                  wire_protocol: modelDraft.wire_protocol,
                  model: modelDraft.model.trim(),
                  supports_image_input: modelDraft.supports_image_input,
                  base_url: modelDraft.base_url.trim(),
                  request_options: effectiveRequestOptions,
                  reasoning_contract: effectiveReasoningContract,
                  anthropic_prefix_binding: effectivePrefixBinding,
                  output_limit_field: effectiveOutputLimitField,
                  runtime_max_output_tokens: modelDraft.runtime_max_output_tokens,
                  max_context_tokens: modelDraft.max_context_tokens,
                  response_format: modelDraft.response_format,
                  ...(typedKey ? { api_key: typedKey } : {}),
              }
        try {
            const res = await testModelProvider.mutateAsync({ data: payload })
            if (res.success === false) {
                throw new Error(res.message ?? t("pages.aiModel.settings.testFailed"))
            }
            toast({
                title: t("pages.aiModel.settings.testSucceed"),
                description: t("pages.aiModel.settings.testLatency", {
                    latency: res.data?.latency_ms ?? 0,
                }),
            })
            void refetchMainModel()
        } catch (error) {
            toast({
                variant: "destructive",
                title: t("pages.aiModel.settings.testFailed"),
                description:
                    error instanceof Error && error.message
                        ? error.message
                        : t("pages.aiModel.settings.testFailed"),
            })
        }
    }

    const handleApprovalEnabledChange = async (enabled: boolean) => {
        if (!approvalActive || !approvalProfiles) return
        try {
            const response = await updateApprovalModel.mutateAsync({
                data: {
                    expected_configuration_revision: approvalActive.configuration_revision,
                    expected_connection_revision: approvalActive.connection_revision,
                    expected_profile_revision: approvalActive.profile_revision,
                    expected_profiles_revision: approvalProfiles.revision,
                    enabled,
                },
            })
            if (!response.success || !response.data) {
                throw new Error(response.message ?? t("pages.approvalModel.saveFailed"))
            }
            queryClient.setQueryData(getApprovalModelProviderQueryKey(), response)
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.approvalModel.saved"),
            })
        } catch {
            void refetchApprovalModel()
            toast({
                variant: "destructive",
                title: t("pages.approvalModel.saveFailed"),
            })
        }
    }

    const handleSaveApprovalModel = async () => {
        if (!approvalActive || !approvalProfiles || approvalKeyRequired) return
        const typedKey = approvalDraft.api_key.trim()
        const validFields = outputLimitFields(approvalDraft.wire_protocol)
        const outputLimitField = validFields.includes(approvalDraft.output_limit_field)
            ? approvalDraft.output_limit_field
            : validFields[0]
        try {
            const response = await updateApprovalModel.mutateAsync({
                data: {
                    expected_configuration_revision: approvalActive.configuration_revision,
                    expected_connection_revision: approvalActive.connection_revision,
                    expected_profile_revision: approvalActive.profile_revision,
                    expected_profiles_revision: approvalProfiles.revision,
                    wire_protocol: approvalDraft.wire_protocol,
                    base_url: approvalDraft.base_url.trim(),
                    model: approvalDraft.model.trim(),
                    max_context_tokens: approvalDraft.max_context_tokens,
                    runtime_max_output_tokens: approvalDraft.runtime_max_output_tokens,
                    output_limit_field: outputLimitField,
                    reasoning_contract: approvalDraft.reasoning_contract,
                    anthropic_prefix_binding: approvalDraft.anthropic_prefix_binding,
                    request_options: approvalDraft.request_options,
                    ...(typedKey ? { api_key: typedKey } : {}),
                },
            })
            if (!response.success || !response.data) {
                throw new Error(response.message ?? t("pages.approvalModel.saveFailed"))
            }
            setApprovalDirty(false)
            setApprovalDraft((prev) => ({ ...prev, api_key: "" }))
            queryClient.setQueryData(getApprovalModelProviderQueryKey(), response)
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.approvalModel.saved"),
            })
        } catch (error) {
            const isConflict =
                error instanceof RestResponseError
                && (
                    error.code === deskErrorCodeEnum.PRECONDITION_FAILED
                    || error.code === deskErrorCodeEnum.REVISION_CONFLICT
                )
            if (isConflict) {
                setApprovalDirty(false)
            }
            void refetchApprovalModel()
            const key = deskErrorKey(APPROVAL_MODEL_ERROR_KEYS, errorCodeOf(error))
            toast({
                variant: "destructive",
                title: t("pages.approvalModel.saveFailed"),
                description: isConflict
                    ? t("pages.setupWizard.aiModels.conflict")
                    : key
                      ? t(key, { tokens: approvalDraft.runtime_max_output_tokens })
                      : error instanceof Error
                        ? error.message
                        : undefined,
            })
        }
    }

    const handleTestApprovalModel = async () => {
        if (!approvalActive || !approvalProfiles || approvalKeyRequired) return
        const typedKey = approvalDraft.api_key.trim()
        const validFields = outputLimitFields(approvalDraft.wire_protocol)
        const outputLimitField = validFields.includes(approvalDraft.output_limit_field)
            ? approvalDraft.output_limit_field
            : validFields[0]
        const activeProfile = approvalProfiles.active_profile_id
            ? approvalProfiles.profiles.find((p) => p.id === approvalProfiles.active_profile_id) ?? null
            : null
        const canUseSavedProfile =
            Boolean(activeProfile)
            && Boolean(activeProfile?.api_key_set)
            && !typedKey
            && activeProfile?.wire_protocol === approvalDraft.wire_protocol
            && activeProfile?.base_url === approvalDraft.base_url.trim()
        const payload: ApprovalModelProbeParams = canUseSavedProfile && activeProfile
            ? {
                  target: "saved_profile",
                  profile_id: activeProfile.id,
                  expected_profiles_revision: approvalProfiles.revision,
                  model: approvalDraft.model.trim(),
                  request_options: approvalDraft.request_options,
                  reasoning_contract: approvalDraft.reasoning_contract,
                  anthropic_prefix_binding: approvalDraft.anthropic_prefix_binding,
                  output_limit_field: outputLimitField,
                  runtime_max_output_tokens: approvalDraft.runtime_max_output_tokens,
                  max_context_tokens: approvalDraft.max_context_tokens,
              }
            : {
                  target: "draft",
                  wire_protocol: approvalDraft.wire_protocol,
                  base_url: approvalDraft.base_url.trim(),
                  model: approvalDraft.model.trim(),
                  request_options: approvalDraft.request_options,
                  reasoning_contract: approvalDraft.reasoning_contract,
                  anthropic_prefix_binding: approvalDraft.anthropic_prefix_binding,
                  output_limit_field: outputLimitField,
                  runtime_max_output_tokens: approvalDraft.runtime_max_output_tokens,
                  max_context_tokens: approvalDraft.max_context_tokens,
                  ...(typedKey ? { api_key: typedKey } : {}),
              }
        try {
            const res = await testApprovalModel.mutateAsync({ data: payload })
            if (res.success === false) {
                throw new Error(res.message ?? t("pages.aiModel.settings.testFailed"))
            }
            const observationStatus = res.data?.observation_status
            toast({
                title: t("pages.aiModel.settings.testSucceed"),
                description:
                    observationStatus === "candidate_only"
                        ? t("pages.setupWizard.aiModels.approvalCandidateOnly", {
                              latency: res.data?.latency_ms ?? 0,
                          })
                        : t("pages.aiModel.settings.testLatency", {
                              latency: res.data?.latency_ms ?? 0,
                          }),
            })
            void refetchApprovalModel()
        } catch (error) {
            const key = deskErrorKey(APPROVAL_MODEL_ERROR_KEYS, errorCodeOf(error))
            toast({
                variant: "destructive",
                title: t("pages.aiModel.settings.testFailed"),
                description: key
                    ? t(key, { tokens: approvalDraft.runtime_max_output_tokens })
                    : error instanceof Error
                      ? error.message
                      : t("pages.aiModel.settings.testFailed"),
            })
        }
    }

    const executeApprovalReuse = async (params: ApprovalModelReuseParams) => {
        setReuseConfirmParams(null)
        try {
            const response = await reuseApprovalModel.mutateAsync({ data: params })
            if (!response.success || !response.data) {
                throw new Error(response.message ?? t("pages.approvalModel.reuseFailed"))
            }
            queryClient.setQueryData(getApprovalModelProviderQueryKey(), response)
            setApprovalDirty(false)
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.approvalModel.reused"),
            })
        } catch {
            void refetchApprovalModel()
            void refetchMainModel()
            toast({
                variant: "destructive",
                title: t("pages.approvalModel.reuseFailed"),
            })
        }
    }

    const handleRequestApprovalReuse = () => {
        if (!approvalActive || !approvalProfiles || !mainActive) return
        if (!canReuseGatewayForApproval(mainActive)) return
        const params: ApprovalModelReuseParams = {
            expected_configuration_revision: approvalActive.configuration_revision,
            expected_connection_revision: approvalActive.connection_revision,
            expected_profile_revision: approvalActive.profile_revision,
            expected_profiles_revision: approvalProfiles.revision,
            expected_source_connection_revision: mainActive.connection_revision,
            expected_source_profile_revision: mainActive.profile_revision,
        }
        if (hasExistingApprovalConfig(approvalActive)) {
            setReuseConfirmParams(params)
        } else {
            void executeApprovalReuse(params)
        }
    }

    return (
        <div className="space-y-4">
            <Card>
                <CardContent className="flex items-center justify-between gap-6 pt-6">
                    <div>
                        <p className="font-medium">{t("pages.aiPolicy.aiAgent.switch")}</p>
                        <p className="text-sm text-muted-foreground">
                            {t("pages.aiPolicy.aiAgent.switchDescription")}
                        </p>
                    </div>
                    <Switch
                        aria-label={t("pages.aiPolicy.aiAgent.switch")}
                        checked={aiAgentData?.enabled === true}
                        disabled={updateAiAgent.isPending || !aiAgentData}
                        onCheckedChange={(checked) => void handleAiAgentEnabledChange(checked)}
                    />
                </CardContent>
            </Card>

            <Card>
                <CardHeader>
                    <div className="flex items-center justify-between gap-2">
                        <div>
                            <CardTitle>{t("pages.setupWizard.aiModels.mainTitle")}</CardTitle>
                            <CardDescription>
                                {t("pages.setupWizard.aiModels.mainDescription")}
                            </CardDescription>
                        </div>
                        <StatusBadge
                            tone={canReuseGatewayForApproval(mainActive) ? "ready" : "pending"}
                            label={t(
                                canReuseGatewayForApproval(mainActive)
                                    ? "pages.setupWizard.status.ready"
                                    : "pages.setupWizard.status.pending",
                            )}
                        />
                    </div>
                </CardHeader>
                <CardContent className="space-y-4">
                    <div className="grid gap-4 md:grid-cols-2">
                        <div className="space-y-2">
                            <Label htmlFor="wizard-model-protocol">
                                {t("pages.aiModel.settings.provider")}
                            </Label>
                            <Select
                                value={modelDraft.wire_protocol}
                                onValueChange={(wire_protocol) => {
                                    setModelDraft((prev) => ({
                                        ...prev,
                                        wire_protocol,
                                        output_limit_field: outputLimitFields(wire_protocol)[0],
                                    }))
                                    setModelDirty(true)
                                }}
                            >
                                <SelectTrigger id="wizard-model-protocol">
                                    <SelectValue />
                                </SelectTrigger>
                                <SelectContent>
                                    {modelProtocols.map((protocol) => (
                                        <SelectItem key={protocol} value={protocol}>
                                            {t(
                                                protocol === "anthropic_messages"
                                                    ? "pages.aiModel.settings.provider.anthropic"
                                                    : protocol === "open_ai_responses"
                                                      ? "pages.aiModel.settings.provider.responses"
                                                      : "pages.aiModel.settings.provider.openaiCompatible",
                                            )}
                                        </SelectItem>
                                    ))}
                                </SelectContent>
                            </Select>
                        </div>
                        <div className="space-y-2">
                            <Label htmlFor="wizard-model-name">
                                {t("pages.aiModel.settings.model")}
                            </Label>
                            <Input
                                id="wizard-model-name"
                                placeholder="gpt-4o-mini"
                                value={modelDraft.model}
                                onChange={(e) => {
                                    setModelDraft((prev) => ({ ...prev, model: e.target.value }))
                                    setModelDirty(true)
                                }}
                            />
                        </div>
                    </div>

                    <div className="space-y-2">
                        <Label htmlFor="wizard-model-url">
                            {t("pages.aiModel.settings.baseUrl")}
                        </Label>
                        <Input
                            id="wizard-model-url"
                            placeholder={
                                modelDraft.wire_protocol === "anthropic_messages"
                                    ? "https://api.anthropic.com"
                                    : "https://api.openai.com/v1"
                            }
                            value={modelDraft.base_url}
                            onChange={(e) => {
                                setModelDraft((prev) => ({ ...prev, base_url: e.target.value }))
                                setModelDirty(true)
                            }}
                        />
                    </div>

                    <div className="space-y-2">
                        <Label htmlFor="wizard-model-key">
                            {t("pages.aiModel.settings.apiKey")}
                        </Label>
                        <Input
                            id="wizard-model-key"
                            type="password"
                            autoComplete="off"
                            value={modelDraft.api_key}
                            placeholder={t(
                                mainActive?.api_key_set
                                    ? "pages.aiModel.settings.apiKeySet"
                                    : "pages.aiModel.settings.apiKeyUnset",
                            )}
                            onChange={(e) => {
                                setModelDraft((prev) => ({ ...prev, api_key: e.target.value }))
                                setModelDirty(true)
                            }}
                        />
                        {mainKeyRequired && (
                            <p className="text-xs text-destructive">
                                {t("pages.setupWizard.aiModels.apiKeyRequiredOnEndpointChange")}
                            </p>
                        )}
                    </div>

                    <div className="grid gap-4 md:grid-cols-2">
                        <div className="space-y-2">
                            <Label htmlFor="wizard-model-context">
                                {t("pages.aiModel.settings.maxContextTokens")}
                            </Label>
                            <Input
                                id="wizard-model-context"
                                type="number"
                                min={MIN_MODEL_CONTEXT_TOKENS}
                                value={modelDraft.max_context_tokens}
                                onChange={(e) => {
                                    setModelDraft((prev) => ({
                                        ...prev,
                                        max_context_tokens: Number(e.target.value),
                                    }))
                                    setModelDirty(true)
                                }}
                            />
                            <div className="flex flex-wrap gap-1.5">
                                {CONTEXT_WINDOW_TOKEN_PRESETS.map((preset) => (
                                    <Button
                                        key={preset.value}
                                        type="button"
                                        size="sm"
                                        variant={
                                            modelDraft.max_context_tokens === preset.value
                                                ? "default"
                                                : "outline"
                                        }
                                        className="h-7 px-2 text-xs"
                                        onClick={() => {
                                            setModelDraft((prev) => ({
                                                ...prev,
                                                max_context_tokens: preset.value,
                                            }))
                                            setModelDirty(true)
                                        }}
                                    >
                                        {preset.label}
                                    </Button>
                                ))}
                            </div>
                        </div>
                        <div className="flex items-center justify-between gap-4 self-start rounded-lg border p-4">
                            <Label htmlFor="wizard-model-vision">
                                {t("pages.aiModel.settings.supportsImageInput")}
                            </Label>
                            <Switch
                                id="wizard-model-vision"
                                checked={modelDraft.supports_image_input}
                                onCheckedChange={(supports_image_input) => {
                                    setModelDraft((prev) => ({
                                        ...prev,
                                        supports_image_input,
                                    }))
                                    setModelDirty(true)
                                }}
                            />
                        </div>
                    </div>

                    <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        className="h-7 px-2 text-xs"
                        onClick={() => setShowMainAdvanced((v) => !v)}
                    >
                        {showMainAdvanced ? (
                            <ChevronUp className="mr-1 h-3 w-3" />
                        ) : (
                            <ChevronDown className="mr-1 h-3 w-3" />
                        )}
                        {t("pages.setupWizard.aiModels.advancedParams")}
                    </Button>
                    <Collapsible open={showMainAdvanced}>
                        <CollapsibleContent className="grid gap-3 md:grid-cols-3">
                            <div className="space-y-1">
                                <Label htmlFor="wizard-model-out-budget" className="text-xs">
                                    {t("pages.aiModel.settings.runtimeBudget")}
                                </Label>
                                <Input
                                    id="wizard-model-out-budget"
                                    type="number"
                                    min={1}
                                    value={modelDraft.runtime_max_output_tokens}
                                    onChange={(e) => {
                                        setModelDraft((prev) => ({
                                            ...prev,
                                            runtime_max_output_tokens: Number(e.target.value),
                                        }))
                                        setModelDirty(true)
                                    }}
                                />
                            </div>
                            <div className="space-y-1">
                                <Label htmlFor="wizard-model-out-field" className="text-xs">
                                    {t("pages.setupWizard.aiModels.outputLimitField")}
                                </Label>
                                <Select
                                    value={modelDraft.output_limit_field}
                                    onValueChange={(output_limit_field) => {
                                        setModelDraft((prev) => ({ ...prev, output_limit_field }))
                                        setModelDirty(true)
                                    }}
                                >
                                    <SelectTrigger id="wizard-model-out-field">
                                        <SelectValue />
                                    </SelectTrigger>
                                    <SelectContent>
                                        {outputLimitFields(modelDraft.wire_protocol).map((field) => (
                                            <SelectItem key={field} value={field}>
                                                {field}
                                            </SelectItem>
                                        ))}
                                    </SelectContent>
                                </Select>
                            </div>
                            <div className="space-y-1">
                                <Label htmlFor="wizard-model-format" className="text-xs">
                                    {t("pages.setupWizard.aiModels.responseFormat")}
                                </Label>
                                <Select
                                    value={modelDraft.response_format}
                                    onValueChange={(val) => {
                                        setModelDraft((prev) => ({
                                            ...prev,
                                            response_format: val as ResponseFormatMode,
                                        }))
                                        setModelDirty(true)
                                    }}
                                >
                                    <SelectTrigger id="wizard-model-format">
                                        <SelectValue />
                                    </SelectTrigger>
                                    <SelectContent>
                                        <SelectItem value="json_object">json_object</SelectItem>
                                        <SelectItem value="json_schema">json_schema</SelectItem>
                                        <SelectItem value="text">text</SelectItem>
                                    </SelectContent>
                                </Select>
                            </div>
                        </CollapsibleContent>
                    </Collapsible>

                    <div className="flex flex-wrap items-center justify-between gap-2 border-t pt-2">
                        <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            disabled={
                                testModelProvider.isPending
                                || !mainActive
                                || mainKeyRequired
                                || !modelDraft.base_url.trim()
                                || !modelDraft.model.trim()
                            }
                            onClick={() => void handleTestMainModel()}
                        >
                            {testModelProvider.isPending ? (
                                <Loader2 className="mr-1 h-3 w-3 animate-spin" />
                            ) : (
                                <PlugZap className="mr-1 h-3 w-3" />
                            )}
                            {t("pages.aiModel.settings.testConnection")}
                        </Button>
                        <AsyncButton
                            pending={updateModelProvider.isPending}
                            pendingLabel={t("common.saving")}
                            disabled={!mainActive || !modelDirty || mainKeyRequired}
                            onClick={() => void handleSaveMainModel()}
                        >
                            <Save className="mr-1 h-4 w-4" />
                            {t("common.save")}
                        </AsyncButton>
                    </div>
                </CardContent>
            </Card>

            <Card>
                <CardHeader>
                    <div className="flex items-center justify-between gap-2">
                        <div>
                            <CardTitle>{t("pages.approvalModel.title")}</CardTitle>
                            <CardDescription>
                                {approvalActive?.available
                                    ? t("pages.approvalModel.available")
                                    : t("pages.setupWizard.aiModels.approvalDescription")}
                            </CardDescription>
                        </div>
                        <StatusBadge
                            tone={
                                approvalActive?.available
                                    ? "ready"
                                    : approvalActive?.enabled === false
                                      ? "disabled"
                                      : "pending"
                            }
                            label={t(
                                approvalActive?.available
                                    ? "pages.setupWizard.status.ready"
                                    : approvalActive?.enabled === false
                                      ? "pages.setupWizard.status.disabled"
                                      : "pages.setupWizard.status.pending",
                            )}
                        />
                    </div>
                </CardHeader>
                <CardContent className="space-y-4">
                    <div className="flex items-center justify-between gap-4">
                        <Label htmlFor="wizard-approval-enabled">
                            {t("pages.approvalModel.enabled")}
                        </Label>
                        <Switch
                            id="wizard-approval-enabled"
                            checked={approvalActive?.enabled === true}
                            disabled={!approvalActive || updateApprovalModel.isPending}
                            onCheckedChange={(checked) => void handleApprovalEnabledChange(checked)}
                        />
                    </div>

                    <div className="flex flex-wrap items-center justify-between gap-2 border-t pt-3">
                        <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            onClick={() => setShowApprovalForm((v) => !v)}
                        >
                            {showApprovalForm ? (
                                <ChevronUp className="mr-1 h-3 w-3" />
                            ) : (
                                <ChevronDown className="mr-1 h-3 w-3" />
                            )}
                            {t("pages.setupWizard.aiModels.customApproval")}
                        </Button>
                        <AsyncButton
                            variant="outline"
                            pending={reuseApprovalModel.isPending}
                            pendingLabel={t("common.saving")}
                            disabled={
                                !approvalActive
                                || !approvalProfiles
                                || !canReuseGatewayForApproval(mainActive)
                            }
                            onClick={handleRequestApprovalReuse}
                        >
                            {t("pages.approvalModel.reuse")}
                        </AsyncButton>
                    </div>

                    <Collapsible open={showApprovalForm}>
                        <CollapsibleContent className="space-y-3 rounded-lg border p-3">
                            <div className="grid gap-3 md:grid-cols-2">
                                <div className="space-y-1">
                                    <Label htmlFor="wizard-approval-protocol" className="text-xs">
                                        {t("pages.aiModel.settings.provider")}
                                    </Label>
                                    <Select
                                        value={approvalDraft.wire_protocol}
                                        onValueChange={(wire_protocol) => {
                                            setApprovalDraft((prev) => ({
                                                ...prev,
                                                wire_protocol,
                                                reasoning_contract: "conservative",
                                                anthropic_prefix_binding: false,
                                                output_limit_field: outputLimitFields(wire_protocol)[0],
                                                request_options: {},
                                            }))
                                            setApprovalDirty(true)
                                        }}
                                    >
                                        <SelectTrigger id="wizard-approval-protocol">
                                            <SelectValue />
                                        </SelectTrigger>
                                        <SelectContent>
                                            {modelProtocols.map((protocol) => (
                                                <SelectItem key={protocol} value={protocol}>
                                                    {t(
                                                        protocol === "anthropic_messages"
                                                            ? "pages.aiModel.settings.provider.anthropic"
                                                            : protocol === "open_ai_responses"
                                                              ? "pages.aiModel.settings.provider.responses"
                                                              : "pages.aiModel.settings.provider.openaiCompatible",
                                                    )}
                                                </SelectItem>
                                            ))}
                                        </SelectContent>
                                    </Select>
                                </div>
                                <div className="space-y-1">
                                    <Label htmlFor="wizard-approval-model" className="text-xs">
                                        {t("pages.aiModel.settings.model")}
                                    </Label>
                                    <Input
                                        id="wizard-approval-model"
                                        value={approvalDraft.model}
                                        onChange={(e) => {
                                            setApprovalDraft((prev) => ({ ...prev, model: e.target.value }))
                                            setApprovalDirty(true)
                                        }}
                                    />
                                </div>
                            </div>
                            <div className="grid gap-3 md:grid-cols-2">
                                <div className="space-y-1">
                                    <Label htmlFor="wizard-approval-url" className="text-xs">
                                        {t("pages.aiModel.settings.baseUrl")}
                                    </Label>
                                    <Input
                                        id="wizard-approval-url"
                                        value={approvalDraft.base_url}
                                        onChange={(e) => {
                                            setApprovalDraft((prev) => ({ ...prev, base_url: e.target.value }))
                                            setApprovalDirty(true)
                                        }}
                                    />
                                </div>
                                <div className="space-y-1">
                                    <Label htmlFor="wizard-approval-key" className="text-xs">
                                        {t("pages.aiModel.settings.apiKey")}
                                    </Label>
                                    <Input
                                        id="wizard-approval-key"
                                        type="password"
                                        autoComplete="off"
                                        value={approvalDraft.api_key}
                                        placeholder={t(
                                            approvalActive?.api_key_set
                                                ? "pages.aiModel.settings.apiKeySet"
                                                : "pages.aiModel.settings.apiKeyUnset",
                                        )}
                                        onChange={(e) => {
                                            setApprovalDraft((prev) => ({ ...prev, api_key: e.target.value }))
                                            setApprovalDirty(true)
                                        }}
                                    />
                                </div>
                            </div>
                            {approvalKeyRequired && (
                                <p className="text-xs text-destructive">
                                    {t("pages.setupWizard.aiModels.apiKeyRequiredOnEndpointChange")}
                                </p>
                            )}

                            <Button
                                type="button"
                                variant="ghost"
                                size="sm"
                                className="h-7 px-2 text-xs"
                                onClick={() => setShowApprovalAdvanced((v) => !v)}
                            >
                                {showApprovalAdvanced ? (
                                    <ChevronUp className="mr-1 h-3 w-3" />
                                ) : (
                                    <ChevronDown className="mr-1 h-3 w-3" />
                                )}
                                {t("pages.setupWizard.aiModels.advancedParams")}
                            </Button>
                            <Collapsible open={showApprovalAdvanced}>
                                <CollapsibleContent className="grid gap-3 md:grid-cols-3">
                                    <div className="space-y-1">
                                        <Label htmlFor="wizard-approval-out-budget" className="text-xs">
                                            {t("pages.aiModel.settings.runtimeBudget")}
                                        </Label>
                                        <Input
                                            id="wizard-approval-out-budget"
                                            type="number"
                                            min={1}
                                            value={approvalDraft.runtime_max_output_tokens}
                                            onChange={(e) => {
                                                setApprovalDraft((prev) => ({
                                                    ...prev,
                                                    runtime_max_output_tokens: Number(e.target.value),
                                                }))
                                                setApprovalDirty(true)
                                            }}
                                        />
                                    </div>
                                    <div className="space-y-1">
                                        <Label htmlFor="wizard-approval-out-field" className="text-xs">
                                            {t("pages.setupWizard.aiModels.outputLimitField")}
                                        </Label>
                                        <Select
                                            value={approvalDraft.output_limit_field}
                                            onValueChange={(output_limit_field) => {
                                                setApprovalDraft((prev) => ({ ...prev, output_limit_field }))
                                                setApprovalDirty(true)
                                            }}
                                        >
                                            <SelectTrigger id="wizard-approval-out-field">
                                                <SelectValue />
                                            </SelectTrigger>
                                            <SelectContent>
                                                {outputLimitFields(approvalDraft.wire_protocol).map((field) => (
                                                    <SelectItem key={field} value={field}>
                                                        {field}
                                                    </SelectItem>
                                                ))}
                                            </SelectContent>
                                        </Select>
                                    </div>
                                    <div className="space-y-1">
                                        <Label htmlFor="wizard-approval-context" className="text-xs">
                                            {t("pages.aiModel.settings.maxContextTokens")}
                                        </Label>
                                        <Input
                                            id="wizard-approval-context"
                                            type="number"
                                            min={MIN_MODEL_CONTEXT_TOKENS}
                                            value={approvalDraft.max_context_tokens}
                                            onChange={(e) => {
                                                setApprovalDraft((prev) => ({
                                                    ...prev,
                                                    max_context_tokens: Number(e.target.value),
                                                }))
                                                setApprovalDirty(true)
                                            }}
                                        />
                                    </div>
                                </CollapsibleContent>
                            </Collapsible>

                            <div className="flex flex-wrap items-center justify-between gap-2 border-t pt-2">
                                <Button
                                    type="button"
                                    variant="outline"
                                    size="sm"
                                    disabled={
                                        testApprovalModel.isPending
                                        || !approvalActive
                                        || !approvalProfiles
                                        || approvalKeyRequired
                                        || !approvalDraft.base_url.trim()
                                        || !approvalDraft.model.trim()
                                    }
                                    onClick={() => void handleTestApprovalModel()}
                                >
                                    {testApprovalModel.isPending ? (
                                        <Loader2 className="mr-1 h-3 w-3 animate-spin" />
                                    ) : (
                                        <PlugZap className="mr-1 h-3 w-3" />
                                    )}
                                    {t("pages.aiModel.settings.testConnection")}
                                </Button>
                                <AsyncButton
                                    pending={updateApprovalModel.isPending}
                                    pendingLabel={t("common.saving")}
                                    disabled={
                                        !approvalActive
                                        || !approvalProfiles
                                        || !approvalDirty
                                        || approvalKeyRequired
                                    }
                                    onClick={() => void handleSaveApprovalModel()}
                                >
                                    <Save className="mr-1 h-4 w-4" />
                                    {t("common.save")}
                                </AsyncButton>
                            </div>
                        </CollapsibleContent>
                    </Collapsible>
                </CardContent>
            </Card>

            <AlertDialog
                open={reuseConfirmParams !== null}
                onOpenChange={(open) => {
                    if (!open) setReuseConfirmParams(null)
                }}
            >
                <AlertDialogContent>
                    <AlertDialogHeader>
                        <AlertDialogTitle>{t("pages.approvalModel.reuseConfirmTitle")}</AlertDialogTitle>
                        <AlertDialogDescription>
                            {t("pages.approvalModel.reuseConfirmDescription")}
                        </AlertDialogDescription>
                    </AlertDialogHeader>
                    <AlertDialogFooter>
                        <AlertDialogCancel>{t("common.cancel")}</AlertDialogCancel>
                        <AlertDialogAction
                            disabled={reuseApprovalModel.isPending}
                            onClick={() => {
                                if (reuseConfirmParams) void executeApprovalReuse(reuseConfirmParams)
                            }}
                        >
                            {t("pages.approvalModel.reuseConfirm")}
                        </AlertDialogAction>
                    </AlertDialogFooter>
                </AlertDialogContent>
            </AlertDialog>
        </div>
    )
}
