import { useSettingsDraft } from "@/features/flags/settings-drafts"
import { useConfirm } from '@/components/confirm-dialog';
import { useEffect } from "react"
import { useForm } from "react-hook-form"
import { zodResolver } from "@hookform/resolvers/zod"
import * as z from "zod"
import { useTranslation } from "react-i18next"
import { Check, Copy, Loader2, Save } from "lucide-react"

import { useQuerySettings } from "@/services/hooks/settingsController/useQuerySettings"
import { useUpdateSettings } from "@/services/hooks/settingsController/useUpdateSettings"
import { useQueryServerInfo } from "@/services/hooks/systemController/useQueryServerInfo"
import { useRequestMacosPermissions } from "@/services/hooks/hostReadinessController/useRequestMacosPermissions"
import { useQueryBackendInfo } from "@/services/hooks/systemController/useQueryBackendInfo"
import { useQueryMacosAutologin } from "@/services/hooks/systemController/useQueryMacosAutologin"
import { useQueryTelemetryStatus } from "@/services/hooks/telemetryController/useQueryTelemetryStatus"
import { useUpdateTelemetryConsent } from "@/services/hooks/telemetryController/useUpdateTelemetryConsent"
import { DefaultSwitch } from "./default-switch"
import { changedFields, markSaved } from "@/features/settings/settings-payload"

import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Form, FormControl, FormDescription, FormField, FormItem, FormLabel, FormMessage } from "@/components/ui/form"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { Badge } from "@/components/ui/badge"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { useToast } from "@/hooks/use-toast"
import { TelemetryDisclosure } from "@/components/telemetry-disclosure"
import { ServiceInstallDialog } from "@/features/layout/service-install-dialog"
import { ServiceUninstallDialog } from "@/features/layout/service-uninstall-dialog"
import { useState } from "react"
import { BackendDiagnosticsCard } from "@/features/settings/backend-diagnostics-card"

import { PageTitle } from "@/features/layout/shell-header"
const systemSettingsSchema = z.object({
    enable_ipv6: z.boolean(),
    display_name: z.string().nullable(),
    auto_start: z.boolean().nullable(),
    host_access_indicator_enabled: z.boolean(),
    listen_addr_ipv4: z.string().min(1, "IPv4 address is required"),
    listen_addr_ipv6: z.string(),
    port: z.number().min(1).max(65535),
})

type SystemSettingsFormValues = z.infer<typeof systemSettingsSchema>

