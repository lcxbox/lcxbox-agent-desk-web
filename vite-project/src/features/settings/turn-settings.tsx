import { useSettingsDraft } from "@/features/flags/settings-drafts"
import { changedFields, markSaved } from "./settings-payload"
import { useEffect, useMemo, useRef, useState } from "react"
import { useForm, useFieldArray } from "react-hook-form"
import { zodResolver } from "@hookform/resolvers/zod"
import * as z from "zod"
import { useTranslation } from "react-i18next"
import { Loader2, Save, ShieldCheck, RefreshCw, Plus, Trash2 } from "lucide-react"

import { useQueryClient } from "@tanstack/react-query"

import { useQueryTurnSettings } from "@/services/hooks/turnController/useQueryTurnSettings"
import { useUpdateTurnSettings } from "@/services/hooks/turnController/useUpdateTurnSettings"
import { useRegenerateTurnSecret } from "@/services/hooks/turnController/useRegenerateTurnSecret"
import { useGetTurnSessionStatistics } from "@/services/hooks/turnController/useGetTurnSessionStatistics"
import { getTurnInfoQueryKey } from "@/services/hooks/turnController/useGetTurnInfo"
import { deskErrorCodeEnum, type TurnDirectionalCounters } from "@/services/types"
import { RestResponseError } from "@/lib/kubb-client"

import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Form, FormControl, FormDescription, FormField, FormItem, FormLabel, FormMessage } from "@/components/ui/form"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import {
    AlertDialog,
    AlertDialogCancel,
    AlertDialogContent,
    AlertDialogDescription,
    AlertDialogFooter,
    AlertDialogHeader,
    AlertDialogTitle,
    AlertDialogTrigger,
} from "@/components/ui/alert-dialog"
import { useToast } from "@/hooks/use-toast"
import { TurnRuntimeStatus } from "@/features/settings/turn-runtime-status"
import { AsyncButton } from "@/components/async-button"
import { Accordion, AccordionContent, AccordionItem, AccordionTrigger } from "@/components/ui/accordion"

import { PageTitle } from "@/features/layout/shell-header"
/**
 * `IP:port`, with IPv6 literals in brackets — the same shape the server binds
 * and advertises. Checked here so a value that would be rejected at startup is
 * caught while the operator is still looking at the field, rather than becoming
 * an entry that is saved, silently unserved, and only explained on the status
 * card.
 */
const SOCKET_ADDRESS = /^(\[[0-9a-fA-F:.]+\]|[0-9]{1,3}(\.[0-9]{1,3}){3}):([0-9]{1,5})$/

function parsePort(address: string): number | null {
    const match = SOCKET_ADDRESS.exec(address)
    if (!match) return null
    const port = Number(match[3])
    return port <= 65535 ? port : null
}

type Translate = ReturnType<typeof useTranslation>["t"]

/**
 * Built per render rather than once at module scope: `FormMessage` renders the
 * validation message verbatim, so the messages have to come from the translator
 * the component already holds.
 */
const makeTurnSettingsSchema = (t: Translate) =>
    z.object({
        realm: z.string().min(1, t("pages.turn.settings.validation.realmRequired")),
        interfaces: z.array(
            z.object({
                transport: z.enum(["tcp", "udp"]),
                listen: z
                    .string()
                    .refine((value) => parsePort(value) !== null, {
                        message: t("pages.turn.settings.validation.addressFormat"),
                    }),
                external: z.string().refine(
                    (value) => {
                        const port = parsePort(value)
                        // A wildcard address or port zero parses but names
                        // nothing a peer can dial, so the server refuses it too.
                        return port !== null && port !== 0 && !/^(\[::\]|0\.0\.0\.0):/.test(value)
                    },
                    { message: t("pages.turn.settings.validation.externalDialable") },
                ),
            }),
        ),
        enable_turn: z.boolean(),
        relay_min_port: z.number().min(1).max(65535),
        relay_max_port: z.number().min(1).max(65535),
    })

type TurnSettingsFormValues = z.infer<ReturnType<typeof makeTurnSettingsSchema>>

