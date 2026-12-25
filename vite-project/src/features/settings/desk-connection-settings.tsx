import { useSettingsDraft } from "@/features/flags/settings-drafts"
import { useConfirm } from '@/components/confirm-dialog';
import { useCallback, useEffect, useRef, useState } from "react"
import { useForm } from "react-hook-form"
import { zodResolver } from "@hookform/resolvers/zod"
import * as z from "zod"
import { useTranslation } from "react-i18next"
import { AlertTriangle, CheckCircle2, Loader2, Save, ShieldCheck, XCircle } from "lucide-react"

import { useQueryOutbound } from "@/services/hooks/settingsController/useQueryOutbound"
import { useUpdateOutbound } from "@/services/hooks/settingsController/useUpdateOutbound"
import { useVerifyConnection } from "@/services/hooks/connectionController/useVerifyConnection"
import type { ConnectionVerifyResult } from "@/services/types"
import { deskErrorCodeEnum } from "@/services/types"
import { deskErrorMessage, type ErrorCodeKeyMap } from "@/lib/desk-error-i18n"
import { RestResponseError } from "@/lib/kubb-client"
import type { OutboundView, OutboundPatch } from "@/services/types"
import { DefaultSwitch } from "./default-switch"
import { ManagerLinkBanner } from "@/features/settings/manager-link-banner"
import { RemoteSignalingLinkBanner } from "@/features/settings/remote-signaling-link-banner"

import { Button } from "@/components/ui/button"
import { Badge } from "@/components/ui/badge"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Form, FormControl, FormDescription, FormField, FormItem, FormLabel, FormMessage } from "@/components/ui/form"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { useToast } from "@/hooks/use-toast"

import { PageTitle } from "@/features/layout/shell-header"
// Verify failures the status row can phrase better than the backend can. A
// public target refused over plaintext is actionable ("use wss:// or turn the
// switch off"), so it gets its own line; everything else keeps showing the
// backend message, which usually names the actual transport failure.
const VERIFY_CODE_TO_KEY: ErrorCodeKeyMap = {
    [deskErrorCodeEnum.CONNECTION_INSECURE_TRANSPORT]: "pages.deskConnection.status.insecureTransport",
}

// Outbound connection settings let a desk-server reach a standalone signaling
// server or an enterprise manager. They live in the Desk (host) section because
// they configure where THIS desk-server connects out to, not the embedded
// signaling server.
const deskConnectionSchema = z.object({
    signaling_url: z.string().nullable(),
    signaling_token: z.string().nullable(),
    manager_url: z.string().nullable(),
    manager_api_token: z.string().nullable(),
    // Host-local toggle: disable the manager connection without clearing the
    // address so it can be re-enabled later.
    manager_enabled: z.boolean().nullable(),
    // Refuse a plaintext (`ws://` / `http://`) dial to a PUBLIC signaling /
    // manager address. Loopback / LAN targets are always allowed over plaintext.
    require_secure_signaling: z.boolean(),
})

type DeskConnectionFormValues = z.infer<typeof deskConnectionSchema>

// Per-target verification state for the status badges.
type VerifyState =
    | { kind: "idle" }
    | { kind: "unverified" }
    | { kind: "unconfigured" }
    | { kind: "disabled" }
    | { kind: "checking" }
    | { kind: "result"; result: ConnectionVerifyResult }

