import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { Link } from "react-router-dom"
import { useQueryClient } from "@tanstack/react-query"
import { useTranslation } from "react-i18next"
import {
    AlertTriangle,
    CheckCircle2,
    ChevronLeft,
    ChevronRight,
    ExternalLink,
    Loader2,
    PlugZap,
    Save,
    Settings2,
    ShieldCheck,
    XCircle,
} from "lucide-react"

import { PageTitle } from "@/features/layout/shell-header"
import { useConfirm } from "@/components/confirm-dialog"
import { AsyncButton } from "@/components/async-button"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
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
import { Badge } from "@/components/ui/badge"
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
import { SelectField } from "@/components/ui/select-field"
import { Switch } from "@/components/ui/switch"
import { useToast } from "@/hooks/use-toast"
import { openExternalUrl } from "@/lib/open-external"
import { RestResponseError } from "@/lib/kubb-client"
import {
    CONTEXT_WINDOW_TOKEN_PRESETS,
    MIN_MODEL_CONTEXT_TOKENS,
    modelProtocols,
    outputLimitFields,
} from "@/lib/model-protocol-options"
import { DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS } from "@/lib/output-token-settings"
import {
    isLoopbackHostname,
    shouldShowWaylandLocalOnlyHint,
    waylandPortalReasonKey,
} from "@/features/desk/host-readiness-banners"
import { ServiceInstallDialog } from "@/features/layout/service-install-dialog"
import { ManagerLinkBanner } from "@/features/settings/manager-link-banner"
import { RemoteSignalingLinkBanner } from "@/features/settings/remote-signaling-link-banner"
import { TurnRuntimeStatus } from "@/features/settings/turn-runtime-status"
import {
    DEFAULT_MANAGER_DOMAIN,
    DOMAIN_RE,
    SECURITY_CAPABILITIES,
    type SecurityToggles,
    type SetupWizardStepId,
    canReuseGatewayForApproval,
    getSetupWizardSteps,
    hasExistingApprovalConfig,
    isInsecureConnection,
    isInsecureTransportRefused,
    managerNextDecision,
    mergeSecurityCapabilities,
    resolveConsoleUrl,
} from "@/features/settings/setup-wizard-logic"
import { useQueryServerInfo } from "@/services/hooks/systemController/useQueryServerInfo"
import {
    getSetupWizardStatusQueryKey,
    useGetSetupWizardStatus,
} from "@/services/hooks/setupWizardController/useGetSetupWizardStatus"
import { useMarkSetupWizardVisited } from "@/services/hooks/setupWizardController/useMarkSetupWizardVisited"
import { useAuthorizeWayland } from "@/services/hooks/hostReadinessController/useAuthorizeWayland"
import { useCancelWayland } from "@/services/hooks/hostReadinessController/useCancelWayland"
import { useRequestMacosPermissions } from "@/services/hooks/hostReadinessController/useRequestMacosPermissions"
import { useQueryOutbound } from "@/services/hooks/settingsController/useQueryOutbound"
import { useUpdateOutbound } from "@/services/hooks/settingsController/useUpdateOutbound"
import { useVerifyConnection } from "@/services/hooks/connectionController/useVerifyConnection"
import { useQuerySettings } from "@/services/hooks/settingsController/useQuerySettings"
import { useUpdateSettings } from "@/services/hooks/settingsController/useUpdateSettings"
import {
    querySecuritySettingsQueryKey,
    useQuerySecuritySettings,
} from "@/services/hooks/securityController/useQuerySecuritySettings"
import { useUpdateSecuritySettings } from "@/services/hooks/securityController/useUpdateSecuritySettings"
import { useQueryAiAgentSettings } from "@/services/hooks/aiModelController/useQueryAiAgentSettings"
import { useUpdateAiAgentSettings } from "@/services/hooks/aiModelController/useUpdateAiAgentSettings"
import { useQueryAiPolicySettings } from "@/services/hooks/aiModelController/useQueryAiPolicySettings"
import { useUpdateAiPolicySettings } from "@/services/hooks/aiModelController/useUpdateAiPolicySettings"
import { useQueryCollectionPolicySettings } from "@/services/hooks/aiModelController/useQueryCollectionPolicySettings"
import { useUpdateCollectionPolicySettings } from "@/services/hooks/aiModelController/useUpdateCollectionPolicySettings"
import {
    getModelProviderQueryKey,
    useGetModelProvider,
} from "@/services/hooks/modelProviderController/useGetModelProvider"
import { useUpdateModelProvider } from "@/services/hooks/modelProviderController/useUpdateModelProvider"
import { useTestModelProvider } from "@/services/hooks/modelProviderController/useTestModelProvider"
import {
    getApprovalModelProviderQueryKey,
    useGetApprovalModelProvider,
} from "@/services/hooks/approvalModelProviderController/useGetApprovalModelProvider"
import { useUpdateApprovalModelProvider } from "@/services/hooks/approvalModelProviderController/useUpdateApprovalModelProvider"
import { useReuseAiGatewayForApproval } from "@/services/hooks/approvalModelProviderController/useReuseAiGatewayForApproval"
import { getTurnInfoQueryKey } from "@/services/hooks/turnController/useGetTurnInfo"
import { useQueryTurnSettings } from "@/services/hooks/turnController/useQueryTurnSettings"
import { useUpdateTurnSettings } from "@/services/hooks/turnController/useUpdateTurnSettings"
import {
    deskErrorCodeEnum,
    type ApprovalModelReuseParams,
    type ConnectionVerifyResult,
    type GetSetupWizardStatusQueryResponse,
    type OutboundPatch,
    type ProviderTestParams,
    type ResponseFormatMode,
} from "@/services/types"
import { errorCodeOf } from "@/lib/desk-error-i18n"

type StepTone = "ready" | "disabled" | "pending"

type SchemeStatus =
    | { kind: "idle" }
    | { kind: "checking" }
    | { kind: "ok"; scheme: string; insecure: boolean }
    | { kind: "error"; message: string }

type MainModelDraft = {
    wire_protocol: string
    base_url: string
    api_key: string
    model: string
    max_context_tokens: number
    supports_image_input: boolean
}

function StatusBadge({ tone, label }: { tone: StepTone; label: string }) {
    return (
        <Badge
            variant={tone === "ready" ? "default" : tone === "disabled" ? "secondary" : "outline"}
        >
            {label}
        </Badge>
    )
}

function newOperationId(): string {
    return (
        globalThis.crypto?.randomUUID?.()
        ?? `portal-${Date.now()}-${Math.random().toString(16).slice(2)}`
    )
}

/**
 * Repeatable post-login setup wizard backed exclusively by live REST endpoints
 * and `config.toml`. No `localStorage`, shadow draft table, or Tauri IPC is used.
 */