export function SystemSettings() {
    const { t } = useTranslation()
    const { confirm, dialog } = useConfirm();
    const { toast } = useToast()

    const { data: settingsResponse, isLoading, isFetching: refreshingSettings, refetch: refetchSettings } = useQuerySettings()
    const { mutateAsync: updateSettings, isPending: isUpdating } = useUpdateSettings()
    const { data: serverInfoResp, refetch: refetchServerInfo } = useQueryServerInfo()
    const requestMacosPermissions = useRequestMacosPermissions()
    const { data: backendInfoResp } = useQueryBackendInfo()
    const [installDialogOpen, setInstallDialogOpen] = useState(false)
    const [uninstallDialogOpen, setUninstallDialogOpen] = useState(false)

    const serverInfo = serverInfoResp?.data
    const backendInfo = backendInfoResp?.data

    // macOS-only fields (`background_start` / `macos_permissions`) are `null`
    // on every other platform, so their presence is the platform signal.
    const isMac = serverInfo?.background_start != null

    const form = useForm<SystemSettingsFormValues>({
        resolver: zodResolver(systemSettingsSchema),
        defaultValues: {
            enable_ipv6: true,
            display_name: null,
            auto_start: null,
            host_access_indicator_enabled: true,
            listen_addr_ipv4: "0.0.0.0",
            listen_addr_ipv6: "::",
            port: 8081,
        },
    })

    // Update form values once data is loaded
    const { isDirty, defaultValues } = form.formState
    useSettingsDraft(isDirty)
    useEffect(() => {
        if (settingsResponse?.data && !isDirty && !isLoading) {
            const data = settingsResponse.data
            form.reset({
                enable_ipv6: data.enable_ipv6 ?? true,
                display_name: data.display_name ?? null,
                auto_start: data.auto_start ?? null,
                host_access_indicator_enabled: data.host_access_indicator_enabled ?? true,
                listen_addr_ipv4: data.listen_addr_ipv4 || "0.0.0.0",
                listen_addr_ipv6: data.listen_addr_ipv6 || "::",
                port: data.port || 8081,
            })
        }
    }, [settingsResponse?.data, isLoading, form])

    const onSubmit = async (values: SystemSettingsFormValues) => {
        let saved = false
        let changingStartup = false
        try {
            const base = settingsResponse?.data
            if (!base) return
            const patch = changedFields<SystemSettingsFormValues>(defaultValues ?? {}, values)
            if (!Object.keys(patch).length) return
            if (
                base.host_access_indicator_enabled !== false
                && !values.host_access_indicator_enabled
                && !await confirm({ title: t('pages.system.settings.hostAccessIndicator.confirm') })
            ) {
                return
            }
            changingStartup = typeof patch.auto_start === "boolean"
            await updateSettings({ data: patch })
            markSaved(form, values)
            saved = true
            await refetchSettings({ throwOnError: true })
            if (isMac && patch.auto_start != null) await refetchServerInfo({ throwOnError: true })
            toast({
                title: t('pages.system.settings.success'),
                description: t('pages.system.settings.updateSucceedMessage'),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t('pages.system.settings.error'),
                description: t(saved ? 'pages.system.settings.savedButRefreshFailedMessage' :
                    changingStartup ? 'settings.choice.verifyStartup' : 'pages.system.settings.updateFailedMessage'),
            })
        }
    }

    if (isLoading) {
        return (
            <div className="flex h-full items-center justify-center">
                <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
            </div>
        )
    }

    if (!settingsResponse?.data) return <Button variant="outline" onClick={() => void refetchSettings()}>{t("settings.choice.retry")}</Button>

    return (
        <div className="container mx-auto max-w-4xl py-8">
            {dialog}
            <div className="mb-8">
                <PageTitle className="text-3xl font-bold tracking-tight">{t('pages.system.settings.title')}</PageTitle>
                <p className="text-muted-foreground">
                    {t('pages.system.settings.description')}
                </p>
            </div>

            <Alert variant="default" className="mb-6 border-amber-500/50 bg-amber-500/10 text-amber-600 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-500">
                <AlertTitle>{t("pages.system.settings.alert.message")}</AlertTitle>
                <AlertDescription>
                    {t("pages.system.settings.alert.description")}
                </AlertDescription>
            </Alert>

            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.system.settings.configuration")}</CardTitle>
                    <CardDescription>{t("pages.system.settings.configuration.description")}</CardDescription>
                </CardHeader>
                <CardContent>
                    <Form {...form}>
                        <form onSubmit={form.handleSubmit(onSubmit)} className="space-y-6">

                            {settingsResponse?.data?.port != null && <div className="grid gap-6 md:grid-cols-2">
                                <FormField
                                    control={form.control}
                                    name="port"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.port">
                                            <FormLabel>{t("pages.system.settings.port")}</FormLabel>
                                            <FormControl>
                                                <Input type="number" {...field} onChange={e => field.onChange(e.target.value === '' ? 0 : Number(e.target.value))} />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />

                                <FormField
                                    control={form.control}
                                    name="listen_addr_ipv4"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.listen_addr_ipv4">
                                            <FormLabel>{t("pages.system.settings.listenAddrIpv4")}</FormLabel>
                                            <FormControl>
                                                <Input {...field} placeholder="0.0.0.0" />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />

                                <FormField
                                    control={form.control}
                                    name="listen_addr_ipv6"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.listen_addr_ipv6">
                                            <FormLabel>{t("pages.system.settings.listenAddrIpv6")}</FormLabel>
                                            <FormControl>
                                                <Input {...field} placeholder="::" />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />

                            </div>}

                            <div className="space-y-4 rounded-md border p-4">

                                {settingsResponse?.data?.enable_ipv6 != null && <FormField
                                    control={form.control}
                                    name="enable_ipv6"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.enable_ipv6" className="flex flex-row items-center justify-between rounded-lg p-3 shadow-sm">
                                            <div className="space-y-0.5">
                                                <FormLabel>{t("pages.system.settings.enableIpv6")}</FormLabel>
                                            </div>
                                            <FormControl>
                                                <Switch checked={field.value} onCheckedChange={field.onChange} />
                                            </FormControl>
                                        </FormItem>
                                    )}
                                />}

                                {settingsResponse?.data?.host_access_indicator_enabled != null && (
                                    <FormField control={form.control} name="display_name" render={({ field }) => (
                                        <FormItem data-setting-key="desk.display_name">
                                            <FormLabel>{t('settings.choice.display')}</FormLabel>
                                            <FormControl><Input value={field.value ?? ''} placeholder={t('settings.choice.host')}
                                                onChange={e => field.onChange(e.target.value || null)} /></FormControl>
                                        </FormItem>
                                    )} />
                                )}
                                {settingsResponse?.data?.host_access_indicator_enabled != null && <FormField
                                    control={form.control}
                                    name="host_access_indicator_enabled"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.host_access_indicator_enabled" className="flex flex-row items-center justify-between rounded-lg p-3 shadow-sm">
                                            <div className="space-y-0.5">
                                                <FormLabel>{t("pages.system.settings.hostAccessIndicator")}</FormLabel>
                                                <FormDescription>{t("pages.system.settings.hostAccessIndicator.description")}</FormDescription>
                                            </div>
                                            <FormControl>
                                                <Switch checked={field.value} onCheckedChange={field.onChange} />
                                            </FormControl>
                                        </FormItem>
                                    )}
                                />}

                                {settingsResponse?.data?.auto_start_supported && <FormField
                                    control={form.control}
                                    name="auto_start"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.auto_start" className="flex flex-row items-center justify-between rounded-lg p-3 shadow-sm">
                                            <div className="space-y-0.5">
                                                <FormLabel>{t("pages.system.settings.auto_start")}</FormLabel>
                                                <FormDescription>{t("pages.system.settings.auto_start.tooltip")}</FormDescription>
                                            </div>
                                            <FormControl>
                                                {settingsResponse.data?.system_managed_start
                                                    ? <Switch checked={field.value ?? false} onCheckedChange={field.onChange} />
                                                    : <DefaultSwitch value={field.value} onChange={field.onChange} label={t('pages.system.settings.auto_start')} defaultLabel={t('settings.choice.os')} />}
                                            </FormControl>
                                        </FormItem>
                                    )}
                                />}
                            </div>

                            <div className="flex justify-end">
                                <Button type="submit" disabled={!settingsResponse?.data || isUpdating || refreshingSettings || form.formState.isSubmitting}>
                                    {isUpdating || refreshingSettings || form.formState.isSubmitting ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <Save className="mr-2 h-4 w-4" />}
                                    {t('pages.system.settings.save')}
                                </Button>
                            </div>
                        </form>
                    </Form>
                </CardContent>
            </Card>

            <TelemetrySettingsCard />

            {!isMac && (serverInfo?.startup_mode === "default" || serverInfo?.startup_mode === "service-daemon") && serverInfo.server_binary_available && (
                <Card className="mt-6 border-amber-500/50 bg-amber-500/10 dark:border-amber-500/30 dark:bg-amber-500/10">
                    <CardHeader>
                        <CardTitle>{t(serverInfo.platform === "linux" ? "pages.system.settings.serviceManagement.linuxTitle" : "pages.system.settings.serviceManagement.title")}</CardTitle>
                        <CardDescription>{t(serverInfo.platform === "linux" ? "pages.system.settings.serviceManagement.linuxDescription" : "pages.system.settings.serviceManagement.description")}</CardDescription>
                    </CardHeader>
                    <CardContent className="space-y-4">
                        <div className="flex items-center justify-between">
                            <div>
                                <h4 className="text-sm font-medium">{t("pages.system.settings.serviceManagement.status")}</h4>
                                <p className="text-sm text-muted-foreground">
                                    {serverInfo.service_installed 
                                        ? t(serverInfo.service_running ? "pages.system.settings.serviceManagement.installed" : "pages.system.settings.serviceManagement.stopped")
                                        : t("pages.system.settings.serviceManagement.notInstalled")}
                                </p>
                            </div>
                            {serverInfo.service_installed ? (
                                <Button
                                    variant="destructive"
                                    onClick={() => setUninstallDialogOpen(true)}
                                >
                                    {t("pages.system.settings.serviceManagement.uninstall")}
                                </Button>
                            ) : (
                                <Button onClick={() => setInstallDialogOpen(true)}>
                                    {t("pages.layout.serviceBanner.installButton")}
                                </Button>
                            )}
                        </div>
                    </CardContent>
                </Card>
            )}

            <ServiceInstallDialog
                open={installDialogOpen}
                platform={serverInfo?.platform}
                onCompleted={() => { void refetchServerInfo() }}
                onOpenChange={setInstallDialogOpen}
                defaultInstallPath={serverInfo?.default_install_path ?? ""}
            />
            <ServiceUninstallDialog
                open={uninstallDialogOpen}
                platform={serverInfo?.platform}
                onCompleted={() => { void refetchServerInfo() }}
                onOpenChange={setUninstallDialogOpen}
            />

            {isMac && serverInfo && (
                <Card className="mt-6">
                    <CardHeader>
                        <CardTitle>{t("pages.system.settings.macos.title")}</CardTitle>
                        <CardDescription>{t("pages.system.settings.macos.description")}</CardDescription>
                    </CardHeader>
                    <CardContent className="space-y-6">
                        <div className="space-y-2">
                            <h4 className="text-sm font-medium">{t("pages.system.settings.macos.backgroundStart.label")}</h4>
                            <div className="flex items-center gap-2">
                                {!serverInfo.background_start?.configured ? (
                                    <Badge variant="secondary">{t("pages.system.settings.macos.backgroundStart.disabled")}</Badge>
                                ) : serverInfo.background_start.loaded ? (
                                    <Badge variant="default">{t("pages.system.settings.macos.backgroundStart.running")}</Badge>
                                ) : (
                                    <Badge variant="outline">{t("pages.system.settings.macos.backgroundStart.configuredPending")}</Badge>
                                )}
                            </div>
                            {serverInfo.background_start?.configured && !serverInfo.background_start.path_valid && (
                                <Alert variant="destructive">
                                    <AlertTitle>{t("pages.system.settings.macos.backgroundStart.pathInvalidTitle")}</AlertTitle>
                                    <AlertDescription>{t("pages.system.settings.macos.backgroundStart.pathInvalid")}</AlertDescription>
                                </Alert>
                            )}
                        </div>

                        <div className="space-y-3">
                            <div className="flex items-start justify-between gap-4">
                                <div className="space-y-1">
                                    <h4 className="text-sm font-medium">{t("pages.system.settings.macos.permissions.label")}</h4>
                                    <p className="text-xs text-muted-foreground">
                                        {t("pages.system.settings.macos.permissions.localOnly")}
                                    </p>
                                </div>
                                <Button
                                    type="button"
                                    variant="outline"
                                    disabled={requestMacosPermissions.isPending}
                                    onClick={async () => {
                                        try {
                                            await requestMacosPermissions.mutateAsync()
                                            await refetchServerInfo()
                                        } catch {
                                            toast({
                                                variant: "destructive",
                                                title: t("pages.system.settings.macos.permissions.requestFailed"),
                                            })
                                        }
                                    }}
                                >
                                    {requestMacosPermissions.isPending && <Loader2 className="mr-2 h-4 w-4 animate-spin" />}
                                    {t("pages.system.settings.macos.permissions.request")}
                                </Button>
                            </div>
                            <div className="flex items-center justify-between">
                                <div className="space-y-0.5">
                                    <p className="text-sm font-medium">{t("pages.system.settings.macos.permissions.screenRecording")}</p>
                                    {!serverInfo.macos_permissions?.screen_recording && (
                                        <p className="text-xs text-muted-foreground">{t("pages.system.settings.macos.permissions.grant")}</p>
                                    )}
                                </div>
                                {serverInfo.macos_permissions?.screen_recording ? (
                                    <Badge variant="default">{t("pages.system.settings.macos.permissions.granted")}</Badge>
                                ) : (
                                    <Badge variant="destructive">{t("pages.system.settings.macos.permissions.notGranted")}</Badge>
                                )}
                            </div>
                            <div className="flex items-center justify-between">
                                <div className="space-y-0.5">
                                    <p className="text-sm font-medium">{t("pages.system.settings.macos.permissions.accessibility")}</p>
                                    {!serverInfo.macos_permissions?.accessibility && (
                                        <p className="text-xs text-muted-foreground">{t("pages.system.settings.macos.permissions.grant")}</p>
                                    )}
                                </div>
                                {serverInfo.macos_permissions?.accessibility ? (
                                    <Badge variant="default">{t("pages.system.settings.macos.permissions.granted")}</Badge>
                                ) : (
                                    <Badge variant="destructive">{t("pages.system.settings.macos.permissions.notGranted")}</Badge>
                                )}
                            </div>
                            <div className="flex items-center justify-between">
                                <div className="space-y-0.5">
                                    <p className="text-sm font-medium">{t("pages.system.settings.macos.permissions.inputMonitoring")}</p>
                                    {!serverInfo.macos_permissions?.input_monitoring && (
                                        <p className="text-xs text-muted-foreground">{t("pages.system.settings.macos.permissions.grant")}</p>
                                    )}
                                </div>
                                {serverInfo.macos_permissions?.input_monitoring ? (
                                    <Badge variant="default">{t("pages.system.settings.macos.permissions.granted")}</Badge>
                                ) : (
                                    <Badge variant="destructive">{t("pages.system.settings.macos.permissions.notGranted")}</Badge>
                                )}
                            </div>
                            <div className="border-t pt-3 text-xs text-muted-foreground">
                                {t("pages.system.settings.macos.permissions.iworkHint")}
                            </div>
                            {([
                                ["numbers", serverInfo.macos_permissions?.numbers_automation],
                                ["pages", serverInfo.macos_permissions?.pages_automation],
                                ["keynote", serverInfo.macos_permissions?.keynote_automation],
                            ] as const).map(([application, granted]) => (
                                <div key={application} className="flex items-center justify-between">
                                    <div className="space-y-0.5">
                                        <p className="text-sm font-medium">
                                            {t(`pages.system.settings.macos.permissions.${application}Automation`)}
                                        </p>
                                        {!granted && (
                                            <p className="text-xs text-muted-foreground">
                                                {t("pages.system.settings.macos.permissions.iworkGrant")}
                                            </p>
                                        )}
                                    </div>
                                    {granted ? (
                                        <Badge variant="default">{t("pages.system.settings.macos.permissions.granted")}</Badge>
                                    ) : (
                                        <Badge variant="destructive">{t("pages.system.settings.macos.permissions.notGranted")}</Badge>
                                    )}
                                </div>
                            ))}
                        </div>

                        <MacosAutologinStatus enabled={isMac} />
                    </CardContent>
                </Card>
            )}

            <Card className="mt-6">
                <CardHeader>
                    <CardTitle>{t("pages.system.settings.backendDiagnostics")}</CardTitle>
                    <CardDescription>{t("pages.system.settings.backendDiagnostics.description")}</CardDescription>
                </CardHeader>
                <CardContent className="space-y-3 text-sm">
                    <div><span className="font-medium">OS:</span> {backendInfo?.os ?? "-"}</div>
                    <div><span className="font-medium">{t("pages.system.settings.backendDiagnostics.captureBackend")}:</span> {backendInfo?.resolved_image_capture ?? "-"}</div>
                    <div><span className="font-medium">{t("pages.system.settings.backendDiagnostics.inputBackend")}:</span> {backendInfo?.resolved_input_control ?? "-"}</div>
                    <div><span className="font-medium">{t("pages.system.settings.backendDiagnostics.inputRuntime")}:</span> {backendInfo?.input_backend_runtime_status ?? "-"}</div>
                    <BackendDiagnosticsCard sections={backendInfo?.platform_diagnostics} />
                </CardContent>
            </Card>
        </div>
    )
}

