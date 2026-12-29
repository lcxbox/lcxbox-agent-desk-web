import { useEffect, useMemo, useRef, useState } from "react"
import { useQueryClient } from "@tanstack/react-query"
import { useTranslation } from "react-i18next"
import { ChevronLeft, ChevronRight, Loader2 } from "lucide-react"

import { PageTitle } from "@/features/layout/shell-header"
import { useConfirm } from "@/components/confirm-dialog"
import { Button } from "@/components/ui/button"
import { isLoopbackHostname } from "@/features/desk/host-readiness-banners"
import { ServiceInstallDialog } from "@/features/layout/service-install-dialog"
import {
    SECURITY_CAPABILITIES,
    type SetupWizardStepId,
    canReuseGatewayForApproval,
    getSetupWizardSteps,
} from "@/features/settings/setup-wizard-logic"
import { useQueryServerInfo } from "@/services/hooks/systemController/useQueryServerInfo"
import {
    getSetupWizardStatusQueryKey,
    useGetSetupWizardStatus,
} from "@/services/hooks/setupWizardController/useGetSetupWizardStatus"
import { useMarkSetupWizardVisited } from "@/services/hooks/setupWizardController/useMarkSetupWizardVisited"
import { useQueryOutbound } from "@/services/hooks/settingsController/useQueryOutbound"
import { useQuerySettings } from "@/services/hooks/settingsController/useQuerySettings"
import { useQuerySecuritySettings } from "@/services/hooks/securityController/useQuerySecuritySettings"
import { useQueryAiAgentSettings } from "@/services/hooks/aiModelController/useQueryAiAgentSettings"
import { useQueryAiPolicySettings } from "@/services/hooks/aiModelController/useQueryAiPolicySettings"
import { useQueryCollectionPolicySettings } from "@/services/hooks/aiModelController/useQueryCollectionPolicySettings"
import { useGetModelProvider } from "@/services/hooks/modelProviderController/useGetModelProvider"
import { useGetApprovalModelProvider } from "@/services/hooks/approvalModelProviderController/useGetApprovalModelProvider"
import { useQueryTurnSettings } from "@/services/hooks/turnController/useQueryTurnSettings"
import type { GetSetupWizardStatusQueryResponse } from "@/services/types"
import { StatusBadge, type StepTone } from "./setup-wizard/shared"
import { HostReadinessStep } from "./setup-wizard/host-readiness-step"
import { OutboundStep } from "./setup-wizard/outbound-step"
import { HostSecurityStep } from "./setup-wizard/host-security-step"
import { AiModelsStep } from "./setup-wizard/ai-models-step"
import { TurnStep } from "./setup-wizard/turn-step"
import { SummaryStep } from "./setup-wizard/summary-step"

/**
 * Repeatable, self-contained post-login setup wizard backed exclusively by live
 * REST endpoints and `config.toml`. No `localStorage`, shadow draft table, or
 * Tauri IPC is used.
 */
export function SetupWizard() {
    const { t } = useTranslation()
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

    const outboundQuery = useQueryOutbound({ query: { enabled: hasHost } })
    const securityQuery = useQuerySecuritySettings({ query: { enabled: hasHost } })
    const settingsQuery = useQuerySettings({ query: { enabled: hasHost } })
    const aiAgentQuery = useQueryAiAgentSettings({ query: { enabled: hasHost || hasAiModels } })
    const aiPolicyQuery = useQueryAiPolicySettings({ query: { enabled: hasHost } })
    const collectionPolicyQuery = useQueryCollectionPolicySettings({ query: { enabled: hasHost } })
    const modelProviderQuery = useGetModelProvider({ query: { enabled: hasAiModels } })
    const approvalModelQuery = useGetApprovalModelProvider({ query: { enabled: hasAiModels } })
    const turnSettingsQuery = useQueryTurnSettings({ query: { enabled: hasTurn } })

    const [serviceDialogOpen, setServiceDialogOpen] = useState(false)

    const savedOutbound = outboundQuery.data?.data
    const securityData = securityQuery.data?.data
    const mainActive = modelProviderQuery.data?.data?.active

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
        <div className="mx-auto w-full max-w-4xl space-y-6 px-6 py-6">
            {dialog}
            <div>
                <PageTitle className="text-3xl font-bold tracking-tight">
                    {t("pages.setupWizard.title")}
                </PageTitle>
                <p className="text-muted-foreground">{t("pages.setupWizard.description")}</p>
            </div>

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

            {activeStep === "host-readiness" && (
                <HostReadinessStep
                    serverInfo={serverInfo}
                    localPermissionOrigin={localPermissionOrigin}
                    onRefresh={() => serverInfoQuery.refetch()}
                />
            )}

            {activeStep === "outbound" && (
                <OutboundStep
                    savedOutbound={savedOutbound}
                    refetchOutbound={() => outboundQuery.refetch()}
                    confirm={confirm}
                />
            )}

            {activeStep === "host-security" && (
                <HostSecurityStep
                    securityData={securityData}
                    indicatorEnabled={settingsQuery.data?.data?.host_access_indicator_enabled !== false}
                    settingsLoaded={Boolean(settingsQuery.data?.data)}
                    aiAgentData={aiAgentQuery.data?.data}
                    aiPolicyData={aiPolicyQuery.data?.data}
                    collectionData={collectionPolicyQuery.data?.data}
                    refetchSettings={() => settingsQuery.refetch()}
                    refetchAiAgent={() => aiAgentQuery.refetch()}
                    refetchAiPolicy={() => aiPolicyQuery.refetch()}
                    refetchCollection={() => collectionPolicyQuery.refetch()}
                    confirm={confirm}
                />
            )}

            {activeStep === "ai-models" && (
                <AiModelsStep
                    aiAgentData={aiAgentQuery.data?.data}
                    mainSnapshot={modelProviderQuery.data?.data}
                    approvalSnapshot={approvalModelQuery.data?.data}
                    refetchAiAgent={() => aiAgentQuery.refetch()}
                    refetchMainModel={() => modelProviderQuery.refetch()}
                    refetchApprovalModel={() => approvalModelQuery.refetch()}
                />
            )}

            {activeStep === "turn" && (
                <TurnStep
                    turnSettings={turnSettingsQuery.data?.data}
                    refetchTurnSettings={() => turnSettingsQuery.refetch()}
                />
            )}

            {activeStep === "summary" && (
                <SummaryStep
                    steps={steps}
                    serverInfo={serverInfo}
                    startupMode={startupMode}
                    canInstallService={canInstallService}
                    getStepStatus={getStepStatus}
                    onJump={setActiveStep}
                    onOpenServiceDialog={() => setServiceDialogOpen(true)}
                />
            )}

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
        </div>
    )
}

export default SetupWizard
