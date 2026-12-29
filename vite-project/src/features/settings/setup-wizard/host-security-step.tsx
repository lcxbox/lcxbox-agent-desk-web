import { useEffect, useState } from "react"
import { useQueryClient } from "@tanstack/react-query"
import { useTranslation } from "react-i18next"
import { ChevronDown, ChevronUp, Save } from "lucide-react"

import { AsyncButton } from "@/components/async-button"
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
import {
    mapTimeoutFromSelectValue,
    mapTimeoutToSelectValue,
} from "@/features/settings/security-timeout"
import {
    SECURITY_CAPABILITIES,
    mergeSecurityCapabilities,
    type SecurityToggles,
} from "@/features/settings/setup-wizard-logic"
import { useUpdateSettings } from "@/services/hooks/settingsController/useUpdateSettings"
import { querySecuritySettingsQueryKey } from "@/services/hooks/securityController/useQuerySecuritySettings"
import { useUpdateSecuritySettings } from "@/services/hooks/securityController/useUpdateSecuritySettings"
import { queryAiAgentSettingsQueryKey } from "@/services/hooks/aiModelController/useQueryAiAgentSettings"
import { useUpdateAiAgentSettings } from "@/services/hooks/aiModelController/useUpdateAiAgentSettings"
import { useUpdateAiPolicySettings } from "@/services/hooks/aiModelController/useUpdateAiPolicySettings"
import { useUpdateCollectionPolicySettings } from "@/services/hooks/aiModelController/useUpdateCollectionPolicySettings"
import type {
    AiAgentSettings,
    AiExecutionPolicyPublic,
    CollectionPolicySettings,
    SecuritySettings,
} from "@/services/types"

interface HostSecurityStepProps {
    securityData: SecuritySettings | undefined
    indicatorEnabled: boolean
    settingsLoaded: boolean
    aiAgentData: AiAgentSettings | undefined
    aiPolicyData: AiExecutionPolicyPublic | undefined
    collectionData: CollectionPolicySettings | undefined
    refetchSettings: () => Promise<unknown>
    refetchAiAgent: () => Promise<unknown>
    refetchAiPolicy: () => Promise<unknown>
    refetchCollection: () => Promise<unknown>
    confirm: (opts: { title: string; description?: string }) => Promise<boolean>
}