function TelemetrySettingsCard() {
    const { t } = useTranslation()
    const { toast } = useToast()
    const { data, isLoading, isError, refetch } = useQueryTelemetryStatus()
    const { mutateAsync, isPending } = useUpdateTelemetryConsent()
    const status = data?.data

    const [refreshing, setRefreshing] = useState(false)
    const updateConsent = async (consent: boolean) => {
        if (refreshing || isPending) return
        let saved = false
        setRefreshing(true)
        try {
            await mutateAsync({ data: { consent } })
            saved = true
            await refetch({ throwOnError: true })
            toast({
                title: t("pages.system.settings.telemetry.saved"),
                description: t("pages.system.settings.telemetry.restartRequired"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t(saved ? "pages.system.settings.savedButRefreshFailedMessage" : "pages.system.settings.telemetry.error"),
            })
        } finally { setRefreshing(false) }
    }

    return (
        <Card className="mt-6" data-setting-key="system.telemetry_consent">
            <CardHeader>
                <CardTitle className="flex items-center gap-2">
                    {t("pages.system.settings.telemetry.title")}
                    <TelemetryDisclosure />
                </CardTitle>
                <CardDescription>{t("pages.system.settings.telemetry.description")}</CardDescription>
            </CardHeader>
            <CardContent className="space-y-4">
                {isLoading ? (
                    <p className="flex items-center gap-2 text-sm text-muted-foreground">
                        <Loader2 className="h-4 w-4 animate-spin" />
                        {t("common.loading")}
                    </p>
                ) : isError || !status ? (
                    <Alert variant="destructive">
                        <AlertDescription>{t("pages.system.settings.telemetry.loadError")}</AlertDescription>
                    </Alert>
                ) : (
                    <>
                        <div className="flex items-center justify-between gap-4 rounded-lg border p-4">
                            <div className="space-y-1">
                                <p className="text-sm font-medium">{t("pages.system.settings.telemetry.consent")}</p>
                                <p className="text-sm text-muted-foreground">
                                    {status.needed
                                        ? t("pages.system.settings.telemetry.decisionNeeded")
                                        : status.consented
                                            ? t("pages.system.settings.telemetry.enabled")
                                            : t("pages.system.settings.telemetry.disabled")}
                                </p>
                            </div>
                            {status.needed ? <div className="flex gap-2">
                                <Button type="button" variant="outline" disabled={isPending || refreshing} onClick={() => void updateConsent(false)}>{t('settings.choice.no')}</Button>
                                <Button type="button" disabled={isPending || refreshing} onClick={() => void updateConsent(true)}>{t('settings.choice.yes')}</Button>
                            </div> : <Switch checked={status.consented === true} disabled={isPending || refreshing} onCheckedChange={checked => void updateConsent(checked)} />}
                        </div>
                        <Alert>
                            <AlertTitle>{t("pages.system.settings.telemetry.effectTitle")}</AlertTitle>
                            <AlertDescription>{t("pages.system.settings.telemetry.restartRequired")}</AlertDescription>
                        </Alert>
                    </>
                )}
            </CardContent>
        </Card>
    )
}

function MacosAutologinStatus({ enabled }: { enabled: boolean }) {
    const { t } = useTranslation()
    const { toast } = useToast()
    const { data, isLoading, isError } = useQueryMacosAutologin({ query: { enabled } })
    const status = data?.data
    const [copied, setCopied] = useState<string | null>(null)

    const copyCommand = async (label: string, command: string) => {
        try {
            await navigator.clipboard.writeText(command)
            setCopied(label)
            toast({ title: t("pages.system.settings.macos.autologin.copied") })
        } catch {
            toast({ variant: "destructive", title: t("pages.system.settings.macos.autologin.copyFailed") })
        }
    }

    return (
        <div className="space-y-3 border-t pt-6">
            <h4 className="text-sm font-medium">{t("pages.system.settings.macos.autologin.title")}</h4>
            {isLoading ? (
                <Loader2 className="h-4 w-4 animate-spin text-muted-foreground" />
            ) : isError || !status ? (
                <Alert variant="destructive">
                    <AlertDescription>{t("pages.system.settings.macos.autologin.loadError")}</AlertDescription>
                </Alert>
            ) : (
                <>
                    <dl className="grid gap-3 text-sm sm:grid-cols-2">
                        <div>
                            <dt className="text-muted-foreground">FileVault</dt>
                            <dd>{status.filevault_enabled ? t("common.enabled") : t("common.disabled")}</dd>
                        </div>
                        <div>
                            <dt className="text-muted-foreground">{t("pages.system.settings.macos.autologin.configured")}</dt>
                            <dd>{status.configured ? t("common.yes") : t("common.no")}</dd>
                        </div>
                        <div>
                            <dt className="text-muted-foreground">{t("pages.system.settings.macos.autologin.targetUser")}</dt>
                            <dd>{status.autologin_user ?? "-"}</dd>
                        </div>
                        <div>
                            <dt className="text-muted-foreground">{t("pages.system.settings.macos.autologin.currentUser")}</dt>
                            <dd>{status.current_user ?? "-"}</dd>
                        </div>
                    </dl>
                    {status.filevault_enabled && (
                        <Alert variant="destructive">
                            <AlertTitle>{t("pages.system.settings.macos.autologin.filevaultTitle")}</AlertTitle>
                            <AlertDescription>{t("pages.system.settings.macos.autologin.filevaultBlocked")}</AlertDescription>
                        </Alert>
                    )}
                    <CommandRow
                        label={t("pages.system.settings.macos.autologin.enableCommand")}
                        command={status.enable_command}
                        copied={copied === "enable"}
                        disabled={!status.available}
                        onCopy={() => void copyCommand("enable", status.enable_command)}
                    />
                    <CommandRow
                        label={t("pages.system.settings.macos.autologin.disableCommand")}
                        command={status.disable_command}
                        copied={copied === "disable"}
                        onCopy={() => void copyCommand("disable", status.disable_command)}
                    />
                    <p className="text-xs text-muted-foreground">
                        {t("pages.system.settings.macos.autologin.passwordNotice")}
                    </p>
                </>
            )}
        </div>
    )
}

function CommandRow({
    label,
    command,
    copied,
    disabled = false,
    onCopy,
}: {
    label: string
    command: string
    copied: boolean
    disabled?: boolean
    onCopy: () => void
}) {
    return (
        <div className="space-y-2">
            <p className="text-sm font-medium">{label}</p>
            <div className="flex items-start gap-2">
                <code className="min-w-0 flex-1 overflow-x-auto rounded-md bg-muted p-3 text-xs">{command}</code>
                <Button type="button" size="icon" variant="outline" disabled={disabled} onClick={onCopy}>
                    {copied ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}
                </Button>
            </div>
        </div>
    )
}
