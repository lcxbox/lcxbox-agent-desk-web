import { useEffect, useMemo } from "react"
import { useFieldArray, useForm } from "react-hook-form"
import { zodResolver } from "@hookform/resolvers/zod"
import { useQueryClient } from "@tanstack/react-query"
import { useTranslation } from "react-i18next"
import { Loader2, Plus, Save, Trash2 } from "lucide-react"

import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import {
    Form,
    FormControl,
    FormDescription,
    FormField,
    FormItem,
    FormLabel,
    FormMessage,
} from "@/components/ui/form"
import { Input } from "@/components/ui/input"
import {
    Select,
    SelectContent,
    SelectItem,
    SelectTrigger,
    SelectValue,
} from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { useToast } from "@/hooks/use-toast"
import { TurnRuntimeStatus } from "@/features/settings/turn-runtime-status"
import {
    makeTurnSettingsSchema,
    type TurnSettingsFormValues,
} from "@/features/settings/turn-validation"
import { getTurnInfoQueryKey } from "@/services/hooks/turnController/useGetTurnInfo"
import { useUpdateTurnSettings } from "@/services/hooks/turnController/useUpdateTurnSettings"
import type { TurnSettings } from "@/services/types"

interface TurnStepProps {
    turnSettings: TurnSettings | undefined
    refetchTurnSettings: () => Promise<unknown>
}

export function TurnStep({ turnSettings, refetchTurnSettings }: TurnStepProps) {
    const { t } = useTranslation()
    const { toast } = useToast()
    const queryClient = useQueryClient()
    const updateTurnSettings = useUpdateTurnSettings()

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

    useEffect(() => {
        if (!turnSettings || form.formState.isDirty) return
        form.reset({
            realm: turnSettings.realm || "localhost",
            interfaces: (turnSettings.interfaces ?? []).map((item) => ({
                transport: item.transport === "tcp" ? "tcp" : "udp",
                listen: item.listen,
                external: item.external,
            })),
            enable_turn: turnSettings.enable_turn ?? true,
            relay_min_port: turnSettings.relay_min_port || 50000,
            relay_max_port: turnSettings.relay_max_port || 50050,
        })
    }, [turnSettings, form])

    const onSubmit = async (values: TurnSettingsFormValues) => {
        try {
            await updateTurnSettings.mutateAsync({ data: values })
            form.reset(values)
            await queryClient.invalidateQueries({ queryKey: getTurnInfoQueryKey() })
            await refetchTurnSettings()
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

    return (
        <div className="space-y-4">
            <TurnRuntimeStatus />
            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.setupWizard.step.turn")}</CardTitle>
                    <CardDescription>{t("pages.setupWizard.turn.description")}</CardDescription>
                </CardHeader>
                <CardContent>
                    <Form {...form}>
                        <form onSubmit={form.handleSubmit(onSubmit)} className="space-y-5">
                            <FormField
                                control={form.control}
                                name="enable_turn"
                                render={({ field }) => (
                                    <FormItem className="flex flex-row items-center justify-between rounded-lg border p-4">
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

                            <div className="grid gap-4 md:grid-cols-3">
                                <FormField
                                    control={form.control}
                                    name="realm"
                                    render={({ field }) => (
                                        <FormItem>
                                            <FormLabel>{t("pages.turn.settings.realm")}</FormLabel>
                                            <FormControl>
                                                <Input {...field} />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="relay_min_port"
                                    render={({ field }) => (
                                        <FormItem>
                                            <FormLabel>{t("pages.turn.settings.relayMinPort")}</FormLabel>
                                            <FormControl>
                                                <Input
                                                    type="number"
                                                    {...field}
                                                    onChange={(e) =>
                                                        field.onChange(e.target.value === "" ? 0 : Number(e.target.value))
                                                    }
                                                />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                                <FormField
                                    control={form.control}
                                    name="relay_max_port"
                                    render={({ field }) => (
                                        <FormItem>
                                            <FormLabel>{t("pages.turn.settings.relayMaxPort")}</FormLabel>
                                            <FormControl>
                                                <Input
                                                    type="number"
                                                    {...field}
                                                    onChange={(e) =>
                                                        field.onChange(e.target.value === "" ? 0 : Number(e.target.value))
                                                    }
                                                />
                                            </FormControl>
                                            <FormMessage />
                                        </FormItem>
                                    )}
                                />
                            </div>

                            <div className="space-y-3">
                                <div className="flex items-center justify-between">
                                    <h3 className="text-sm font-medium">
                                        {t("pages.turn.settings.interfaces")}
                                    </h3>
                                    <Button
                                        type="button"
                                        variant="outline"
                                        size="sm"
                                        onClick={() =>
                                            append({ transport: "udp", listen: "0.0.0.0:3478", external: "" })
                                        }
                                    >
                                        <Plus className="mr-1 h-4 w-4" />
                                        {t("pages.turn.settings.addInterface")}
                                    </Button>
                                </div>
                                {fields.length === 0 && (
                                    <p className="text-sm italic text-muted-foreground">
                                        {t("pages.turn.settings.noInterfaces")}
                                    </p>
                                )}
                                {fields.map((item, index) => (
                                    <div
                                        key={item.id}
                                        className="grid items-end gap-3 rounded-md border p-3 md:grid-cols-[8rem_1fr_1fr_auto]"
                                    >
                                        <FormField
                                            control={form.control}
                                            name={`interfaces.${index}.transport`}
                                            render={({ field }) => (
                                                <FormItem>
                                                    <FormLabel>{t("pages.turn.settings.transport")}</FormLabel>
                                                    <Select onValueChange={field.onChange} value={field.value}>
                                                        <FormControl>
                                                            <SelectTrigger>
                                                                <SelectValue />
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
                                                        <Input {...field} placeholder="203.0.113.10:3478" />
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
                                            aria-label={t("pages.setupWizard.turn.removeInterface")}
                                            onClick={() => remove(index)}
                                        >
                                            <Trash2 className="h-4 w-4" />
                                        </Button>
                                    </div>
                                ))}
                            </div>

                            <div className="flex flex-wrap items-center justify-between gap-2 border-t pt-3">
                                <p className="text-xs text-muted-foreground">
                                    {t("pages.setupWizard.turn.lanHint")}
                                </p>
                                <Button
                                    type="submit"
                                    disabled={updateTurnSettings.isPending || !turnSettings}
                                >
                                    {updateTurnSettings.isPending ? (
                                        <Loader2 className="mr-1 h-4 w-4 animate-spin" />
                                    ) : (
                                        <Save className="mr-1 h-4 w-4" />
                                    )}
                                    {t("common.save")}
                                </Button>
                            </div>
                        </form>
                    </Form>
                </CardContent>
            </Card>
        </div>
    )
}
