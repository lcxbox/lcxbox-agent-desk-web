import { useSettingsDraft } from "@/features/flags/settings-drafts"
import { markSaved } from "./settings-payload"
import { useEffect } from "react"
import { useForm } from "react-hook-form"
import { zodResolver } from "@hookform/resolvers/zod"
import * as z from "zod"
import { useTranslation } from "react-i18next"
import { Loader2, Save } from "lucide-react"

import { useQueryServerInfo } from "@/services/hooks/systemController/useQueryServerInfo"
import { useQueryAiPolicySettings } from "@/services/hooks/aiModelController/useQueryAiPolicySettings"
import { useUpdateAiPolicySettings } from "@/services/hooks/aiModelController/useUpdateAiPolicySettings"
import { useQueryCollectionPolicySettings } from "@/services/hooks/aiModelController/useQueryCollectionPolicySettings"
import { useUpdateCollectionPolicySettings } from "@/services/hooks/aiModelController/useUpdateCollectionPolicySettings"
import { useQueryAiAgentSettings } from "@/services/hooks/aiModelController/useQueryAiAgentSettings"
import { useUpdateAiAgentSettings } from "@/services/hooks/aiModelController/useUpdateAiAgentSettings"
import { useRevokeExecSandboxLabels } from "@/services/hooks/aiModelController/useRevokeExecSandboxLabels"
import type { AiExecutionPolicyUpdate, CollectionPolicySettingsUpdate } from "@/services/types"

import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Form, FormControl, FormDescription, FormField, FormItem, FormLabel, FormMessage } from "@/components/ui/form"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { useConfirm } from "@/components/confirm-dialog"
import { useToast } from "@/hooks/use-toast"
import { FileRecoverySettings } from './file-recovery-settings';
import { ComputerUseApplicationPolicySettings } from './computer-use-application-policy';
import { ComputerUseCommunicationPolicySettings } from './computer-use-communication-policy';
import { ComputerUseSwitchesSettings } from './computer-use-switches';

import { PageTitle } from '@/features/layout/shell-header';
const MIN_CONCURRENT_EXECUTIONS = 1
const MAX_CONCURRENT_EXECUTIONS = 128
const DEFAULT_CONCURRENT_EXECUTIONS = 16
const MIN_BACKGROUND_EXECUTIONS = 1
const MAX_BACKGROUND_EXECUTIONS = 64
const DEFAULT_BACKGROUND_EXECUTIONS = 8
const MIN_COMMAND_RUNTIME_SECONDS = 10
const MAX_COMMAND_RUNTIME_SECONDS = 7200
const DEFAULT_COMMAND_RUNTIME_SECONDS = 1800
const MIN_LABEL_IDLE_MINUTES = 5
const MAX_LABEL_IDLE_MINUTES = 1440
const DEFAULT_LABEL_IDLE_MINUTES = 30

const policySchema = z.object({
    exec_enabled: z.boolean(),
    max_concurrent_executions: z
        .number()
        .int()
        .min(MIN_CONCURRENT_EXECUTIONS)
        .max(MAX_CONCURRENT_EXECUTIONS),
    max_background_executions: z
        .number()
        .int()
        .min(MIN_BACKGROUND_EXECUTIONS)
        .max(MAX_BACKGROUND_EXECUTIONS),
    max_command_runtime_seconds: z
        .number()
        .int()
        .min(MIN_COMMAND_RUNTIME_SECONDS)
        .max(MAX_COMMAND_RUNTIME_SECONDS),
    exec_pty_enabled: z.boolean(),
    interactive_elevation_enabled: z.boolean(),
    windows_sandbox_label_idle_minutes: z
        .number()
        .int()
        .min(MIN_LABEL_IDLE_MINUTES)
        .max(MAX_LABEL_IDLE_MINUTES),
    allow_secrets_over_lan_plain_ws: z.boolean(),
})

type PolicyFormValues = z.infer<typeof policySchema>

const collectionPolicySchema = z.object({
    allow_screen: z.boolean(),
    allow_logs: z.boolean(),
})

type CollectionPolicyFormValues = z.infer<typeof collectionPolicySchema>