export function SetupWizard() {
    const { t } = useTranslation()
    const { toast } = useToast()
    const { confirm, dialog } = useConfirm()
    const queryClient = useQueryClient()

    const serverInfoQuery = useQueryServerInfo()
    const serverInfo = serverInfoQuery.data?.data
    const startupMode = serverInfo?.startup_mode

    const steps = useMemo(() => getSetupWizardSteps(startupMode), [startupMode])
    const [activeStep, setActiveStep] = useState<SetupWizardStepId>(() => steps[0] ?? "summary")

    useEffect(() => {
        if (!steps.includes(activeStep)) {
            setActiveStep(steps[0] ?? "summary")
        }
    }, [steps, activeStep])

    const hasHost = startupMode !== undefined && startupMode !== "signaling"
    const hasAiModels = startupMode !== undefined && startupMode !== "desk-server"
    const hasTurn = startupMode === "default" || startupMode === "signaling"
    const isMac = serverInfo?.background_start != null || serverInfo?.platform === "macos"
    const localPermissionOrigin = isLoopbackHostname(globalThis.location?.hostname ?? "")

    // Mark visited idempotently on mount if still false.
    const statusQuery = useGetSetupWizardStatus()
    const markVisited = useMarkSetupWizardVisited()
    const visitedMarkedRef = useRef(false)
    const status = statusQuery.data?.data

    useEffect(() => {
        if (status && !status.visited && !visitedMarkedRef.current) {
            visitedMarkedRef.current = true
            void markVisited
                .mutateAsync()
                .then(() => {
                    const key = getSetupWizardStatusQueryKey()
                    queryClient.setQueryData<GetSetupWizardStatusQueryResponse>(key, (old) =>
                        old?.data ? { ...old, data: { ...old.data, visited: true } } : old,
                    )
                    void queryClient.invalidateQueries({ queryKey: key })
                })
                .catch(() => {
                    visitedMarkedRef.current = false
                })
        }
    }, [status, markVisited, queryClient])

    // Step 1: host-readiness mutations
    const authorizeWayland = useAuthorizeWayland()
    const cancelWayland = useCancelWayland()
    const requestMacosPermissions = useRequestMacosPermissions()
    const [readinessPending, setReadinessPending] = useState<string | null>(null)

    // Step 2: outbound connection
    const outboundQuery = useQueryOutbound({ query: { enabled: hasHost } })
    const updateOutbound = useUpdateOutbound()
    const verifyConnection = useVerifyConnection()
    const savedOutbound = outboundQuery.data?.data
    const [domain, setDomain] = useState(DEFAULT_MANAGER_DOMAIN)
    const [managerUrl, setManagerUrl] = useState("")
    const [managerToken, setManagerToken] = useState("")
    const [clearManagerToken, setClearManagerToken] = useState(false)
    const [managerEnabled, setManagerEnabled] = useState<boolean>(true)
    const [showAdvancedUrl, setShowAdvancedUrl] = useState(false)
    const [outboundDirty, setOutboundDirty] = useState(false)
    const [schemeStatus, setSchemeStatus] = useState<SchemeStatus>({ kind: "idle" })
    const [verifyMessage, setVerifyMessage] = useState<string | null>(null)
    const [verifyOk, setVerifyOk] = useState<boolean | null>(null)
    const [verifyingManager, setVerifyingManager] = useState(false)
    const probeGenRef = useRef(0)

    const invalidateManagerProbe = useCallback(() => {
        probeGenRef.current += 1
        setSchemeStatus({ kind: "idle" })
        setVerifyMessage(null)
        setVerifyOk(null)
        setVerifyingManager(false)
    }, [])

    useEffect(() => {
        if (!savedOutbound || outboundDirty) return
        setManagerUrl(savedOutbound.manager_url ?? "")
        setManagerToken("")
        setClearManagerToken(false)
        setManagerEnabled(savedOutbound.manager_enabled !== false)
        if (savedOutbound.manager_url) {
            try {
                const parsed = new URL(savedOutbound.manager_url)
                setDomain(parsed.host)
            } catch {
                setDomain(DEFAULT_MANAGER_DOMAIN)
            }
        } else {
            setDomain(DEFAULT_MANAGER_DOMAIN)
        }
    }, [savedOutbound, outboundDirty])

    // Step 3: host security & AI policy
    const securityQuery = useQuerySecuritySettings({ query: { enabled: hasHost } })
    const updateSecurity = useUpdateSecuritySettings()
    const settingsQuery = useQuerySettings({ query: { enabled: hasHost } })
    const updateSettings = useUpdateSettings()
    const aiAgentQuery = useQueryAiAgentSettings({ query: { enabled: hasHost || hasAiModels } })
    const updateAiAgent = useUpdateAiAgentSettings()
    const aiPolicyQuery = useQueryAiPolicySettings({ query: { enabled: hasHost } })
    const updateAiPolicy = useUpdateAiPolicySettings()
    const collectionPolicyQuery = useQueryCollectionPolicySettings({ query: { enabled: hasHost } })
    const updateCollectionPolicy = useUpdateCollectionPolicySettings()

    const securityData = securityQuery.data?.data
    const [securityDraft, setSecurityDraft] = useState<SecurityToggles>({
        allow_remote_control: null,
        allow_clipboard_sync: null,
        allow_system_audio_capture: null,
        allow_private_screen: null,
        allow_whiteboard: null,
        allow_terminal: null,
        allow_file_browse: null,
        allow_file_delete: null,
        allow_file_transfer: null,
    })
    const [securityDirty, setSecurityDirty] = useState(false)

    useEffect(() => {
        if (!securityData || securityDirty) return
        const next = {} as SecurityToggles
        for (const cap of SECURITY_CAPABILITIES) {
            next[cap] = securityData[cap] ?? null
        }
        setSecurityDraft(next)
    }, [securityData, securityDirty])

    // Step 4: AI main model & approval model
    const modelProviderQuery = useGetModelProvider({ query: { enabled: hasAiModels } })
    const updateModelProvider = useUpdateModelProvider()
    const testModelProvider = useTestModelProvider()
    const approvalModelQuery = useGetApprovalModelProvider({ query: { enabled: hasAiModels } })
    const updateApprovalModel = useUpdateApprovalModelProvider()
    const reuseApprovalModel = useReuseAiGatewayForApproval()

    const mainSnapshot = modelProviderQuery.data?.data
    const mainActive = mainSnapshot?.active
    const approvalSnapshot = approvalModelQuery.data?.data
    const approvalActive = approvalSnapshot?.active
    const approvalProfiles = approvalSnapshot?.profiles

    const [modelDraft, setModelDraft] = useState<MainModelDraft>({
        wire_protocol: "open_ai_chat_completions",
        base_url: "",
        api_key: "",
        model: "",
        max_context_tokens: 131072,
        supports_image_input: false,
    })
    const [modelDirty, setModelDirty] = useState(false)
    const [reuseConfirmParams, setReuseConfirmParams] = useState<ApprovalModelReuseParams | null>(
        null,
    )

    useEffect(() => {
        if (!mainActive || modelDirty) return
        setModelDraft({
            wire_protocol: mainActive.wire_protocol || "open_ai_chat_completions",
            base_url: mainActive.base_url ?? "",
            api_key: "",
            model: mainActive.model ?? "",
            max_context_tokens: mainActive.max_context_tokens ?? 131072,
            supports_image_input: mainActive.supports_image_input ?? false,
        })
    }, [mainActive, modelDirty])

    // Step 5: TURN relay
    const turnSettingsQuery = useQueryTurnSettings({ query: { enabled: hasTurn } })
    const updateTurnSettings = useUpdateTurnSettings()

    // Step 6: summary service install dialog
    const [serviceDialogOpen, setServiceDialogOpen] = useState(false)

    // Handlers — Step 1
    const runReadinessAction = async (key: string, action: () => Promise<unknown>) => {
        if (readinessPending) return
        setReadinessPending(key)
        try {
            await action()
            await serverInfoQuery.refetch()
        } catch (error) {
            const code = errorCodeOf(error)
            toast({
                variant: "destructive",
                title: t("pages.hostReadiness.actionFailed"),
                description: t(
                    key.startsWith("wayland")
                        ? waylandPortalReasonKey(code)
                        : "pages.hostReadiness.retryLater",
                ),
            })
        } finally {
            setReadinessPending(null)
        }
    }

    // Handlers — Step 2
    const verifyFailureMessage = (result: ConnectionVerifyResult | null | undefined): string => {
        if (isInsecureTransportRefused(result)) {
            return t("pages.init.manager.insecureTransportRefused")
        }
        return result?.message || t("pages.init.manager.unreachable")
    }

    const resolveDomainScheme = async () => {
        const value = domain.trim()
        if (!value) {
            invalidateManagerProbe()
            return
        }
        if (!DOMAIN_RE.test(value)) {
            probeGenRef.current += 1
            setSchemeStatus({ kind: "error", message: t("pages.init.manager.domainInvalid") })
            return
        }
        const gen = ++probeGenRef.current
        setSchemeStatus({ kind: "checking" })
        try {
            const res = await verifyConnection.mutateAsync({
                data: { target: "manager", input: value },
            })
            if (probeGenRef.current !== gen) return
            const result = res.data
            if (result?.reached && result.resolved_url) {
                setManagerUrl(result.resolved_url)
                setSchemeStatus({
                    kind: "ok",
                    scheme: result.scheme || "wss",
                    insecure: isInsecureConnection(result),
                })
            } else {
                setSchemeStatus({ kind: "error", message: verifyFailureMessage(result) })
            }
        } catch {
            if (probeGenRef.current !== gen) return
            setSchemeStatus({ kind: "error", message: t("pages.init.manager.unreachable") })
        }
    }

    const resolveAdvancedUrl = async () => {
        const value = managerUrl.trim()
        if (!value) {
            invalidateManagerProbe()
            return
        }
        const gen = ++probeGenRef.current
        setSchemeStatus({ kind: "checking" })
        try {
            const res = await verifyConnection.mutateAsync({
                data: { target: "manager", input: value },
            })
            if (probeGenRef.current !== gen) return
            const result = res.data
            if (result?.reached) {
                setSchemeStatus({
                    kind: "ok",
                    scheme: result.scheme || "",
                    insecure: isInsecureConnection(result),
                })
            } else {
                setSchemeStatus({ kind: "error", message: verifyFailureMessage(result) })
            }
        } catch {
            if (probeGenRef.current !== gen) return
            setSchemeStatus({ kind: "error", message: t("pages.init.manager.unreachable") })
        }
    }

    const handleVerifyManager = async () => {
        const effectiveUrl = managerUrl.trim()
        const effectiveTarget = effectiveUrl || domain.trim()
        const typedToken = clearManagerToken ? "" : managerToken.trim()
        if (!effectiveTarget) return

        const canUseSaved =
            !typedToken
            && !clearManagerToken
            && Boolean(savedOutbound?.manager_token_configured)
            && effectiveUrl !== ""
            && effectiveUrl === (savedOutbound?.manager_url ?? "")

        const gen = ++probeGenRef.current
        setVerifyingManager(true)
        setVerifyMessage(null)
        setVerifyOk(null)
        try {
            const res = await verifyConnection.mutateAsync({
                data: canUseSaved && savedOutbound
                    ? { target: "manager", expected_revision: savedOutbound.manager_revision }
                    : { target: "manager", input: effectiveTarget, token: typedToken || undefined },
            })
            if (probeGenRef.current !== gen) return
            const result = res.data
            if (!effectiveUrl && result?.reached && result.resolved_url) {
                setManagerUrl(result.resolved_url)
            }
            const decision = managerNextDecision(result)
            if (decision === "advance") {
                setVerifyOk(true)
                setVerifyMessage(
                    isInsecureConnection(result)
                        ? t("pages.init.manager.insecureWarning")
                        : t("pages.init.manager.verifyOk"),
                )
            } else if (decision === "token") {
                setVerifyOk(false)
                setVerifyMessage(t("pages.init.manager.tokenRejected"))
            } else {
                setVerifyOk(false)
                setVerifyMessage(verifyFailureMessage(result))
            }
        } catch {
            if (probeGenRef.current !== gen) return
            setVerifyOk(false)
            setVerifyMessage(t("pages.init.manager.unreachable"))
        } finally {
            if (probeGenRef.current === gen) setVerifyingManager(false)
        }
    }

    const handleSaveOutbound = async () => {
        if (!savedOutbound) return
        let effectiveUrl: string | null = managerUrl.trim() || null
        if (!effectiveUrl && domain.trim()) {
            const trimmedDomain = domain.trim()
            if (!DOMAIN_RE.test(trimmedDomain)) {
                probeGenRef.current += 1
                setSchemeStatus({ kind: "error", message: t("pages.init.manager.domainInvalid") })
                return
            }
            const gen = ++probeGenRef.current
            setSchemeStatus({ kind: "checking" })
            try {
                const res = await verifyConnection.mutateAsync({
                    data: { target: "manager", input: trimmedDomain },
                })
                if (probeGenRef.current !== gen) return
                const result = res.data
                if (!result?.reached || !result.resolved_url) {
                    const message = verifyFailureMessage(result)
                    setSchemeStatus({ kind: "error", message })
                    toast({
                        variant: "destructive",
                        title: t("pages.system.settings.error"),
                        description: message,
                    })
                    return
                }
                effectiveUrl = result.resolved_url
                setManagerUrl(effectiveUrl)
                setSchemeStatus({
                    kind: "ok",
                    scheme: result.scheme || "wss",
                    insecure: isInsecureConnection(result),
                })
            } catch {
                if (probeGenRef.current !== gen) return
                const message = t("pages.init.manager.unreachable")
                setSchemeStatus({ kind: "error", message })
                toast({
                    variant: "destructive",
                    title: t("pages.system.settings.error"),
                    description: message,
                })
                return
            }
        }
        const savedUrl = savedOutbound.manager_url ?? null
        const typedToken = clearManagerToken ? "" : managerToken.trim()
        const urlChanged = effectiveUrl !== savedUrl
        const tokenProvided = typedToken.length > 0
        const enabledChanged = managerEnabled !== (savedOutbound.manager_enabled !== false)
        if (!urlChanged && !tokenProvided && !clearManagerToken && !enabledChanged) return

        const reuse = Boolean(
            savedOutbound.manager_token_configured && urlChanged && !tokenProvided && !clearManagerToken,
        )
        if (
            reuse
            && !(await confirm({
                title: t("settings.choice.reuse", { url: effectiveUrl || "—" }),
            }))
        ) {
            return
        }
        if (
            savedOutbound.manager_token_configured
            && (tokenProvided || clearManagerToken)
            && !(await confirm({ title: t("settings.choice.replace") }))
        ) {
            return
        }

        const patch: OutboundPatch = {}
        if (urlChanged || tokenProvided || clearManagerToken || enabledChanged) {
            patch.manager = {
                expected_revision: savedOutbound.manager_revision,
                ...(urlChanged ? { url: effectiveUrl } : {}),
                ...(clearManagerToken ? { token: null } : tokenProvided ? { token: typedToken } : {}),
                ...(reuse ? { confirm_reuse: true } : {}),
            }
        }
        if (enabledChanged) {
            patch.manager_enabled = managerEnabled
        }

        try {
            await updateOutbound.mutateAsync({ data: patch })
            setOutboundDirty(false)
            setManagerToken("")
            setClearManagerToken(false)
            await outboundQuery.refetch()
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.system.settings.updateSucceedMessage"),
            })
        } catch (error) {
            if (error instanceof RestResponseError && error.code === deskErrorCodeEnum.REVISION_CONFLICT) {
                setOutboundDirty(false)
                await outboundQuery.refetch()
                toast({
                    variant: "destructive",
                    title: t("pages.system.settings.error"),
                    description: t("pages.setupWizard.outbound.conflict"),
                })
                return
            }
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.system.settings.updateFailedMessage"),
            })
        }
    }

    // Handlers — Step 3
    const handleSaveSecurity = async () => {
        if (!securityData) return
        try {
            await updateSecurity.mutateAsync({
                data: mergeSecurityCapabilities(securityData, securityDraft),
            })
            setSecurityDirty(false)
            await queryClient.invalidateQueries({ queryKey: querySecuritySettingsQueryKey() })
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.system.security.updateSucceedMessage"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.system.security.updateFailedMessage"),
            })
        }
    }

    const handleIndicatorChange = async (checked: boolean) => {
        if (
            !checked
            && !(await confirm({ title: t("pages.system.settings.hostAccessIndicator.confirm") }))
        ) {
            return
        }
        try {
            await updateSettings.mutateAsync({ data: { host_access_indicator_enabled: checked } })
            await settingsQuery.refetch()
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.system.settings.updateSucceedMessage"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.system.settings.updateFailedMessage"),
            })
        }
    }

    const handleAiAgentEnabledChange = async (enabled: boolean) => {
        const current = aiAgentQuery.data?.data
        if (!current) return
        try {
            const response = await updateAiAgent.mutateAsync({
                data: { enabled, expected_revision: current.revision },
            })
            if (!response.success || !response.data) throw new Error(response.message ?? "update failed")
            await aiAgentQuery.refetch()
            toast({
                title: t("pages.system.settings.success"),
                description: t(
                    enabled ? "pages.aiPolicy.aiAgent.enabled" : "pages.aiPolicy.aiAgent.disabled",
                ),
            })
        } catch {
            await aiAgentQuery.refetch()
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.aiPolicy.aiAgent.updateFailed"),
            })
        }
    }

    const handleAiExecChange = async (exec_enabled: boolean) => {
        try {
            await updateAiPolicy.mutateAsync({ data: { exec_enabled } })
            await aiPolicyQuery.refetch()
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.aiPolicy.updateSucceedMessage"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.aiPolicy.updateFailedMessage"),
            })
        }
    }

    const handleCollectionChange = async (patch: { allow_screen?: boolean; allow_logs?: boolean }) => {
        try {
            await updateCollectionPolicy.mutateAsync({ data: patch })
            await collectionPolicyQuery.refetch()
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.collectionPolicy.updateSucceedMessage"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.collectionPolicy.updateFailedMessage"),
            })
        }
    }

    // Handlers — Step 4
    const handleSaveMainModel = async () => {
        if (!mainActive || !mainSnapshot) return
        const typedKey = modelDraft.api_key.trim()
        const protocolChanged = modelDraft.wire_protocol !== mainActive.wire_protocol
        const initialEmpty = !mainActive.wire_protocol || !mainActive.model || !mainActive.base_url
        const validOutputFields = outputLimitFields(modelDraft.wire_protocol)
        const effectiveOutputLimitField =
            !protocolChanged && !initialEmpty && validOutputFields.includes(mainActive.output_limit_field)
                ? mainActive.output_limit_field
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
                    ...(protocolChanged || initialEmpty
                        ? {
                              output_limit_field: effectiveOutputLimitField,
                              reasoning_contract: "conservative",
                              anthropic_prefix_binding: false,
                              request_options: {},
                          }
                        : {}),
                    ...(initialEmpty
                        ? {
                              runtime_max_output_tokens:
                                  mainActive.runtime_max_output_tokens
                                  ?? DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS,
                              response_format: (mainActive.response_format || "json_object") as ResponseFormatMode,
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
            void modelProviderQuery.refetch()
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description:
                    error instanceof Error && error.message
                        ? error.message
                        : t("pages.aiModel.settings.updateFailedMessage"),
            })
        }
    }

    const handleTestMainModel = async () => {
        if (!mainActive || !mainSnapshot) return
        const typedKey = modelDraft.api_key.trim()
        const protocolChanged = modelDraft.wire_protocol !== mainActive.wire_protocol
        const initialEmpty = !mainActive.wire_protocol || !mainActive.model || !mainActive.base_url
        const validOutputFields = outputLimitFields(modelDraft.wire_protocol)
        const effectiveOutputLimitField =
            !protocolChanged && !initialEmpty && validOutputFields.includes(mainActive.output_limit_field)
                ? mainActive.output_limit_field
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
                  runtime_max_output_tokens:
                      mainActive.runtime_max_output_tokens ?? DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS,
                  max_context_tokens: modelDraft.max_context_tokens,
                  response_format: (mainActive.response_format || "json_object") as ResponseFormatMode,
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
                  runtime_max_output_tokens:
                      mainActive.runtime_max_output_tokens ?? DEFAULT_MODEL_RUNTIME_OUTPUT_TOKENS,
                  max_context_tokens: modelDraft.max_context_tokens,
                  response_format: (mainActive.response_format || "json_object") as ResponseFormatMode,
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
            void modelProviderQuery.refetch()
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
            void approvalModelQuery.refetch()
            toast({
                variant: "destructive",
                title: t("pages.approvalModel.saveFailed"),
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
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.approvalModel.reused"),
            })
        } catch {
            void approvalModelQuery.refetch()
            void modelProviderQuery.refetch()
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

    // Handlers — Step 5
    const handleToggleTurn = async (enable_turn: boolean) => {
        try {
            await updateTurnSettings.mutateAsync({ data: { enable_turn } })
            await queryClient.invalidateQueries({ queryKey: getTurnInfoQueryKey() })
            await turnSettingsQuery.refetch()
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.turn.settings.updateSucceedMessage"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.turn.settings.updateFailedMessage"),
            })
        }
    }

    // Compute live status per step from authoritative API responses
    const getStepStatus = (stepId: SetupWizardStepId): { tone: StepTone; label: string } => {
        switch (stepId) {
            case "host-readiness": {
                if (!serverInfo) return { tone: "pending", label: t("pages.setupWizard.status.pending") }
                const macMissing = Boolean(
                    serverInfo.macos_permissions
                    && (
                        !serverInfo.macos_permissions.screen_recording
                        || !serverInfo.macos_permissions.accessibility
                        || !serverInfo.macos_permissions.input_monitoring
                    ),
                )
                const waylandPending = Boolean(
                    serverInfo.wayland_portal
                    && serverInfo.wayland_portal.phase !== "ready"
                    && serverInfo.wayland_portal.phase !== "unsupported",
                )
                if (macMissing || waylandPending) {
                    return { tone: "pending", label: t("pages.setupWizard.status.pending") }
                }
                return { tone: "ready", label: t("pages.setupWizard.status.ready") }
            }
            case "outbound": {
                if (
                    (savedOutbound?.manager_url
                        && savedOutbound.manager_enabled !== false
                        && savedOutbound.manager_token_configured)
                    || Boolean(savedOutbound?.signaling_url)
                ) {
                    return { tone: "ready", label: t("pages.setupWizard.status.ready") }
                }
                if (savedOutbound?.manager_enabled === false) {
                    return { tone: "disabled", label: t("pages.setupWizard.status.disabled") }
                }
                return { tone: "pending", label: t("pages.setupWizard.status.pending") }
            }
            case "host-security": {
                const anyAllowed =
                    securityData
                    && SECURITY_CAPABILITIES.some((cap) => securityData[cap] === true)
                if (anyAllowed) return { tone: "ready", label: t("pages.setupWizard.status.ready") }
                return { tone: "pending", label: t("pages.setupWizard.status.pending") }
            }
            case "ai-models": {
                const agentEnabled = aiAgentQuery.data?.data?.enabled
                if (agentEnabled === false) {
                    return { tone: "disabled", label: t("pages.setupWizard.status.disabled") }
                }
                if (canReuseGatewayForApproval(mainActive)) {
                    return { tone: "ready", label: t("pages.setupWizard.status.ready") }
                }
                return { tone: "pending", label: t("pages.setupWizard.status.pending") }
            }
            case "turn": {
                const turn = turnSettingsQuery.data?.data
                if (turn?.enable_turn === false) {
                    return { tone: "disabled", label: t("pages.setupWizard.status.disabled") }
                }
                if (turn?.enable_turn && (turn.interfaces?.length ?? 0) > 0) {
                    return { tone: "ready", label: t("pages.setupWizard.status.ready") }
                }
                return { tone: "pending", label: t("pages.setupWizard.status.pending") }
            }
            case "summary":
                return { tone: "ready", label: t("pages.setupWizard.status.overview") }
        }
    }

    const activeIndex = steps.indexOf(activeStep)
    const portal = serverInfo?.wayland_portal
    const portalPending = portal?.phase === "preparing" || portal?.phase === "restoring"
    const showWaylandLocalHint = portal
        ? shouldShowWaylandLocalOnlyHint(
              localPermissionOrigin,
              portal.phase,
              portal.input_ready,
              portal.requires_local_action,
          )
        : false

    const macosPermissions = serverInfo?.macos_permissions
    const macosMissing = Boolean(
        macosPermissions
        && (
            !macosPermissions.screen_recording
            || !macosPermissions.accessibility
            || !macosPermissions.input_monitoring
        ),
    )

    const canInstallService = Boolean(
        serverInfo
        && !isMac
        && (serverInfo.startup_mode === "default" || serverInfo.startup_mode === "service-daemon")
        && serverInfo.server_binary_available,
    )

    if (!serverInfo) {
        return (
            <div className="flex h-full items-center justify-center">
                <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
            </div>
        )
    }

    return (
        <div className="w-full mx-auto max-w-4xl space-y-6 px-6 py-6">
            {dialog}
            <div>
                <PageTitle className="text-3xl font-bold tracking-tight">
                    {t("pages.setupWizard.title")}
                </PageTitle>
                <p className="text-muted-foreground">{t("pages.setupWizard.description")}</p>
            </div>

            {/* Step switcher */}
            <div className="flex flex-wrap gap-2">
                {steps.map((stepId, index) => {
                    const stepStatus = getStepStatus(stepId)
                    const isActive = stepId === activeStep
                    return (
                        <Button
                            key={stepId}
                            type="button"
                            size="sm"
                            variant={isActive ? "default" : "outline"}
                            className="h-auto gap-2 py-1.5"
                            onClick={() => setActiveStep(stepId)}
                        >
                            <span className="font-mono text-xs">{index + 1}</span>
                            <span>{t(`pages.setupWizard.step.${stepId}`)}</span>
                            <StatusBadge tone={stepStatus.tone} label={stepStatus.label} />
                        </Button>
                    )
                })}
            </div>

            {/* Step 1: host-readiness (desktop permissions ONLY; service install is in summary) */}
            {activeStep === "host-readiness" && (
                <Card>
                    <CardHeader>
                        <CardTitle>{t("pages.setupWizard.step.host-readiness")}</CardTitle>
                        <CardDescription>
                            {t("pages.setupWizard.hostReadiness.description")}
                        </CardDescription>
                    </CardHeader>
                    <CardContent className="space-y-4">
                        {macosPermissions ? (
                            <div className="space-y-4">
                                {!localPermissionOrigin && macosMissing && (
                                    <Alert>
                                        <AlertTitle>{t("pages.setupWizard.hostReadiness.localOnlyTitle")}</AlertTitle>
                                        <AlertDescription>{t("pages.hostReadiness.localOnly")}</AlertDescription>
                                    </Alert>
                                )}
                                <div className="space-y-2 rounded-lg border p-4">
                                    {(
                                        [
                                            ["screenRecording", macosPermissions.screen_recording],
                                            ["accessibility", macosPermissions.accessibility],
                                            ["inputMonitoring", macosPermissions.input_monitoring],
                                        ] as const
                                    ).map(([key, granted]) => (
                                        <div key={key} className="flex items-center justify-between">
                                            <span className="text-sm font-medium">
                                                {t(`pages.system.settings.macos.permissions.${key}`)}
                                            </span>
                                            <Badge variant={granted ? "default" : "destructive"}>
                                                {t(
                                                    granted
                                                        ? "pages.system.settings.macos.permissions.granted"
                                                        : "pages.system.settings.macos.permissions.notGranted",
                                                )}
                                            </Badge>
                                        </div>
                                    ))}
                                </div>
                                {serverInfo.background_start && (
                                    <div className="flex items-center justify-between rounded-lg border p-4">
                                        <span className="text-sm font-medium">
                                            {t("pages.system.settings.macos.backgroundStart.label")}
                                        </span>
                                        <Badge
                                            variant={
                                                serverInfo.background_start.loaded
                                                    ? "default"
                                                    : serverInfo.background_start.configured
                                                      ? "outline"
                                                      : "secondary"
                                            }
                                        >
                                            {t(
                                                !serverInfo.background_start.configured
                                                    ? "pages.system.settings.macos.backgroundStart.disabled"
                                                    : serverInfo.background_start.loaded
                                                      ? "pages.system.settings.macos.backgroundStart.running"
                                                      : "pages.system.settings.macos.backgroundStart.configuredPending",
                                            )}
                                        </Badge>
                                    </div>
                                )}
                                {localPermissionOrigin && macosMissing && (
                                    <Button
                                        type="button"
                                        disabled={readinessPending !== null}
                                        onClick={() =>
                                            void runReadinessAction("macos", () =>
                                                requestMacosPermissions.mutateAsync(),
                                            )
                                        }
                                    >
                                        {readinessPending === "macos" && (
                                            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                                        )}
                                        {t("pages.system.settings.macos.permissions.request")}
                                    </Button>
                                )}
                            </div>
                        ) : portal ? (
                            <div className="space-y-4">
                                {showWaylandLocalHint && (
                                    <Alert>
                                        <AlertTitle>{t("pages.setupWizard.hostReadiness.localOnlyTitle")}</AlertTitle>
                                        <AlertDescription>{t("pages.hostReadiness.localOnly")}</AlertDescription>
                                    </Alert>
                                )}
                                <div className="rounded-lg border p-4 space-y-2">
                                    <div className="flex items-center justify-between">
                                        <span className="text-sm font-medium">
                                            {t(
                                                portal.phase === "ready"
                                                    ? "pages.hostReadiness.wayland.readyTitle"
                                                    : "pages.hostReadiness.wayland.title",
                                            )}
                                        </span>
                                        <StatusBadge
                                            tone={portal.phase === "ready" ? "ready" : "pending"}
                                            label={portal.phase}
                                        />
                                    </div>
                                    <p className="text-sm text-muted-foreground">
                                        {portalPending
                                            ? t("pages.hostReadiness.wayland.pending")
                                            : portal.phase === "ready"
                                              ? t("pages.hostReadiness.wayland.readyDescription", {
                                                    persistence: portal.persistent_restore
                                                        ? t("pages.hostReadiness.wayland.persistent")
                                                        : t("pages.hostReadiness.wayland.sessionOnly"),
                                                })
                                              : portal.reason_code != null
                                                ? t(waylandPortalReasonKey(portal.reason_code))
                                                : t("pages.hostReadiness.wayland.description")}
                                    </p>
                                    {localPermissionOrigin && (
                                        <div className="flex flex-wrap gap-2 pt-2">
                                            {portalPending && portal.operation_id ? (
                                                <Button
                                                    type="button"
                                                    size="sm"
                                                    variant="outline"
                                                    disabled={readinessPending !== null}
                                                    onClick={() =>
                                                        void runReadinessAction("wayland-cancel", () =>
                                                            cancelWayland.mutateAsync({
                                                                data: {
                                                                    operation_id: portal.operation_id!,
                                                                    generation: portal.generation,
                                                                },
                                                            }),
                                                        )
                                                    }
                                                >
                                                    {t("common.cancel")}
                                                </Button>
                                            ) : portal.phase !== "unsupported" ? (
                                                <>
                                                    {portal.phase === "ready" && !portal.input_ready && (
                                                        <Button
                                                            type="button"
                                                            size="sm"
                                                            disabled={readinessPending !== null}
                                                            onClick={() =>
                                                                void runReadinessAction(
                                                                    "wayland-screen_and_input",
                                                                    () =>
                                                                        authorizeWayland.mutateAsync({
                                                                            data: {
                                                                                operation_id: newOperationId(),
                                                                                target: "screen_and_input",
                                                                            },
                                                                        }),
                                                                )
                                                            }
                                                        >
                                                            {t("pages.hostReadiness.wayland.enableInput")}
                                                        </Button>
                                                    )}
                                                    <Button
                                                        type="button"
                                                        size="sm"
                                                        variant={portal.phase === "ready" ? "outline" : "default"}
                                                        disabled={readinessPending !== null}
                                                        onClick={() => {
                                                            const target =
                                                                portal.phase === "ready"
                                                                    ? portal.input_ready
                                                                        ? "screen_and_input"
                                                                        : "screen_only"
                                                                    : portal.recommended_target
                                                            void runReadinessAction(`wayland-${target}`, () =>
                                                                authorizeWayland.mutateAsync({
                                                                    data: {
                                                                        operation_id: newOperationId(),
                                                                        target,
                                                                    },
                                                                }),
                                                            )
                                                        }}
                                                    >
                                                        {t(
                                                            portal.phase === "ready"
                                                                ? "pages.hostReadiness.wayland.reauthorize"
                                                                : "pages.hostReadiness.wayland.action",
                                                        )}
                                                    </Button>
                                                </>
                                            ) : null}
                                        </div>
                                    )}
                                </div>
                            </div>
                        ) : (
                            <Alert>
                                <CheckCircle2 className="h-4 w-4" />
                                <AlertTitle>{t("pages.setupWizard.hostReadiness.noPromptTitle")}</AlertTitle>
                                <AlertDescription>
                                    {t("pages.setupWizard.hostReadiness.noPromptDesc")}
                                </AlertDescription>
                            </Alert>
                        )}
                        <p className="text-xs text-muted-foreground">
                            {t("pages.setupWizard.hostReadiness.serviceLaterHint")}
                        </p>
                    </CardContent>
                </Card>
            )}

            {/* Step 2: outbound */}
            {activeStep === "outbound" && (
                <div className="space-y-4">
                    <RemoteSignalingLinkBanner />
                    <ManagerLinkBanner />
                    <Card>
                        <CardHeader>
                            <CardTitle>{t("pages.setupWizard.step.outbound")}</CardTitle>
                            <CardDescription>
                                {t("pages.setupWizard.outbound.description")}
                            </CardDescription>
                        </CardHeader>
                        <CardContent className="space-y-4">
                            <div className="flex items-center justify-between rounded-lg border p-4">
                                <div className="space-y-0.5">
                                    <Label htmlFor="wizard-manager-enabled">
                                        {t("pages.deskConnection.managerEnabled")}
                                    </Label>
                                    <p className="text-xs text-muted-foreground">
                                        {t("pages.deskConnection.managerEnabled.description")}
                                    </p>
                                </div>
                                <Switch
                                    id="wizard-manager-enabled"
                                    checked={managerEnabled}
                                    onCheckedChange={(checked) => {
                                        invalidateManagerProbe()
                                        setOutboundDirty(true)
                                        setManagerEnabled(checked)
                                    }}
                                />
                            </div>

                            <div className="space-y-2">
                                <Label htmlFor="wizard-manager-domain">
                                    {t("pages.init.manager.domain")}
                                </Label>
                                <div className="flex gap-2">
                                    <Input
                                        id="wizard-manager-domain"
                                        value={domain}
                                        placeholder={DEFAULT_MANAGER_DOMAIN}
                                        onChange={(e) => {
                                            invalidateManagerProbe()
                                            setOutboundDirty(true)
                                            setDomain(e.target.value)
                                            setManagerUrl("")
                                        }}
                                        onBlur={() => void resolveDomainScheme()}
                                    />
                                    <Button
                                        type="button"
                                        variant="outline"
                                        onClick={() => void resolveDomainScheme()}
                                    >
                                        {t("pages.setupWizard.outbound.resolve")}
                                    </Button>
                                </div>
                                <WizardSchemeHint status={schemeStatus} />
                            </div>

                            <Button
                                type="button"
                                variant="ghost"
                                size="sm"
                                className="h-7 px-2 text-xs"
                                onClick={() => setShowAdvancedUrl((v) => !v)}
                            >
                                <Settings2 className="mr-1 h-3 w-3" />
                                {t("pages.init.manager.advanced")}
                            </Button>
                            <Collapsible open={showAdvancedUrl}>
                                <CollapsibleContent className="space-y-2">
                                    <Label htmlFor="wizard-manager-url">
                                        {t("pages.init.manager.url")}
                                    </Label>
                                    <Input
                                        id="wizard-manager-url"
                                        value={managerUrl}
                                        placeholder="wss://lcxbox.app/api/desk/signaling"
                                        onChange={(e) => {
                                            invalidateManagerProbe()
                                            setOutboundDirty(true)
                                            const nextUrl = e.target.value
                                            setManagerUrl(nextUrl)
                                            if (!nextUrl.trim()) {
                                                setDomain("")
                                            } else {
                                                try {
                                                    setDomain(new URL(nextUrl.trim()).host)
                                                } catch {
                                                    // Keep current domain draft until URL is valid.
                                                }
                                            }
                                        }}
                                        onBlur={() => void resolveAdvancedUrl()}
                                    />
                                    <p className="text-xs text-muted-foreground">
                                        {t("pages.init.manager.url.description")}
                                    </p>
                                </CollapsibleContent>
                            </Collapsible>

                            <div className="space-y-2">
                                <div className="flex items-center justify-between">
                                    <Label htmlFor="wizard-manager-token">
                                        {t("pages.init.manager.token")}
                                    </Label>
                                    {savedOutbound?.manager_token_configured && (
                                        <Badge variant="secondary">
                                            {t("pages.setupWizard.outbound.tokenSaved")}
                                        </Badge>
                                    )}
                                </div>
                                <div className="flex gap-2">
                                    <Input
                                        id="wizard-manager-token"
                                        type="password"
                                        autoComplete="new-password"
                                        value={managerToken}
                                        disabled={clearManagerToken}
                                        placeholder={
                                            savedOutbound?.manager_token_configured
                                                ? t("settings.choice.token")
                                                : t("pages.init.manager.token.placeholder")
                                        }
                                        onChange={(e) => {
                                            invalidateManagerProbe()
                                            setOutboundDirty(true)
                                            setManagerToken(e.target.value)
                                        }}
                                    />
                                    {savedOutbound?.manager_token_configured && (
                                        <Button
                                            type="button"
                                            variant={clearManagerToken ? "destructive" : "outline"}
                                            aria-pressed={clearManagerToken}
                                            onClick={() => {
                                                invalidateManagerProbe()
                                                setOutboundDirty(true)
                                                setClearManagerToken((prev) => {
                                                    const next = !prev
                                                    if (next) setManagerToken("")
                                                    return next
                                                })
                                            }}
                                        >
                                            {t("settings.choice.clear")}
                                        </Button>
                                    )}
                                </div>
                            </div>

                            {verifyMessage && (
                                <p
                                    className={`text-xs ${verifyOk ? "text-green-600" : "text-destructive"}`}
                                >
                                    {verifyMessage}
                                </p>
                            )}

                            <div className="flex flex-wrap items-center justify-between gap-2 pt-2">
                                <div className="flex flex-wrap gap-2">
                                    <Button
                                        type="button"
                                        variant="outline"
                                        size="sm"
                                        onClick={() =>
                                            openExternalUrl(resolveConsoleUrl(managerUrl, domain))
                                        }
                                    >
                                        <ExternalLink className="mr-1 h-3 w-3" />
                                        {t("pages.init.manager.openConsole")}
                                    </Button>
                                    <Button
                                        type="button"
                                        variant="outline"
                                        size="sm"
                                        disabled={
                                            verifyingManager
                                            || (!managerUrl.trim() && !domain.trim())
                                        }
                                        onClick={() => void handleVerifyManager()}
                                    >
                                        {verifyingManager ? (
                                            <Loader2 className="mr-1 h-3 w-3 animate-spin" />
                                        ) : (
                                            <ShieldCheck className="mr-1 h-3 w-3" />
                                        )}
                                        {t("pages.init.manager.verify")}
                                    </Button>
                                    <Button asChild variant="ghost" size="sm">
                                        <Link to="/system/desk-connection">
                                            {t("pages.setupWizard.outbound.openFull")}
                                        </Link>
                                    </Button>
                                </div>
                                <AsyncButton
                                    pending={updateOutbound.isPending}
                                    pendingLabel={t("common.saving")}
                                    disabled={!savedOutbound || !outboundDirty}
                                    onClick={() => void handleSaveOutbound()}
                                >
                                    <Save className="mr-1 h-4 w-4" />
                                    {t("common.save")}
                                </AsyncButton>
                            </div>
                        </CardContent>
                    </Card>
                </div>
            )}

            {/* Step 3: host-security */}
            {activeStep === "host-security" && (
                <div className="space-y-4">
                    <Card>
                        <CardHeader>
                            <div className="flex flex-wrap items-center justify-between gap-2">
                                <div>
                                    <CardTitle>{t("pages.setupWizard.step.host-security")}</CardTitle>
                                    <CardDescription>
                                        {t("pages.setupWizard.hostSecurity.description")}
                                    </CardDescription>
                                </div>
                                <Button
                                    type="button"
                                    variant="outline"
                                    size="sm"
                                    onClick={() => {
                                        const allAllow = {} as SecurityToggles
                                        for (const cap of SECURITY_CAPABILITIES) {
                                            allAllow[cap] = true
                                        }
                                        setSecurityDraft(allAllow)
                                        setSecurityDirty(true)
                                    }}
                                >
                                    {t("pages.setupWizard.hostSecurity.allowAll")}
                                </Button>
                            </div>
                        </CardHeader>
                        <CardContent className="space-y-3">
                            {SECURITY_CAPABILITIES.map((cap) => (
                                <div key={cap} className="flex items-center justify-between gap-4">
                                    <Label htmlFor={`wizard-sec-${cap}`} className="text-sm font-normal">
                                        {t(`pages.init.security.${cap}`)}
                                    </Label>
                                    <SelectField
                                        id={`wizard-sec-${cap}`}
                                        value={
                                            securityDraft[cap] == null
                                                ? "ask"
                                                : securityDraft[cap]
                                                  ? "allow"
                                                  : "deny"
                                        }
                                        onValueChange={(v) => {
                                            setSecurityDraft((prev) => ({
                                                ...prev,
                                                [cap]: v === "ask" ? null : v === "allow",
                                            }))
                                            setSecurityDirty(true)
                                        }}
                                    >
                                        {(["ask", "allow", "deny"] as const).map((choice) => (
                                            <SelectItem key={choice} value={choice}>
                                                {t(`settings.choice.${choice}`)}
                                            </SelectItem>
                                        ))}
                                    </SelectField>
                                </div>
                            ))}
                            <div className="flex flex-wrap items-center justify-between gap-2 pt-3 border-t">
                                <Button asChild variant="ghost" size="sm">
                                    <Link to="/system/security">
                                        {t("pages.setupWizard.hostSecurity.openSecurity")}
                                    </Link>
                                </Button>
                                <AsyncButton
                                    pending={updateSecurity.isPending}
                                    pendingLabel={t("common.saving")}
                                    disabled={!securityData || !securityDirty}
                                    onClick={() => void handleSaveSecurity()}
                                >
                                    <Save className="mr-1 h-4 w-4" />
                                    {t("common.save")}
                                </AsyncButton>
                            </div>
                        </CardContent>
                    </Card>

                    <Card>
                        <CardContent className="space-y-4 pt-6">
                            <div className="flex items-center justify-between gap-4">
                                <div>
                                    <Label htmlFor="wizard-indicator">
                                        {t("pages.init.hostAccessIndicator.label")}
                                    </Label>
                                    <p className="text-xs text-muted-foreground">
                                        {t("pages.init.hostAccessIndicator.description")}
                                    </p>
                                </div>
                                <Switch
                                    id="wizard-indicator"
                                    checked={settingsQuery.data?.data?.host_access_indicator_enabled !== false}
                                    disabled={updateSettings.isPending || !settingsQuery.data?.data}
                                    onCheckedChange={(checked) => void handleIndicatorChange(checked)}
                                />
                            </div>
                            <div className="flex items-center justify-between gap-4 border-t pt-4">
                                <div>
                                    <Label htmlFor="wizard-ai-agent">
                                        {t("pages.aiPolicy.aiAgent.switch")}
                                    </Label>
                                    <p className="text-xs text-muted-foreground">
                                        {t("pages.aiPolicy.aiAgent.switchDescription")}
                                    </p>
                                </div>
                                <Switch
                                    id="wizard-ai-agent"
                                    checked={aiAgentQuery.data?.data?.enabled === true}
                                    disabled={updateAiAgent.isPending || !aiAgentQuery.data?.data}
                                    onCheckedChange={(checked) => void handleAiAgentEnabledChange(checked)}
                                />
                            </div>
                            <div className="flex items-center justify-between gap-4 border-t pt-4">
                                <div>
                                    <Label htmlFor="wizard-ai-exec">
                                        {t("pages.init.aiExec.label")}
                                    </Label>
                                    <p className="text-xs text-muted-foreground">
                                        {t("pages.init.aiExec.description")}
                                    </p>
                                </div>
                                <Switch
                                    id="wizard-ai-exec"
                                    checked={aiPolicyQuery.data?.data?.exec_enabled === true}
                                    disabled={updateAiPolicy.isPending || !aiPolicyQuery.data?.data}
                                    onCheckedChange={(checked) => void handleAiExecChange(checked)}
                                />
                            </div>
                            <div className="flex items-center justify-between gap-4 border-t pt-4">
                                <div>
                                    <Label htmlFor="wizard-collect-screen">
                                        {t("pages.collectionPolicy.allowScreen")}
                                    </Label>
                                    <p className="text-xs text-muted-foreground">
                                        {t("pages.collectionPolicy.allowScreen.description")}
                                    </p>
                                </div>
                                <Switch
                                    id="wizard-collect-screen"
                                    checked={collectionPolicyQuery.data?.data?.allow_screen === true}
                                    disabled={
                                        updateCollectionPolicy.isPending || !collectionPolicyQuery.data?.data
                                    }
                                    onCheckedChange={(allow_screen) =>
                                        void handleCollectionChange({ allow_screen })
                                    }
                                />
                            </div>
                            <div className="flex items-center justify-between gap-4 border-t pt-4">
                                <div>
                                    <Label htmlFor="wizard-collect-logs">
                                        {t("pages.collectionPolicy.allowLogs")}
                                    </Label>
                                    <p className="text-xs text-muted-foreground">
                                        {t("pages.collectionPolicy.allowLogs.description")}
                                    </p>
                                </div>
                                <Switch
                                    id="wizard-collect-logs"
                                    checked={collectionPolicyQuery.data?.data?.allow_logs === true}
                                    disabled={
                                        updateCollectionPolicy.isPending || !collectionPolicyQuery.data?.data
                                    }
                                    onCheckedChange={(allow_logs) =>
                                        void handleCollectionChange({ allow_logs })
                                    }
                                />
                            </div>
                            <div className="flex justify-start border-t pt-3">
                                <Button asChild variant="ghost" size="sm">
                                    <Link to="/system/ai-policy">
                                        {t("pages.setupWizard.hostSecurity.openAiPolicy")}
                                    </Link>
                                </Button>
                            </div>
                        </CardContent>
                    </Card>
                </div>
            )}

            {/* Step 4: ai-models */}
            {activeStep === "ai-models" && (
                <div className="space-y-4">
                    {startupMode === "signaling" && (
                        <Card>
                            <CardHeader>
                                <CardTitle>{t("pages.aiPolicy.aiAgent.title")}</CardTitle>
                                <CardDescription>{t("pages.aiPolicy.aiAgent.description")}</CardDescription>
                            </CardHeader>
                            <CardContent>
                                <div className="flex items-center justify-between gap-6">
                                    <div>
                                        <p className="font-medium">{t("pages.aiPolicy.aiAgent.switch")}</p>
                                        <p className="text-sm text-muted-foreground">
                                            {t("pages.aiPolicy.aiAgent.switchDescription")}
                                        </p>
                                    </div>
                                    <Switch
                                        aria-label={t("pages.aiPolicy.aiAgent.switch")}
                                        checked={aiAgentQuery.data?.data?.enabled === true}
                                        disabled={updateAiAgent.isPending || !aiAgentQuery.data?.data}
                                        onCheckedChange={(checked) => void handleAiAgentEnabledChange(checked)}
                                    />
                                </div>
                            </CardContent>
                        </Card>
                    )}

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
                                            setModelDraft((prev) => ({ ...prev, wire_protocol }))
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
                                <div className="flex items-center justify-between gap-4 rounded-lg border p-4 self-start">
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

                            <div className="flex flex-wrap items-center justify-between gap-2 pt-2 border-t">
                                <div className="flex flex-wrap gap-2">
                                    <Button
                                        type="button"
                                        variant="outline"
                                        size="sm"
                                        disabled={
                                            testModelProvider.isPending
                                            || !mainActive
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
                                    <Button asChild variant="ghost" size="sm">
                                        <Link to="/system/ai-model">
                                            {t("pages.setupWizard.aiModels.openMain")}
                                        </Link>
                                    </Button>
                                </div>
                                <AsyncButton
                                    pending={updateModelProvider.isPending}
                                    pendingLabel={t("common.saving")}
                                    disabled={!mainActive || !modelDirty}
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
                                <Button asChild variant="ghost" size="sm">
                                    <Link to="/system/approval-model">
                                        {t("pages.setupWizard.aiModels.openApproval")}
                                    </Link>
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
                        </CardContent>
                    </Card>
                </div>
            )}

            {/* Step 5: turn */}
            {activeStep === "turn" && (
                <div className="space-y-4">
                    <TurnRuntimeStatus />
                    <Card>
                        <CardHeader>
                            <CardTitle>{t("pages.setupWizard.step.turn")}</CardTitle>
                            <CardDescription>
                                {t("pages.setupWizard.turn.description")}
                            </CardDescription>
                        </CardHeader>
                        <CardContent className="space-y-4">
                            <div className="flex items-center justify-between gap-4 rounded-lg border p-4">
                                <div className="space-y-0.5">
                                    <Label htmlFor="wizard-turn-enabled">
                                        {t("pages.turn.settings.enableTurn")}
                                    </Label>
                                    <p className="text-xs text-muted-foreground">
                                        {t("pages.turn.settings.enableTurn.description")}
                                    </p>
                                </div>
                                <Switch
                                    id="wizard-turn-enabled"
                                    checked={turnSettingsQuery.data?.data?.enable_turn === true}
                                    disabled={
                                        updateTurnSettings.isPending || !turnSettingsQuery.data?.data
                                    }
                                    onCheckedChange={(checked) => void handleToggleTurn(checked)}
                                />
                            </div>
                            <dl className="grid gap-3 rounded-lg border p-4 text-sm sm:grid-cols-2">
                                <div>
                                    <dt className="text-muted-foreground">
                                        {t("pages.turn.settings.realm")}
                                    </dt>
                                    <dd className="font-mono">
                                        {turnSettingsQuery.data?.data?.realm || "-"}
                                    </dd>
                                </div>
                                <div>
                                    <dt className="text-muted-foreground">
                                        {t("pages.turn.settings.interfaces")}
                                    </dt>
                                    <dd>
                                        {turnSettingsQuery.data?.data?.interfaces?.length ?? 0}
                                    </dd>
                                </div>
                            </dl>
                            <p className="text-xs text-muted-foreground">
                                {t("pages.setupWizard.turn.lanHint")}
                            </p>
                            <Button asChild variant="ghost" size="sm">
                                <Link to="/system/turn">
                                    {t("pages.setupWizard.turn.openFull")}
                                </Link>
                            </Button>
                        </CardContent>
                    </Card>
                </div>
            )}

            {/* Step 6: summary (includes OS service install after configs are saved) */}
            {activeStep === "summary" && (
                <div className="space-y-4">
                    <Card>
                        <CardHeader>
                            <CardTitle>{t("pages.setupWizard.step.summary")}</CardTitle>
                            <CardDescription>
                                {t("pages.setupWizard.summary.description")}
                            </CardDescription>
                        </CardHeader>
                        <CardContent className="space-y-3">
                            {steps
                                .filter((stepId) => stepId !== "summary")
                                .map((stepId) => {
                                    const stepStatus = getStepStatus(stepId)
                                    return (
                                        <div
                                            key={stepId}
                                            className="flex items-center justify-between gap-4 rounded-lg border p-3"
                                        >
                                            <div className="flex items-center gap-3">
                                                <span className="text-sm font-medium">
                                                    {t(`pages.setupWizard.step.${stepId}`)}
                                                </span>
                                                <StatusBadge
                                                    tone={stepStatus.tone}
                                                    label={stepStatus.label}
                                                />
                                            </div>
                                            <Button
                                                type="button"
                                                variant="outline"
                                                size="sm"
                                                onClick={() => setActiveStep(stepId)}
                                            >
                                                {t("pages.setupWizard.summary.jump")}
                                            </Button>
                                        </div>
                                    )
                                })}
                        </CardContent>
                    </Card>

                    {canInstallService && (
                        <Card className="border-amber-500/50 bg-amber-500/10 dark:border-amber-500/30">
                            <CardHeader>
                                <CardTitle>
                                    {t(
                                        serverInfo.platform === "linux"
                                            ? "pages.system.settings.serviceManagement.linuxTitle"
                                            : "pages.system.settings.serviceManagement.title",
                                    )}
                                </CardTitle>
                                <CardDescription>
                                    {t(
                                        serverInfo.platform === "linux"
                                            ? "pages.setupWizard.summary.linuxServiceNotice"
                                            : "pages.setupWizard.summary.windowsServiceNotice",
                                    )}
                                </CardDescription>
                            </CardHeader>
                            <CardContent className="flex flex-wrap items-center justify-between gap-4">
                                <p className="text-sm text-muted-foreground">
                                    {serverInfo.service_installed
                                        ? t(
                                              serverInfo.service_running
                                                  ? "pages.system.settings.serviceManagement.installed"
                                                  : "pages.system.settings.serviceManagement.stopped",
                                          )
                                        : t("pages.system.settings.serviceManagement.notInstalled")}
                                </p>
                                {!serverInfo.service_installed && (
                                    serverInfo.platform === "windows" && !serverInfo.is_admin ? (
                                        <Badge variant="destructive">
                                            {t("pages.layout.serviceBanner.needsAdmin")}
                                        </Badge>
                                    ) : (
                                        <Button
                                            type="button"
                                            onClick={() => setServiceDialogOpen(true)}
                                        >
                                            {t("pages.layout.serviceBanner.installButton")}
                                        </Button>
                                    )
                                )}
                            </CardContent>
                        </Card>
                    )}

                    <Card>
                        <CardHeader>
                            <CardTitle>{t("pages.setupWizard.summary.nextActions")}</CardTitle>
                        </CardHeader>
                        <CardContent className="flex flex-wrap gap-2">
                            {startupMode !== "desk-server" && (
                                <>
                                    <Button asChild>
                                        <Link to="/desk/list">{t("menu.desk")}</Link>
                                    </Button>
                                    <Button asChild variant="outline">
                                        <Link to="/ai-agent">{t("pages.aiAgent.title")}</Link>
                                    </Button>
                                </>
                            )}
                            {serverInfo.platform === "windows" && startupMode !== "signaling" && (
                                <Button asChild variant="outline">
                                    <Link to="/system/virtual-display">
                                        {t("menu.settings.virtualDisplay")}
                                    </Link>
                                </Button>
                            )}
                            <Button asChild variant="outline">
                                <Link to="/system/settings">{t("menu.settings.system")}</Link>
                            </Button>
                        </CardContent>
                    </Card>
                </div>
            )}

            {/* Footer step navigation */}
            <div className="flex items-center justify-between pt-2">
                <Button
                    type="button"
                    variant="ghost"
                    disabled={activeIndex <= 0}
                    onClick={() => {
                        if (activeIndex > 0) setActiveStep(steps[activeIndex - 1])
                    }}
                >
                    <ChevronLeft className="mr-1 h-4 w-4" />
                    {t("pages.init.back")}
                </Button>
                <Button
                    type="button"
                    disabled={activeIndex < 0 || activeIndex >= steps.length - 1}
                    onClick={() => {
                        if (activeIndex >= 0 && activeIndex < steps.length - 1) {
                            setActiveStep(steps[activeIndex + 1])
                        }
                    }}
                >
                    {t("pages.init.next")}
                    <ChevronRight className="ml-1 h-4 w-4" />
                </Button>
            </div>

            <ServiceInstallDialog
                open={serviceDialogOpen}
                platform={serverInfo.platform}
                defaultInstallPath={serverInfo.default_install_path ?? ""}
                onCompleted={() => {
                    void serverInfoQuery.refetch()
                }}
                onOpenChange={setServiceDialogOpen}
            />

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

function WizardSchemeHint({ status }: { status: SchemeStatus }) {
    const { t } = useTranslation()
    if (status.kind === "idle") return null
    if (status.kind === "checking") {
        return (
            <p className="flex items-center gap-1 text-xs text-muted-foreground">
                <Loader2 className="h-3 w-3 animate-spin" />
                {t("pages.init.manager.resolving")}
            </p>
        )
    }
    if (status.kind === "ok") {
        return (
            <div className="space-y-1">
                <p className="flex items-center gap-1 text-xs text-green-600">
                    <CheckCircle2 className="h-3 w-3" />
                    {status.scheme
                        ? t("pages.init.manager.resolvedScheme", { scheme: status.scheme })
                        : t("pages.init.manager.reachable")}
                </p>
                {status.insecure && (
                    <p className="flex items-start gap-1 text-xs text-amber-600">
                        <AlertTriangle className="mt-0.5 h-3 w-3 shrink-0" />
                        {t("pages.init.manager.insecureWarning")}
                    </p>
                )}
            </div>
        )
    }
    return (
        <p className="flex items-center gap-1 text-xs text-destructive">
            <XCircle className="h-3 w-3" />
            {status.message}
        </p>
    )
}

export default SetupWizard