export function HostSecurityStep({
    securityData,
    indicatorEnabled,
    settingsLoaded,
    aiAgentData,
    aiPolicyData,
    collectionData,
    refetchSettings,
    refetchAiAgent,
    refetchAiPolicy,
    refetchCollection,
    confirm,
}: HostSecurityStepProps) {
    const { t } = useTranslation()
    const { toast } = useToast()
    const queryClient = useQueryClient()

    const updateSecurity = useUpdateSecuritySettings()
    const updateSettings = useUpdateSettings()
    const updateAiAgent = useUpdateAiAgentSettings()
    const updateAiPolicy = useUpdateAiPolicySettings()
    const updateCollection = useUpdateCollectionPolicySettings()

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
    const [approvalTimeoutDraft, setApprovalTimeoutDraft] = useState<number | null>(null)
    const [securityDirty, setSecurityDirty] = useState(false)

    const [showAdvancedExec, setShowAdvancedExec] = useState(false)
    const [execPty, setExecPty] = useState(false)
    const [interactiveElevation, setInteractiveElevation] = useState(false)
    const [maxConcurrent, setMaxConcurrent] = useState("4")
    const [maxBackground, setMaxBackground] = useState("4")
    const [maxRuntime, setMaxRuntime] = useState("300")
    const [execDirty, setExecDirty] = useState(false)

    useEffect(() => {
        if (!securityData || securityDirty) return
        const next = {} as SecurityToggles
        for (const cap of SECURITY_CAPABILITIES) {
            next[cap] = securityData[cap] ?? null
        }
        setSecurityDraft(next)
        setApprovalTimeoutDraft(securityData.approval_timeout ?? null)
    }, [securityData, securityDirty])

    useEffect(() => {
        if (!aiPolicyData || execDirty) return
        setExecPty(aiPolicyData.exec_pty_enabled ?? false)
        setInteractiveElevation(aiPolicyData.interactive_elevation_enabled ?? false)
        setMaxConcurrent(String(aiPolicyData.max_concurrent_executions ?? 16))
        setMaxBackground(String(aiPolicyData.max_background_executions ?? 8))
        setMaxRuntime(String(aiPolicyData.max_command_runtime_seconds ?? 1800))
    }, [aiPolicyData, execDirty])

    const handleSaveSecurity = async () => {
        if (!securityData) return
        try {
            await updateSecurity.mutateAsync({
                data: mergeSecurityCapabilities(securityData, {
                    ...securityDraft,
                    approval_timeout: approvalTimeoutDraft,
                }),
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
            await refetchSettings()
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

    const handleAiExecChange = async (exec_enabled: boolean) => {
        try {
            await updateAiPolicy.mutateAsync({ data: { exec_enabled } })
            await refetchAiPolicy()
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

    const handleSaveAdvancedExec = async () => {
        const concurrent = Number(maxConcurrent)
        const background = Number(maxBackground)
        const runtime = Number(maxRuntime)
        if (
            !Number.isInteger(concurrent) || concurrent < 1 || concurrent > 128
            || !Number.isInteger(background) || background < 1 || background > 64
            || !Number.isInteger(runtime) || runtime < 10 || runtime > 7200
        ) {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.setupWizard.hostSecurity.execLimitsInvalid"),
            })
            return
        }
        try {
            await updateAiPolicy.mutateAsync({
                data: {
                    exec_pty_enabled: execPty,
                    interactive_elevation_enabled: execPty ? interactiveElevation : false,
                    max_concurrent_executions: concurrent,
                    max_background_executions: background,
                    max_command_runtime_seconds: runtime,
                },
            })
            setExecDirty(false)
            await refetchAiPolicy()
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
            await updateCollection.mutateAsync({ data: patch })
            await refetchCollection()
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

    const execPtySupported = aiPolicyData?.exec_pty_supported ?? false
    const interactiveElevationSupported = aiPolicyData?.interactive_elevation_supported ?? false

    return (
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

                    <div className="flex items-center justify-between gap-4 border-t pt-3">
                        <Label htmlFor="wizard-approval-timeout" className="text-sm font-normal">
                            {t("security.permission.approvalTimeout")}
                        </Label>
                        <Select
                            value={mapTimeoutToSelectValue(approvalTimeoutDraft)}
                            onValueChange={(val) => {
                                setApprovalTimeoutDraft(mapTimeoutFromSelectValue(val))
                                setSecurityDirty(true)
                            }}
                        >
                            <SelectTrigger id="wizard-approval-timeout" className="w-40">
                                <SelectValue />
                            </SelectTrigger>
                            <SelectContent>
                                <SelectItem value="0">{t("security.timeout.never")}</SelectItem>
                                <SelectItem value="10">10s</SelectItem>
                                <SelectItem value="30">30s</SelectItem>
                                <SelectItem value="60">1m</SelectItem>
                                <SelectItem value="120">2m</SelectItem>
                                <SelectItem value="300">5m</SelectItem>
                            </SelectContent>
                        </Select>
                    </div>

                    <div className="flex justify-end border-t pt-3">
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
                            checked={indicatorEnabled}
                            disabled={updateSettings.isPending || !settingsLoaded}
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
                            checked={aiAgentData?.enabled === true}
                            disabled={updateAiAgent.isPending || !aiAgentData}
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
                            checked={aiPolicyData?.exec_enabled === true}
                            disabled={updateAiPolicy.isPending || !aiPolicyData}
                            onCheckedChange={(checked) => void handleAiExecChange(checked)}
                        />
                    </div>

                    {aiPolicyData?.exec_enabled && (
                        <div className="space-y-3 rounded-lg border p-3">
                            <Button
                                type="button"
                                variant="ghost"
                                size="sm"
                                className="h-7 px-2 text-xs"
                                onClick={() => setShowAdvancedExec((v) => !v)}
                            >
                                {showAdvancedExec ? (
                                    <ChevronUp className="mr-1 h-3 w-3" />
                                ) : (
                                    <ChevronDown className="mr-1 h-3 w-3" />
                                )}
                                {t("pages.setupWizard.hostSecurity.advancedExec")}
                            </Button>
                            <Collapsible open={showAdvancedExec}>
                                <CollapsibleContent className="space-y-3 pt-1">
                                    <div className="flex items-center justify-between gap-4">
                                        <div>
                                            <Label htmlFor="wizard-exec-pty" className="text-sm">
                                                {t("pages.aiPolicy.execPty")}
                                            </Label>
                                            {!execPtySupported && (
                                                <p className="text-xs text-muted-foreground">
                                                    {t("pages.aiPolicy.execPty.unsupported")}
                                                </p>
                                            )}
                                        </div>
                                        <Switch
                                            id="wizard-exec-pty"
                                            checked={execPty}
                                            disabled={!execPtySupported}
                                            onCheckedChange={(checked) => {
                                                setExecPty(checked)
                                                if (!checked) setInteractiveElevation(false)
                                                setExecDirty(true)
                                            }}
                                        />
                                    </div>
                                    <div className="flex items-center justify-between gap-4">
                                        <div>
                                            <Label htmlFor="wizard-exec-elev" className="text-sm">
                                                {t("pages.aiPolicy.interactiveElevation")}
                                            </Label>
                                            {!interactiveElevationSupported && (
                                                <p className="text-xs text-muted-foreground">
                                                    {t("pages.aiPolicy.interactiveElevation.unsupported")}
                                                </p>
                                            )}
                                        </div>
                                        <Switch
                                            id="wizard-exec-elev"
                                            checked={interactiveElevation}
                                            disabled={!interactiveElevationSupported || !execPty}
                                            onCheckedChange={(checked) => {
                                                setInteractiveElevation(checked)
                                                setExecDirty(true)
                                            }}
                                        />
                                    </div>
                                    <div className="grid gap-3 sm:grid-cols-3">
                                        <div className="space-y-1">
                                            <Label htmlFor="wizard-exec-conc" className="text-xs">
                                                {t("pages.aiPolicy.maxConcurrentExecutions")}
                                            </Label>
                                            <Input
                                                id="wizard-exec-conc"
                                                inputMode="numeric"
                                                value={maxConcurrent}
                                                onChange={(e) => {
                                                    setMaxConcurrent(e.target.value)
                                                    setExecDirty(true)
                                                }}
                                            />
                                        </div>
                                        <div className="space-y-1">
                                            <Label htmlFor="wizard-exec-bg" className="text-xs">
                                                {t("pages.aiPolicy.maxBackgroundExecutions")}
                                            </Label>
                                            <Input
                                                id="wizard-exec-bg"
                                                inputMode="numeric"
                                                value={maxBackground}
                                                onChange={(e) => {
                                                    setMaxBackground(e.target.value)
                                                    setExecDirty(true)
                                                }}
                                            />
                                        </div>
                                        <div className="space-y-1">
                                            <Label htmlFor="wizard-exec-timeout" className="text-xs">
                                                {t("pages.aiPolicy.maxCommandRuntime")}
                                            </Label>
                                            <Input
                                                id="wizard-exec-timeout"
                                                inputMode="numeric"
                                                value={maxRuntime}
                                                onChange={(e) => {
                                                    setMaxRuntime(e.target.value)
                                                    setExecDirty(true)
                                                }}
                                            />
                                        </div>
                                    </div>
                                    <div className="flex justify-end">
                                        <AsyncButton
                                            size="sm"
                                            pending={updateAiPolicy.isPending}
                                            pendingLabel={t("common.saving")}
                                            disabled={!execDirty}
                                            onClick={() => void handleSaveAdvancedExec()}
                                        >
                                            <Save className="mr-1 h-4 w-4" />
                                            {t("common.save")}
                                        </AsyncButton>
                                    </div>
                                </CollapsibleContent>
                            </Collapsible>
                        </div>
                    )}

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
                            checked={collectionData?.allow_screen === true}
                            disabled={updateCollection.isPending || !collectionData}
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
                            checked={collectionData?.allow_logs === true}
                            disabled={updateCollection.isPending || !collectionData}
                            onCheckedChange={(allow_logs) =>
                                void handleCollectionChange({ allow_logs })
                            }
                        />
                    </div>
                </CardContent>
            </Card>
        </div>
    )
}