export function AiPolicySettings() {
    const mode = useQueryServerInfo().data?.data?.startup_mode
    if (!mode) return null
    if (mode === "signaling") return <AgentSwitch />
    return <HostAiPolicy />
}

function AgentSwitch() {
    const { t } = useTranslation()
    const { toast } = useToast()
    const agentSettings = useQueryAiAgentSettings()
    const agentSettingsMutation = useUpdateAiAgentSettings()

    const onAgentEnabledChange = async (enabled: boolean) => {
        const current = agentSettings.data?.data
        if (!current) return
        try {
            const response = await agentSettingsMutation.mutateAsync({
                data: { enabled, expected_revision: current.revision },
            })
            if (!response.success || !response.data) throw new Error(response.message ?? "update failed")
            await agentSettings.refetch()
            toast({
                title: t("pages.system.settings.success"),
                description: t(enabled
                    ? "pages.aiPolicy.aiAgent.enabled"
                    : "pages.aiPolicy.aiAgent.disabled"),
            })
        } catch {
            await agentSettings.refetch()
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.aiPolicy.aiAgent.updateFailed"),
            })
        }
    }

    if (agentSettings.isLoading) return <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
    return (
        <Card className="mb-6">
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
                        data-setting-key="ai_agent.enabled"
                        checked={agentSettings.data?.data?.enabled === true}
                        disabled={!agentSettings.data?.data || agentSettingsMutation.isPending}
                        onCheckedChange={(checked) => void onAgentEnabledChange(checked)}
                        aria-label={t("pages.aiPolicy.aiAgent.switch")}
                    />
                </div>
            </CardContent>
        </Card>
    )
}