export function DeskConnectionSettings() {
    const { t } = useTranslation()
    const { confirm, dialog } = useConfirm();
    const { toast } = useToast()

    const { data: settingsResponse, isLoading, isFetching: refreshingSettings, refetch: refetchSettings } = useQueryOutbound()
    const { mutateAsync: updateSettings, isPending: isUpdating } = useUpdateOutbound()
    const { mutateAsync: verifyConnection } = useVerifyConnection()

    const [signalingState, setSignalingState] = useState<VerifyState>({ kind: "idle" })
    const [managerState, setManagerState] = useState<VerifyState>({ kind: "idle" })
    const [checkingSignaling, setCheckingSignaling] = useState(false)
    const [checkingManager, setCheckingManager] = useState(false)

    const form = useForm<DeskConnectionFormValues>({
        resolver: zodResolver(deskConnectionSchema),
        defaultValues: {
            signaling_url: null,
            signaling_token: null,
            manager_url: null,
            manager_api_token: null,
            manager_enabled: null,
            require_secure_signaling: true,
        },
    })

    const initial = useRef<OutboundView | null>(null)
    const generation = useRef({ signaling: 0, manager: 0 })
    const reset = useCallback((view: OutboundView) => {
        if (initial.current) {
            for (const target of ["manager", "signaling"] as const) {
                if (initial.current[`${target}_revision`] !== view[`${target}_revision`]) {
                    generation.current[target]++
                    if (target === "manager") {
                        setCheckingManager(false)
                        setManagerState({ kind: view.manager_enabled === false ? "disabled" : "unverified" })
                    } else {
                        setCheckingSignaling(false)
                        setSignalingState({ kind: "unverified" })
                    }
                }
            }
        }
        initial.current = view
        form.reset({
            signaling_url: view.signaling_url ?? null,
            signaling_token: null,
            manager_url: view.manager_url ?? null,
            manager_api_token: null,
            manager_enabled: view.manager_enabled ?? null,
            require_secure_signaling: view.require_secure_signaling,
        })
    }, [form])

    const { isDirty, dirtyFields } = form.formState
    useSettingsDraft(isDirty)
    useEffect(() => {
        const data = settingsResponse?.data
        if (data && !isDirty && !isLoading) reset(data)
    }, [settingsResponse?.data, form, isLoading, reset])

    useEffect(() => {
        const subscription = form.watch((values, { name }) => {
            if (!name) return
            if (name.startsWith("manager") || name === "require_secure_signaling") {
                generation.current.manager++
                setCheckingManager(false)
                setManagerState({ kind: values.manager_enabled === false ? "disabled" : "unverified" })
            }
            if (name.startsWith("signaling") || name === "require_secure_signaling") {
                generation.current.signaling++
                setCheckingSignaling(false)
                setSignalingState({ kind: "unverified" })
            }
        })
        return () => subscription.unsubscribe()
    }, [form])

    // Run one verify probe; returns the result or null on transport failure.
    const runVerify = useCallback(
        async (
            target: "signaling" | "manager",
            input: string,
            token: string | null,
        ): Promise<ConnectionVerifyResult | null> => {
            try {
                const res = await verifyConnection({
                    data: token == null && initial.current?.[`${target}_url`] === input
                        ? { target, expected_revision: initial.current[`${target}_revision`] }
                        : { target, input, token: token || undefined },
                })
                return res.data ?? null
            } catch {
                return null
            }
        },
        [verifyConnection],
    )

    const verifySignaling = useCallback(async () => {
        const url = form.getValues("signaling_url")
        if (!url) {
            setSignalingState({ kind: "unconfigured" })
            return
        }
        setCheckingSignaling(true)
        setSignalingState({ kind: "checking" })
        const id = ++generation.current.signaling
        const result = await runVerify("signaling", url, form.getValues("signaling_token"))
        if (generation.current.signaling !== id) return
        setCheckingSignaling(false)
        setSignalingState(
            result
                ? { kind: "result", result }
                : {
                      kind: "result",
                      result: {
                          ok: false,
                          reached: false,
                          auth_ok: false,
                          secure: false,
                          // Client-side sentinel, not a backend code: the request
                          // itself threw, so no `DeskErrorCode` was ever returned.
                          // It matches no entry in VERIFY_CODE_TO_KEY, so the
                          // message below is what the row shows.
                          error_code: -1,
                          message: t("pages.deskConnection.verify.transportError"),
                      },
                  },
        )
    }, [form, runVerify, t])

    const verifyManager = useCallback(async () => {
        const url = form.getValues("manager_url")
        if (!url) {
            setManagerState({ kind: "unconfigured" })
            return
        }
        if (form.getValues("manager_enabled") === false) {
            setManagerState({ kind: "disabled" })
            return
        }
        setCheckingManager(true)
        setManagerState({ kind: "checking" })
        const id = ++generation.current.manager
        const result = await runVerify("manager", url, form.getValues("manager_api_token"))
        if (generation.current.manager !== id) return
        setCheckingManager(false)
        setManagerState(
            result
                ? { kind: "result", result }
                : {
                      kind: "result",
                      result: {
                          ok: false,
                          reached: false,
                          auth_ok: false,
                          secure: false,
                          // Client-side sentinel, not a backend code: the request
                          // itself threw, so no `DeskErrorCode` was ever returned.
                          // It matches no entry in VERIFY_CODE_TO_KEY, so the
                          // message below is what the row shows.
                          error_code: -1,
                          message: t("pages.deskConnection.verify.transportError"),
                      },
                  },
        )
    }, [form, runVerify, t])

    // Auto-run a status check once settings load, for any configured + enabled
    // target. Runs only on the initial load (guarded by the idle state).
    useEffect(() => {
        if (isLoading || !settingsResponse?.data) return
        const data = settingsResponse.data
        if (signalingState.kind === "idle") {
            if (data.signaling_url) {
                void verifySignaling()
            } else {
                setSignalingState({ kind: "unconfigured" })
            }
        }
        if (managerState.kind === "idle") {
            if (!data.manager_url) {
                setManagerState({ kind: "unconfigured" })
            } else if (data.manager_enabled === false) {
                setManagerState({ kind: "disabled" })
            } else {
                void verifyManager()
            }
        }
    }, [
        isLoading,
        settingsResponse?.data,
        signalingState.kind,
        managerState.kind,
        verifySignaling,
        verifyManager,
    ])

    const onSubmit = async (values: DeskConnectionFormValues) => {
        const base = initial.current
        if (!base) return
        const patch: OutboundPatch = {}
        for (const target of ["manager", "signaling"] as const) {
            const url = values[`${target}_url`]
            const token = target === "manager" ? values.manager_api_token : values.signaling_token
            const configured = base[`${target}_token_configured`]
            const urlChanged = url !== (base[`${target}_url`] ?? null)
            const enabledChanged = target === "manager" && values.manager_enabled !== (base.manager_enabled ?? null)
            if (!urlChanged && token == null && !enabledChanged) continue
            const reuse = configured && urlChanged && token == null
            if (reuse && !await confirm({ title: t("settings.choice.reuse", { url: url || "—" }) })) return
            if (configured && token != null && !await confirm({ title: t("settings.choice.replace") })) return
            patch[target] = {
                expected_revision: base[`${target}_revision`],
                ...(urlChanged && { url }),
                ...(token != null && { token: token || null }),
                ...(reuse && { confirm_reuse: true }),
            }
            if (enabledChanged) patch.manager_enabled = values.manager_enabled
        }
        if (values.require_secure_signaling !== base.require_secure_signaling) patch.require_secure_signaling = values.require_secure_signaling
        if (!Object.keys(patch).length) return
        let saved = false
        try {
            const updated = await updateSettings({ data: patch })
            saved = true
            if (updated?.data) {
                const draft = form.getValues()
                reset(updated.data)
                for (const key of Object.keys(values) as (keyof DeskConnectionFormValues)[]) {
                    if (draft[key] !== values[key]) form.setValue(key, draft[key], { shouldDirty: true })
                }
            }
            await refetchSettings({ throwOnError: true })
            toast({
                title: t('pages.system.settings.success'),
                description: t('pages.system.settings.updateSucceedMessage'),
            })
        } catch (error) {
            if (error instanceof RestResponseError && error.code === deskErrorCodeEnum.REVISION_CONFLICT && error.data) {
                const latest = error.data as OutboundView
                const url = [latest.signaling_url, latest.manager_url].filter(Boolean).join(", ")
                if (await confirm({ title: t("settings.choice.conflict", { url }) })) {
                    const draft = form.getValues()
                    const changed = dirtyFields
                    reset(latest)
                    for (const key of Object.keys(changed) as (keyof DeskConnectionFormValues)[]) {
                        form.setValue(key, draft[key], { shouldDirty: true })
                    }
                }
                return
            }
            toast({
                variant: "destructive",
                title: t('pages.system.settings.error'),
                description: t(saved ? 'pages.system.settings.savedButRefreshFailedMessage' : 'pages.system.settings.updateFailedMessage'),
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
        <div className="w-full mx-auto max-w-4xl px-6 py-6">
            {dialog}
            <div className="mb-8">
                <PageTitle className="text-3xl font-bold tracking-tight">{t('pages.deskConnection.title')}</PageTitle>
                <p className="text-muted-foreground">
                    {t('pages.deskConnection.description')}
                </p>
            </div>

            <RemoteSignalingLinkBanner />
            <ManagerLinkBanner />

            <Card className="mb-6">
                <CardHeader>
                    <CardTitle>{t("pages.deskConnection.status.title")}</CardTitle>
                    <CardDescription>{t("pages.deskConnection.status.description")}</CardDescription>
                </CardHeader>
                <CardContent className="space-y-4">
                    <ConnectionStatusRow
                        label={t("pages.deskConnection.status.signaling")}
                        state={signalingState}
                        checking={checkingSignaling}
                        onVerify={verifySignaling}
                    />
                    <ConnectionStatusRow
                        label={t("pages.deskConnection.status.manager")}
                        state={managerState}
                        checking={checkingManager}
                        onVerify={verifyManager}
                    />
                </CardContent>
            </Card>

            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.deskConnection.configuration")}</CardTitle>
                    <CardDescription>{t("pages.deskConnection.configuration.description")}</CardDescription>
                </CardHeader>
                <CardContent>
                    <Form {...form}>
                        <form onSubmit={form.handleSubmit(onSubmit)} className="space-y-6">
                            <div className="grid gap-6">
                                <FormField
                                    control={form.control}
                                    name="signaling_url"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.signaling_url">
                                            <FormLabel>{t("pages.system.settings.signalingUrl")}</FormLabel>
                                            <FormControl>
                                                <Input value={field.value ?? ''} onChange={e => field.onChange(e.target.value === '' ? null : e.target.value)} placeholder="ws://127.0.0.1:8081/api/desk/signaling" />
                                            </FormControl>
                                            <FormDescription>{t("pages.system.settings.signalingUrl.description")}</FormDescription>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="signaling_token"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.signaling_token">
                                            <FormLabel>{t("pages.system.settings.signalingToken")}</FormLabel>
                                            <FormControl>
                                                <Input type="password" autoComplete="new-password" value={field.value ?? ''} onChange={e => field.onChange(e.target.value || null)}
                                                    placeholder={settingsResponse?.data?.signaling_token_configured ? t("settings.choice.token") : undefined} />
                                            </FormControl>
                                            {settingsResponse?.data?.signaling_token_configured && (
                                                <Button type="button" variant={field.value === "" ? "destructive" : "outline"}
                                                    aria-pressed={field.value === ""} onClick={() => field.onChange(field.value === "" ? null : "")}>
                                                    {t('settings.choice.clear')}
                                                </Button>
                                            )}
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="manager_enabled"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.manager_enabled" className="flex flex-row items-center justify-between rounded-lg border p-4">
                                            <div className="space-y-0.5">
                                                <FormLabel className="text-base">{t("pages.deskConnection.managerEnabled")}</FormLabel>
                                                <FormDescription>{t("pages.deskConnection.managerEnabled.description")}</FormDescription>
                                            </div>
                                            <FormControl>
                                                <DefaultSwitch value={field.value} defaultValue label={t("pages.deskConnection.managerEnabled")} onChange={field.onChange} />
                                            </FormControl>
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="manager_url"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.manager_url">
                                            <FormLabel>{t("pages.system.settings.managerUrl")}</FormLabel>
                                            <FormControl>
                                                <Input value={field.value ?? ''} onChange={e => field.onChange(e.target.value === '' ? null : e.target.value)} placeholder="ws://manager.example.com/api/desk/signaling" />
                                            </FormControl>
                                            <FormDescription>{t("pages.system.settings.managerUrl.description")}</FormDescription>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="manager_api_token"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.manager_api_token">
                                            <FormLabel>{t("pages.system.settings.managerApiToken")}</FormLabel>
                                            <FormControl>
                                                <Input type="password" autoComplete="new-password" value={field.value ?? ''} onChange={e => field.onChange(e.target.value || null)}
                                                    placeholder={settingsResponse?.data?.manager_token_configured ? t("settings.choice.token") : undefined} />
                                            </FormControl>
                                            {settingsResponse?.data?.manager_token_configured && (
                                                <Button type="button" variant={field.value === "" ? "destructive" : "outline"}
                                                    aria-pressed={field.value === ""} onClick={() => field.onChange(field.value === "" ? null : "")}>
                                                    {t('settings.choice.clear')}
                                                </Button>
                                            )}
                                            <FormDescription>{t("pages.deskConnection.managerToken.replaceHint")}</FormDescription>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="require_secure_signaling"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="system.require_secure_signaling" className="flex flex-row items-center justify-between rounded-lg border p-4">
                                            <div className="space-y-0.5">
                                                <FormLabel className="text-base">{t("pages.deskConnection.requireSecureSignaling")}</FormLabel>
                                                <FormDescription>{t("pages.deskConnection.requireSecureSignaling.description")}</FormDescription>
                                            </div>
                                            <FormControl>
                                                <Switch checked={field.value} onCheckedChange={field.onChange} />
                                            </FormControl>
                                        </FormItem>
                                    )}
                                />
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
        </div>
    )
}

// One status row: a label, a state badge, an optional failure reason, and a
// manual re-verify button.
function ConnectionStatusRow({
    label,
    state,
    checking,
    onVerify,
}: {
    label: string
    state: VerifyState
    checking: boolean
    onVerify: () => void
}) {
    const { t } = useTranslation()

    let badge: React.ReactNode
    let reason: string | null = null
    // A reachable but plaintext (`ws`/`http`) target is working yet unencrypted:
    // surfaced as a warning alongside the OK badge rather than as a failure.
    const insecure = state.kind === "result" && state.result.ok && state.result.secure === false
    switch (state.kind) {
        case "checking":
            badge = (
                <Badge variant="secondary">
                    <Loader2 className="mr-1 h-3 w-3 animate-spin" />
                    {t("pages.deskConnection.status.checking")}
                </Badge>
            )
            break
        case "unverified":
            badge = <Badge variant="outline">{t("settings.choice.unverified")}</Badge>
            break
        case "unconfigured":
            badge = <Badge variant="outline">{t("pages.deskConnection.status.unconfigured")}</Badge>
            break
        case "disabled":
            badge = <Badge variant="outline">{t("pages.deskConnection.status.disabled")}</Badge>
            break
        case "result":
            if (state.result.ok) {
                badge = (
                    <Badge variant="default" className="bg-green-600 hover:bg-green-600">
                        <CheckCircle2 className="mr-1 h-3 w-3" />
                        {t("pages.deskConnection.status.ok")}
                    </Badge>
                )
            } else {
                badge = (
                    <Badge variant="destructive">
                        <XCircle className="mr-1 h-3 w-3" />
                        {t("pages.deskConnection.status.error")}
                    </Badge>
                )
                // A public target refused over plaintext gets a localized, actionable
                // hint ("use wss:// or turn off the switch") instead of the raw
                // backend message; other failures show the backend message as-is.
                reason = deskErrorMessage(
                    t,
                    VERIFY_CODE_TO_KEY,
                    state.result.error_code,
                    state.result.message,
                    "",
                )
            }
            break
        default:
            badge = <Badge variant="outline">{t("pages.deskConnection.status.idle")}</Badge>
    }

    return (
        <div className="flex items-center justify-between gap-4">
            <div className="flex items-center gap-3">
                <span className="text-sm font-medium">{label}</span>
                {badge}
                {insecure && (
                    <Badge variant="outline" className="border-amber-500 text-amber-600">
                        <AlertTriangle className="mr-1 h-3 w-3" />
                        {t("pages.deskConnection.status.insecure")}
                    </Badge>
                )}
            </div>
            <div className="flex items-center gap-3">
                {reason && <span className="text-xs text-muted-foreground">{reason}</span>}
                {insecure && (
                    <span className="text-xs text-amber-600">{t("pages.deskConnection.status.insecureHint")}</span>
                )}
                <Button type="button" variant="outline" size="sm" disabled={checking} onClick={onVerify}>
                    {checking ? (
                        <Loader2 className="mr-1 h-3 w-3 animate-spin" />
                    ) : (
                        <ShieldCheck className="mr-1 h-3 w-3" />
                    )}
                    {t("pages.deskConnection.verify.button")}
                </Button>
            </div>
        </div>
    )
}