export function TurnSettings() {
    const { t } = useTranslation()
    const { toast } = useToast()

    const queryClient = useQueryClient()

    const { data: turnSettingsResponse, isLoading, isFetching: refreshingSettings, refetch: refetchSettings } = useQueryTurnSettings()
    const { mutateAsync: updateTurnSettings, isPending: isUpdating } = useUpdateTurnSettings()
    const { mutateAsync: regenerateSecret, isPending: isRegenerating } = useRegenerateTurnSecret()
    const [regenerateDialogOpen, setRegenerateDialogOpen] = useState(false)
    const regeneratePendingRef = useRef(false)
    const [diagnosticAddress, setDiagnosticAddress] = useState("")
    const [diagnosticInterface, setDiagnosticInterface] = useState("udp")
    const {
        data: diagnosticResponse,
        error: diagnosticError,
        isFetching: diagnosticPending,
        refetch: queryStatistics,
    } = useGetTurnSessionStatistics(
        { address: diagnosticAddress, interface: diagnosticInterface },
        { query: { enabled: false, retry: false } },
    )

    // Both writes below make the host restart, switch off, or re-key its relay,
    // and the status card would otherwise go on showing the runtime from before
    // the change: the states it settles on by itself are polled, but the ones an
    // operator causes have nothing else to notice them.
    const rereadRuntime = () => {
        void queryClient.invalidateQueries({ queryKey: getTurnInfoQueryKey() })
    }

    const schema = useMemo(() => makeTurnSettingsSchema(t), [t])
    const form = useForm<TurnSettingsFormValues>({
        resolver: zodResolver(schema),
        defaultValues: {
            realm: "localhost",
            interfaces: [],
            enable_turn: true,
            relay_min_port: 50000,
            relay_max_port: 50050,
        },
    })

    const { fields, append, remove } = useFieldArray({
        control: form.control,
        name: "interfaces",
    })

    // Update form values once data is loaded
    const { isDirty, defaultValues } = form.formState
    useSettingsDraft(isDirty)
    useEffect(() => {
        if (turnSettingsResponse?.data && !isDirty && !isLoading) {
            const data = turnSettingsResponse.data
            form.reset({
                realm: data.realm || "localhost",
                interfaces: data.interfaces || [],
                enable_turn: data.enable_turn ?? true,
                relay_min_port: data.relay_min_port || 50000,
                relay_max_port: data.relay_max_port || 50050,
            })
        }
    }, [turnSettingsResponse?.data, isLoading, form])

    const onSubmit = async (values: TurnSettingsFormValues) => {
        let saved = false
        try {
            if (!turnSettingsResponse?.data) return
            const payload = changedFields<TurnSettingsFormValues>(defaultValues as Partial<TurnSettingsFormValues>, values)
            await updateTurnSettings({ data: payload })
            markSaved(form, values)
            saved = true
            rereadRuntime()
            await refetchSettings({ throwOnError: true })
            toast({
                title: t('pages.system.settings.success'),
                description: t('pages.turn.settings.updateSucceedMessage'),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t('pages.system.settings.error'),
                description: t(saved ? 'pages.system.settings.savedButRefreshFailedMessage' : 'pages.turn.settings.updateFailedMessage'),
            })
        }
    }

    const onRegenerateSecret = async () => {
        if (regeneratePendingRef.current) return
        regeneratePendingRef.current = true
        let saved = false
        try {
            await regenerateSecret()
            saved = true
            rereadRuntime()
            await refetchSettings({ throwOnError: true })
            toast({
                title: t('pages.system.settings.success'),
                description: t('pages.system.settings.regenerateSecretSuccess'),
            })
            setRegenerateDialogOpen(false)
        } catch {
            toast({
                variant: "destructive",
                title: t('pages.system.settings.error'),
                description: t(saved ? 'pages.system.settings.savedButRefreshFailedMessage' : 'pages.system.settings.regenerateSecretError'),
            })
        } finally {
            regeneratePendingRef.current = false
        }
    }

    if (isLoading) {
        return (
            <div className="flex h-full items-center justify-center">
                <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
            </div>
        )
    }

    if (!turnSettingsResponse?.data) return <Button variant="outline" onClick={() => void refetchSettings()}>{t("settings.choice.retry")}</Button>

    return (
        <div className="w-full mx-auto max-w-4xl px-6 py-6">
            <div className="mb-8">
                <PageTitle className="text-3xl font-bold tracking-tight">{t('pages.turn.settings.title')}</PageTitle>
                <p className="text-muted-foreground">
                    {t('pages.turn.settings.description')}
                </p>
            </div>

            <Alert variant="default" className="mb-6 border-amber-500/50 bg-amber-500/10 text-amber-600 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-500">
                <AlertTitle>{t("pages.system.settings.alert.message")}</AlertTitle>
                <AlertDescription>
                    {t("pages.system.settings.alert.description")}
                </AlertDescription>
            </Alert>

            <TurnRuntimeStatus />

            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.turn.settings.configuration")}</CardTitle>
                    <CardDescription>{t("pages.turn.settings.configuration.description")}</CardDescription>
                </CardHeader>
                <CardContent>
                    <Form {...form}>
                        <form onSubmit={form.handleSubmit(onSubmit)} className="space-y-6">

                            <div className="grid gap-6 md:grid-cols-2">
                                <FormField
                                    control={form.control}
                                    name="realm"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="turn.realm">
                                            <FormLabel>{t("pages.turn.settings.realm")}</FormLabel>
                                            <FormControl>
                                                <Input {...field} />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                            </div>

                            <div className="grid gap-6 md:grid-cols-2">
                                <FormField
                                    control={form.control}
                                    name="relay_min_port"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="turn.relay_min_port">
                                            <FormLabel>{t("pages.turn.settings.relayMinPort")}</FormLabel>
                                            <FormControl>
                                                <Input type="number" {...field} onChange={e => field.onChange(e.target.value === '' ? 0 : Number(e.target.value))} />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="relay_max_port"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="turn.relay_max_port">
                                            <FormLabel>{t("pages.turn.settings.relayMaxPort")}</FormLabel>
                                            <FormControl>
                                                <Input type="number" {...field} onChange={e => field.onChange(e.target.value === '' ? 0 : Number(e.target.value))} />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                            </div>

                            <div className="space-y-4 rounded-md border p-4">
                                <FormField
                                    control={form.control}
                                    name="enable_turn"
                                    render={({ field }) => (
                                        <FormItem data-setting-key="turn.enable_turn" className="flex flex-row items-center justify-between rounded-lg p-3 shadow-sm">
                                            <div className="space-y-0.5 pr-4">
                                                <FormLabel>{t("pages.turn.settings.enableTurn")}</FormLabel>
                                                <FormDescription>
                                                    {t("pages.turn.settings.enableTurn.description")}
                                                </FormDescription>
                                            </div>
                                            <FormControl>
                                                <Switch checked={field.value} onCheckedChange={field.onChange} />
                                            </FormControl>
                                        </FormItem>
                                    )}
                                />
                            </div>

                            <div data-setting-key="turn.interfaces" className="space-y-4">
                                <div className="flex items-center justify-between">
                                    <h3 className="text-lg font-medium">{t("pages.turn.settings.interfaces")}</h3>
                                    <Button
                                        type="button"
                                        variant="outline"
                                        size="sm"
                                        onClick={() => append({ transport: "udp", listen: "0.0.0.0:3478", external: "" })}
                                    >
                                        <Plus className="mr-2 h-4 w-4" />
                                        {t("pages.turn.settings.addInterface")}
                                    </Button>
                                </div>
                                {fields.length === 0 && (
                                    <p className="text-sm text-muted-foreground italic">
                                        {t("pages.turn.settings.noInterfaces")}
                                    </p>
                                )}
                                {fields.map((field, index) => (
                                    <div key={field.id} className="grid gap-4 md:grid-cols-4 items-end rounded-md border p-4">
                                        <FormField
                                            control={form.control}
                                            name={`interfaces.${index}.transport`}
                                            render={({ field }) => (
                                                <FormItem>
                                                    <FormLabel>{t("pages.turn.settings.transport")}</FormLabel>
                                                    <Select onValueChange={field.onChange} value={field.value}>
                                                        <FormControl>
                                                            <SelectTrigger>
                                                                <SelectValue placeholder="Select transport" />
                                                            </SelectTrigger>
                                                        </FormControl>
                                                        <SelectContent>
                                                            <SelectItem value="udp">UDP</SelectItem>
                                                            <SelectItem value="tcp">TCP</SelectItem>
                                                        </SelectContent>
                                                    </Select>
                                                    <FormMessage />
                                                </FormItem>
                                            )}
                                        />
                                        <FormField
                                            control={form.control}
                                            name={`interfaces.${index}.listen`}
                                            render={({ field }) => (
                                                <FormItem>
                                                    <FormLabel>{t("pages.turn.settings.listen")}</FormLabel>
                                                    <FormControl>
                                                        <Input {...field} placeholder="0.0.0.0:3478" />
                                                    </FormControl>
                                                    <FormMessage />
                                                </FormItem>
                                            )}
                                        />
                                        <FormField
                                            control={form.control}
                                            name={`interfaces.${index}.external`}
                                            render={({ field }) => (
                                                <FormItem>
                                                    <FormLabel>{t("pages.turn.settings.external")}</FormLabel>
                                                    <FormControl>
                                                        <Input {...field} placeholder="1.2.3.4:3478" />
                                                    </FormControl>
                                                    <FormMessage />
                                                </FormItem>
                                            )}
                                        />
                                        <Button
                                            type="button"
                                            variant="ghost"
                                            size="icon"
                                            className="text-destructive"
                                            onClick={() => remove(index)}
                                        >
                                            <Trash2 className="h-4 w-4" />
                                        </Button>
                                    </div>
                                ))}
                            </div>

                            {/* Saving is the confirmation — no extra dialog — so
                                the cost of the action is stated next to the
                                button that performs it. */}
                            <div className="flex flex-col items-end gap-2">
                                <p className="text-sm text-muted-foreground text-right">
                                    {t('pages.turn.settings.restartNotice')}
                                </p>
                                <Button type="submit" disabled={isUpdating || refreshingSettings || form.formState.isSubmitting}>
                                    {isUpdating || refreshingSettings || form.formState.isSubmitting ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <Save className="mr-2 h-4 w-4" />}
                                    {t('pages.turn.settings.save')}
                                </Button>
                            </div>
                        </form>
                    </Form>
                </CardContent>
            </Card>

            <Card className="mt-8">
                <CardHeader>
                    <CardTitle>{t("pages.turn.diagnostics.title")}</CardTitle>
                    <CardDescription>{t("pages.turn.diagnostics.description")}</CardDescription>
                </CardHeader>
                <CardContent>
                    <Accordion type="single" collapsible>
                        <AccordionItem value="session-statistics" className="border-0">
                            <AccordionTrigger>{t("pages.turn.diagnostics.advanced")}</AccordionTrigger>
                            <AccordionContent className="space-y-4 pt-2">
                                <div className="grid gap-4 sm:grid-cols-[1fr_10rem_auto] sm:items-end">
                                    <div className="space-y-2">
                                        <label className="text-sm font-medium" htmlFor="turn-diagnostic-address">
                                            {t("pages.turn.diagnostics.address")}
                                        </label>
                                        <Input
                                            id="turn-diagnostic-address"
                                            value={diagnosticAddress}
                                            onChange={(event) => setDiagnosticAddress(event.target.value)}
                                            placeholder="203.0.113.10:54321"
                                        />
                                    </div>
                                    <div className="space-y-2">
                                        <label className="text-sm font-medium" htmlFor="turn-diagnostic-interface">
                                            {t("pages.turn.diagnostics.interface")}
                                        </label>
                                        <Select value={diagnosticInterface} onValueChange={setDiagnosticInterface}>
                                            <SelectTrigger id="turn-diagnostic-interface">
                                                <SelectValue />
                                            </SelectTrigger>
                                            <SelectContent>
                                                <SelectItem value="udp">UDP</SelectItem>
                                                <SelectItem value="tcp">TCP</SelectItem>
                                            </SelectContent>
                                        </Select>
                                    </div>
                                    <Button
                                        type="button"
                                        disabled={!SOCKET_ADDRESS.test(diagnosticAddress) || diagnosticPending}
                                        onClick={() => void queryStatistics()}
                                    >
                                        {diagnosticPending && <Loader2 className="mr-2 h-4 w-4 animate-spin" />}
                                        {t("pages.turn.diagnostics.query")}
                                    </Button>
                                </div>

                                {diagnosticError && (
                                    <Alert variant="destructive">
                                        <AlertDescription>
                                            {diagnosticError instanceof RestResponseError
                                                && diagnosticError.code === deskErrorCodeEnum.FEATURE_UNAVAILABLE
                                                ? t("pages.turn.diagnostics.notRunning")
                                                : diagnosticError instanceof RestResponseError
                                                    && diagnosticError.code === deskErrorCodeEnum.SESSION_NOT_FOUND
                                                    ? t("pages.turn.diagnostics.notFound")
                                                    : t("pages.turn.diagnostics.error")}
                                        </AlertDescription>
                                    </Alert>
                                )}

                                {diagnosticResponse?.data && (
                                    <div className="grid gap-4 md:grid-cols-2">
                                        <CounterCard
                                            title={t("pages.turn.diagnostics.relay")}
                                            counters={diagnosticResponse.data.relay}
                                        />
                                        <CounterCard
                                            title={t("pages.turn.diagnostics.control")}
                                            counters={diagnosticResponse.data.control}
                                        />
                                        <p className="text-sm text-muted-foreground md:col-span-2">
                                            {t("pages.turn.diagnostics.errorPackets", {
                                                count: diagnosticResponse.data.error_pkts,
                                            })}
                                        </p>
                                    </div>
                                )}
                            </AccordionContent>
                        </AccordionItem>
                    </Accordion>
                </CardContent>
            </Card>

            <Card className="mt-8 border-destructive/20">
                <CardHeader>
                    <div className="flex items-center gap-2">
                        <ShieldCheck className="h-5 w-5 text-destructive" />
                        <CardTitle>{t("pages.system.settings.turnSecurity")}</CardTitle>
                    </div>
                    <CardDescription>
                        {t("pages.system.settings.turnSecurity.description")}
                    </CardDescription>
                </CardHeader>
                <CardContent className="space-y-4">
                    <p className="text-sm text-muted-foreground">
                        {t("pages.system.settings.regenerateSecretDescription")}
                    </p>
                    <AlertDialog open={regenerateDialogOpen} onOpenChange={(open) => !isRegenerating && setRegenerateDialogOpen(open)}>
                        <AlertDialogTrigger asChild>
                            <Button variant="outline" className="text-destructive hover:bg-destructive/10" disabled={isRegenerating}>
                                {isRegenerating ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <RefreshCw className="mr-2 h-4 w-4" />}
                                {t("pages.system.settings.regenerateSecret")}
                            </Button>
                        </AlertDialogTrigger>
                        <AlertDialogContent>
                            <AlertDialogHeader>
                                <AlertDialogTitle>{t("pages.system.settings.regenerateSecretConfirm")}</AlertDialogTitle>
                                <AlertDialogDescription>
                                    {t("pages.system.settings.regenerateSecretDescription")}
                                    {" "}
                                    {t("pages.turn.settings.restartNotice")}
                                </AlertDialogDescription>
                            </AlertDialogHeader>
                            <AlertDialogFooter>
                                <AlertDialogCancel disabled={isRegenerating}>{t("common.cancel")}</AlertDialogCancel>
                                <AsyncButton
                                    pending={isRegenerating}
                                    pendingLabel={t("pages.system.settings.regeneratingSecret")}
                                    onClick={() => void onRegenerateSecret()}
                                    className="bg-destructive text-destructive-foreground hover:bg-destructive/90"
                                >
                                    {t("common.confirm")}
                                </AsyncButton>
                            </AlertDialogFooter>
                        </AlertDialogContent>
                    </AlertDialog>
                </CardContent>
            </Card>
        </div>
    )
}

function CounterCard({ title, counters }: { title: string; counters: TurnDirectionalCounters }) {
    const { t } = useTranslation()

    return (
        <div className="rounded-md border p-4">
            <h4 className="mb-3 text-sm font-medium">{title}</h4>
            <dl className="grid grid-cols-2 gap-3 text-sm">
                <div>
                    <dt className="text-muted-foreground">{t("pages.turn.diagnostics.receivedBytes")}</dt>
                    <dd className="font-mono">{counters.received_bytes.toLocaleString()}</dd>
                </div>
                <div>
                    <dt className="text-muted-foreground">{t("pages.turn.diagnostics.sentBytes")}</dt>
                    <dd className="font-mono">{counters.send_bytes.toLocaleString()}</dd>
                </div>
                <div>
                    <dt className="text-muted-foreground">{t("pages.turn.diagnostics.receivedPackets")}</dt>
                    <dd className="font-mono">{counters.received_pkts.toLocaleString()}</dd>
                </div>
                <div>
                    <dt className="text-muted-foreground">{t("pages.turn.diagnostics.sentPackets")}</dt>
                    <dd className="font-mono">{counters.send_pkts.toLocaleString()}</dd>
                </div>
            </dl>
        </div>
    )
}