function HostAiPolicy() {
    const { t } = useTranslation()
    const { toast } = useToast()

    // Both policies are enforced by the Desk Server on this device. A central
    // grant cannot override them.
    const { data: policyResponse, isLoading: isPolicyLoading, isFetching: refreshingPolicy, refetch: refetchPolicy } = useQueryAiPolicySettings()
    const { mutateAsync: updatePolicy, isPending: isPolicyUpdating } = useUpdateAiPolicySettings()
    const { data: collectionResponse, isLoading: isCollectionLoading, isFetching: refreshingCollection, refetch: refetchCollection } = useQueryCollectionPolicySettings()
    const { mutateAsync: updateCollection, isPending: isCollectionUpdating } = useUpdateCollectionPolicySettings()
    const revokeLabels = useRevokeExecSandboxLabels()
    const { confirm, dialog: confirmDialog } = useConfirm()

    const policyForm = useForm<PolicyFormValues>({
        resolver: zodResolver(policySchema),
        defaultValues: {
            exec_enabled: false,
            max_concurrent_executions: DEFAULT_CONCURRENT_EXECUTIONS,
            max_background_executions: DEFAULT_BACKGROUND_EXECUTIONS,
            max_command_runtime_seconds: DEFAULT_COMMAND_RUNTIME_SECONDS,
            exec_pty_enabled: true,
            interactive_elevation_enabled: false,
            windows_sandbox_label_idle_minutes: DEFAULT_LABEL_IDLE_MINUTES,
            allow_secrets_over_lan_plain_ws: false,
        },
    })
    const collectionForm = useForm<CollectionPolicyFormValues>({
        resolver: zodResolver(collectionPolicySchema),
        defaultValues: { allow_screen: true, allow_logs: false },
    })

    useSettingsDraft(policyForm.formState.isDirty)
    useSettingsDraft(collectionForm.formState.isDirty)
    useEffect(() => {
        if (policyResponse?.data && !isPolicyLoading && !policyForm.formState.isDirty) {
            policyForm.reset({
                exec_enabled: policyResponse.data.exec_enabled ?? false,
                max_concurrent_executions:
                    policyResponse.data.max_concurrent_executions ?? DEFAULT_CONCURRENT_EXECUTIONS,
                max_background_executions:
                    policyResponse.data.max_background_executions ?? DEFAULT_BACKGROUND_EXECUTIONS,
                max_command_runtime_seconds:
                    policyResponse.data.max_command_runtime_seconds ?? DEFAULT_COMMAND_RUNTIME_SECONDS,
                exec_pty_enabled: policyResponse.data.exec_pty_enabled ?? true,
                interactive_elevation_enabled:
                    policyResponse.data.interactive_elevation_enabled ?? false,
                windows_sandbox_label_idle_minutes:
                    policyResponse.data.windows_sandbox_label_idle_minutes ?? DEFAULT_LABEL_IDLE_MINUTES,
                allow_secrets_over_lan_plain_ws: policyResponse.data.allow_secrets_over_lan_plain_ws ?? false,
            })
        }
    }, [policyResponse?.data, isPolicyLoading, policyForm])

    useEffect(() => {
        if (collectionResponse?.data && !isCollectionLoading && !collectionForm.formState.isDirty) {
            collectionForm.reset({
                allow_screen: collectionResponse.data.allow_screen ?? true,
                allow_logs: collectionResponse.data.allow_logs ?? false,
            })
        }
    }, [collectionResponse?.data, isCollectionLoading, collectionForm])

    const labelIdleSupported = policyResponse?.data?.windows_sandbox_label_idle_supported ?? false

    const onSubmitPolicy = async (values: PolicyFormValues) => {
        let saved = false
        const payload: AiExecutionPolicyUpdate = {
            exec_enabled: values.exec_enabled,
            max_concurrent_executions: values.max_concurrent_executions,
            max_background_executions: values.max_background_executions,
            max_command_runtime_seconds: values.max_command_runtime_seconds,
            exec_pty_enabled: values.exec_pty_enabled,
            interactive_elevation_enabled: values.interactive_elevation_enabled,
            // Only a Windows host uses it; elsewhere the stored value is left alone.
            windows_sandbox_label_idle_minutes: labelIdleSupported
                ? values.windows_sandbox_label_idle_minutes
                : undefined,
            allow_secrets_over_lan_plain_ws: values.allow_secrets_over_lan_plain_ws,
        }
        // The device reconnects the upstream links the switch affects.
        const lanSecretsChanged = values.allow_secrets_over_lan_plain_ws
            !== (policyResponse?.data?.allow_secrets_over_lan_plain_ws ?? false)
        try {
            await updatePolicy({ data: payload })
            markSaved(policyForm, values)
            saved = true
            await refetchPolicy({ throwOnError: true })
            toast({
                title: t("pages.system.settings.success"),
                description: t(!lanSecretsChanged ? "pages.aiPolicy.updateSucceedMessage"
                    : values.allow_secrets_over_lan_plain_ws ? "pages.aiPolicy.lanSecrets.enabledReconnecting"
                        : "pages.aiPolicy.lanSecrets.disabledReconnecting"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t(saved ? "pages.system.settings.savedButRefreshFailedMessage" : "pages.aiPolicy.updateFailedMessage"),
            })
        }
    }

    const onSubmitCollection = async (values: CollectionPolicyFormValues) => {
        let saved = false
        const payload: CollectionPolicySettingsUpdate = {
            allow_screen: values.allow_screen,
            allow_logs: values.allow_logs,
        }
        try {
            await updateCollection({ data: payload })
            markSaved(collectionForm, values)
            saved = true
            await refetchCollection({ throwOnError: true })
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.collectionPolicy.updateSucceedMessage"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t(saved ? "pages.system.settings.savedButRefreshFailedMessage" : "pages.collectionPolicy.updateFailedMessage"),
            })
        }
    }

    const onRevokeSandboxLabels = async () => {
        try {
            const response = await revokeLabels.mutateAsync()
            if (!response.success || !response.data) throw new Error(response.message ?? "revoke failed")
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.aiPolicy.revokeSandboxLabels.done", {
                    revoked: response.data.revoked,
                    inUse: response.data.in_use,
                }),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.aiPolicy.revokeSandboxLabels.failed"),
            })
        }
    }

    if (isPolicyLoading || isCollectionLoading) {
        return (
            <div className="flex h-full items-center justify-center">
                <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
            </div>
        )
    }

    const execPtySupported = policyResponse?.data?.exec_pty_supported ?? false
    const interactiveElevationSupported =
        policyResponse?.data?.interactive_elevation_supported ?? false
    const execPtyEnabled = policyForm.watch("exec_pty_enabled")

    return (
        <div className="w-full mx-auto max-w-4xl px-6 py-6">
            <div className="mb-8">
                <PageTitle className="text-3xl font-bold tracking-tight">{t("pages.aiPolicy.settings.title")}</PageTitle>
                <p className="text-muted-foreground">
                    {t("pages.aiPolicy.settings.description")}
                </p>
            </div>

            <AgentSwitch />
            <ComputerUseSwitchesSettings />
            <ComputerUseCommunicationPolicySettings />
            <ComputerUseApplicationPolicySettings />
            <FileRecoverySettings />
            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.aiPolicy.title")}</CardTitle>
                    <CardDescription>{t("pages.aiPolicy.description")}</CardDescription>
                </CardHeader>
                <CardContent>
                    <Form {...policyForm}>
                        <form onSubmit={policyForm.handleSubmit(onSubmitPolicy)} className="space-y-4">
                            <FormField
                                control={policyForm.control}
                                name="exec_enabled"
                                render={({ field }) => (
                                    <FormItem className="flex flex-row items-center justify-between rounded-lg border p-3 shadow-sm">
                                        <div className="space-y-0.5">
                                            <FormLabel>{t("pages.aiPolicy.execEnabled")}</FormLabel>
                                            <FormDescription>
                                                {t("pages.aiPolicy.execEnabled.description")}
                                            </FormDescription>
                                        </div>
                                        <FormControl>
                                            <Switch
                                                aria-label={t("pages.aiPolicy.execEnabled")}
                                                checked={field.value}
                                                onCheckedChange={field.onChange}
                                            />
                                        </FormControl>
                                    </FormItem>
                                )}
                            />
                            <FormField
                                control={policyForm.control}
                                name="max_concurrent_executions"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>{t("pages.aiPolicy.maxConcurrentExecutions")}</FormLabel>
                                        <FormControl>
                                            <Input
                                                type="number"
                                                min={MIN_CONCURRENT_EXECUTIONS}
                                                max={MAX_CONCURRENT_EXECUTIONS}
                                                name={field.name}
                                                ref={field.ref}
                                                onBlur={field.onBlur}
                                                value={field.value}
                                                onChange={(e) =>
                                                    field.onChange(
                                                        e.target.value === ""
                                                            ? Number.NaN
                                                            : e.target.valueAsNumber,
                                                    )
                                                }
                                            />
                                        </FormControl>
                                        <FormDescription>
                                            {t("pages.aiPolicy.maxConcurrentExecutions.description")}
                                        </FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />
                            <FormField
                                control={policyForm.control}
                                name="max_background_executions"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>{t("pages.aiPolicy.maxBackgroundExecutions")}</FormLabel>
                                        <FormControl>
                                            <Input
                                                type="number"
                                                min={MIN_BACKGROUND_EXECUTIONS}
                                                max={MAX_BACKGROUND_EXECUTIONS}
                                                name={field.name}
                                                ref={field.ref}
                                                onBlur={field.onBlur}
                                                value={field.value}
                                                onChange={(e) =>
                                                    field.onChange(
                                                        e.target.value === ""
                                                            ? Number.NaN
                                                            : e.target.valueAsNumber,
                                                    )
                                                }
                                            />
                                        </FormControl>
                                        <FormDescription>
                                            {t("pages.aiPolicy.maxBackgroundExecutions.description")}
                                        </FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />
                            <FormField
                                control={policyForm.control}
                                name="max_command_runtime_seconds"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>{t("pages.aiPolicy.maxCommandRuntime")}</FormLabel>
                                        <FormControl>
                                            <Input
                                                type="number"
                                                min={MIN_COMMAND_RUNTIME_SECONDS}
                                                max={MAX_COMMAND_RUNTIME_SECONDS}
                                                name={field.name}
                                                ref={field.ref}
                                                onBlur={field.onBlur}
                                                value={field.value}
                                                onChange={(e) =>
                                                    field.onChange(
                                                        e.target.value === ""
                                                            ? Number.NaN
                                                            : e.target.valueAsNumber,
                                                    )
                                                }
                                            />
                                        </FormControl>
                                        <FormDescription>
                                            {t("pages.aiPolicy.maxCommandRuntime.description")}
                                        </FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />
                            {labelIdleSupported && <FormField
                                control={policyForm.control}
                                name="windows_sandbox_label_idle_minutes"
                                render={({ field }) => (
                                    <FormItem>
                                        <FormLabel>{t("pages.aiPolicy.windowsSandboxLabelIdle")}</FormLabel>
                                        <FormControl>
                                            <Input
                                                type="number"
                                                min={MIN_LABEL_IDLE_MINUTES}
                                                max={MAX_LABEL_IDLE_MINUTES}
                                                name={field.name}
                                                ref={field.ref}
                                                onBlur={field.onBlur}
                                                value={field.value}
                                                onChange={(e) =>
                                                    field.onChange(
                                                        e.target.value === ""
                                                            ? Number.NaN
                                                            : e.target.valueAsNumber,
                                                    )
                                                }
                                            />
                                        </FormControl>
                                        <FormDescription>
                                            {t("pages.aiPolicy.windowsSandboxLabelIdle.description")}
                                        </FormDescription>
                                        <FormMessage />
                                    </FormItem>
                                )}
                            />}
                            {labelIdleSupported && <div className="flex flex-row items-center justify-between gap-6 rounded-lg border p-3 shadow-sm">
                                <div className="space-y-0.5">
                                    <p className="text-sm font-medium">{t("pages.aiPolicy.revokeSandboxLabels")}</p>
                                    <p className="text-sm text-muted-foreground">
                                        {t("pages.aiPolicy.revokeSandboxLabels.description")}
                                    </p>
                                </div>
                                <Button
                                    type="button"
                                    variant="outline"
                                    disabled={revokeLabels.isPending}
                                    onClick={() => void onRevokeSandboxLabels()}
                                >
                                    {revokeLabels.isPending && <Loader2 className="mr-2 h-4 w-4 animate-spin" />}
                                    {t("pages.aiPolicy.revokeSandboxLabels.action")}
                                </Button>
                            </div>}
                            <FormField
                                control={policyForm.control}
                                name="exec_pty_enabled"
                                render={({ field }) => (
                                    <FormItem className="flex flex-row items-center justify-between rounded-lg border p-3 shadow-sm">
                                        <div className="space-y-0.5">
                                            <FormLabel>{t("pages.aiPolicy.execPty")}</FormLabel>
                                            <FormDescription>
                                                {execPtySupported
                                                    ? t("pages.aiPolicy.execPty.description")
                                                    : t("pages.aiPolicy.execPty.unsupported")}
                                            </FormDescription>
                                        </div>
                                        <FormControl>
                                            <Switch
                                                aria-label={t("pages.aiPolicy.execPty")}
                                                checked={field.value}
                                                disabled={!execPtySupported}
                                                onCheckedChange={(checked) => {
                                                    field.onChange(checked)
                                                    if (!checked) {
                                                        policyForm.setValue(
                                                            "interactive_elevation_enabled",
                                                            false,
                                                            { shouldDirty: true, shouldValidate: true },
                                                        )
                                                    }
                                                }}
                                            />
                                        </FormControl>
                                    </FormItem>
                                )}
                            />
                            <FormField
                                control={policyForm.control}
                                name="interactive_elevation_enabled"
                                render={({ field }) => (
                                    <FormItem className="flex flex-row items-center justify-between rounded-lg border p-3 shadow-sm">
                                        <div className="space-y-0.5">
                                            <FormLabel>{t("pages.aiPolicy.interactiveElevation")}</FormLabel>
                                            <FormDescription>
                                                {interactiveElevationSupported
                                                    ? t("pages.aiPolicy.interactiveElevation.description")
                                                    : t("pages.aiPolicy.interactiveElevation.unsupported")}
                                            </FormDescription>
                                        </div>
                                        <FormControl>
                                            <Switch
                                                aria-label={t("pages.aiPolicy.interactiveElevation")}
                                                checked={field.value}
                                                disabled={!execPtyEnabled || !interactiveElevationSupported}
                                                onCheckedChange={field.onChange}
                                            />
                                        </FormControl>
                                    </FormItem>
                                )}
                            />
                            <FormField
                                control={policyForm.control}
                                name="allow_secrets_over_lan_plain_ws"
                                render={({ field }) => (
                                    <FormItem className="flex flex-row items-center justify-between rounded-lg border p-3 shadow-sm">
                                        <div className="space-y-0.5">
                                            <FormLabel>{t("pages.aiPolicy.lanSecrets")}</FormLabel>
                                            <FormDescription>{t("pages.aiPolicy.lanSecrets.description")}</FormDescription>
                                        </div>
                                        <FormControl>
                                            <Switch
                                                aria-label={t("pages.aiPolicy.lanSecrets")}
                                                checked={field.value}
                                                onCheckedChange={async (checked) => {
                                                    // Turning it on widens where secret values may travel: confirm the risk first.
                                                    if (checked && !await confirm({
                                                        title: t("pages.aiPolicy.lanSecrets.confirmTitle"),
                                                        description: t("pages.aiPolicy.lanSecrets.confirmDescription"),
                                                        confirmLabel: t("pages.aiPolicy.lanSecrets.confirm"),
                                                        destructive: true,
                                                    })) return
                                                    field.onChange(checked)
                                                }}
                                            />
                                        </FormControl>
                                    </FormItem>
                                )}
                            />
                            {confirmDialog}
                            <div className="flex justify-end">
                                <Button type="submit" disabled={isPolicyUpdating || refreshingPolicy || policyForm.formState.isSubmitting}>
                                    {isPolicyUpdating || refreshingPolicy || policyForm.formState.isSubmitting ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <Save className="mr-2 h-4 w-4" />}
                                    {t("pages.system.settings.save")}
                                </Button>
                            </div>
                        </form>
                    </Form>
                </CardContent>
            </Card>

            <Card className="mt-6">
                <CardHeader>
                    <CardTitle>{t("pages.collectionPolicy.title")}</CardTitle>
                    <CardDescription>{t("pages.collectionPolicy.description")}</CardDescription>
                </CardHeader>
                <CardContent>
                    <Form {...collectionForm}>
                        <form onSubmit={collectionForm.handleSubmit(onSubmitCollection)} className="space-y-4">
                            <FormField
                                control={collectionForm.control}
                                name="allow_logs"
                                render={({ field }) => (
                                    <FormItem className="flex flex-row items-center justify-between rounded-lg border p-3 shadow-sm">
                                        <div className="space-y-0.5">
                                            <FormLabel>{t("pages.collectionPolicy.allowLogs")}</FormLabel>
                                            <FormDescription>
                                                {t("pages.collectionPolicy.allowLogs.description")}
                                            </FormDescription>
                                        </div>
                                        <FormControl>
                                            <Switch checked={field.value} onCheckedChange={field.onChange} />
                                        </FormControl>
                                    </FormItem>
                                )}
                            />
                            <FormField
                                control={collectionForm.control}
                                name="allow_screen"
                                render={({ field }) => (
                                    <FormItem className="flex flex-row items-center justify-between rounded-lg border p-3 shadow-sm">
                                        <div className="space-y-0.5">
                                            <FormLabel>{t("pages.collectionPolicy.allowScreen")}</FormLabel>
                                            <FormDescription>
                                                {t("pages.collectionPolicy.allowScreen.description")}
                                            </FormDescription>
                                        </div>
                                        <FormControl>
                                            <Switch checked={field.value} onCheckedChange={field.onChange} />
                                        </FormControl>
                                    </FormItem>
                                )}
                            />
                            <div className="flex justify-end">
                                <Button type="submit" disabled={isCollectionUpdating || refreshingCollection || collectionForm.formState.isSubmitting}>
                                    {isCollectionUpdating || refreshingCollection || collectionForm.formState.isSubmitting ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <Save className="mr-2 h-4 w-4" />}
                                    {t("pages.system.settings.save")}
                                </Button>
                            </div>
                        </form>
                    </Form>
                </CardContent>
            </Card>
        </div>
    )
}
