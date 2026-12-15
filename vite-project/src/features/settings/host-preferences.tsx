import { useSettingsDraft } from "@/features/flags/settings-drafts"
import { useQueryClient } from "@tanstack/react-query"
import { useState } from "react"
import { useTranslation } from "react-i18next"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { SelectItem } from "@/components/ui/select"
import { SelectField } from "@/components/ui/select-field"
import { Switch } from "@/components/ui/switch"
import { useToast } from "@/hooks/use-toast"
import type { DesktopPatch, TerminalPatch } from "@/services/types"
import { useQueryDesktopPreferences, queryDesktopPreferencesQueryKey } from "@/services/hooks/settingsController/useQueryDesktopPreferences"
import { useUpdateDesktopPreferences } from "@/services/hooks/settingsController/useUpdateDesktopPreferences"
import { useQueryTerminalPreferences, queryTerminalPreferencesQueryKey } from "@/services/hooks/settingsController/useQueryTerminalPreferences"
import { useUpdateTerminalPreferences } from "@/services/hooks/settingsController/useUpdateTerminalPreferences"

function pendingChanges<T extends object>(patch: T, saved?: Partial<T>): T {
    if (!saved) return {} as T
    return Object.fromEntries(Object.entries(patch).filter(([key, value]) =>
        JSON.stringify(value ?? null) !== JSON.stringify(saved[key as keyof T] ?? null))) as T
}

function Retry({ loading, retry }: { loading: boolean, retry: () => void }) {
    const { t } = useTranslation()
    return loading ? <div role="status" className="h-16 animate-pulse bg-muted" /> :
        <Button variant="outline" onClick={retry}>{t("settings.choice.retry")}</Button>
}

export function DesktopPreferences() {
    const { t } = useTranslation()
    const { toast } = useToast()
    const client = useQueryClient()
    const query = useQueryDesktopPreferences()
    const update = useUpdateDesktopPreferences()
    const [patch, setPatch] = useState<DesktopPatch>({})
    const changes = pendingChanges(patch, query.data?.data)
    useSettingsDraft(Object.keys(changes).length > 0)
    if (!query.data?.data) return <Retry loading={query.isLoading} retry={() => query.refetch()} />
    const current = { ...query.data.data, ...patch }
    const audio = current.audio_device
    return <form onSubmit={async e => {
        e.preventDefault()
        try {
            const saved = await update.mutateAsync({ data: changes })
            client.setQueryData(queryDesktopPreferencesQueryKey(), saved)
            setPatch({})
            toast({title: t("pages.system.settings.success")})
        } catch (error) {
            toast({ variant: "destructive", title: String(error) })
        }
    }}>
        <fieldset disabled={update.isPending || query.isFetching} className="grid gap-4 md:grid-cols-2">
            <legend className="mb-4 font-medium">{t("settings.choice.desktop")}</legend>
            <label className="grid gap-1 text-sm" data-setting-key="desk.video_device_name">
                {t("settings.choice.video_device_name")}
                <Input value={current.video_device_name} placeholder={t("settings.choice.default")}
                    onChange={e => setPatch({...patch, video_device_name:e.target.value})}/>
            </label>
            {(["image_capture", "video_encoder", "audio_capture", "audio_encoder"] as const).map(key => {
                const choices = current[`${key}s` as const]
                const selected = current[key] ?? null
                return <label key={key} data-setting-key={`desk.${key}`} className="grid gap-1 text-sm">
                    {t(`settings.choice.${key}`)}
                    <SelectField value={selected ?? "default"}
                        onValueChange={value => setPatch({...patch, [key]: value === "default" ? null : value})}>
                        <SelectItem value="default">{t("settings.choice.default")}</SelectItem>
                        {selected && !choices.includes(selected) && <SelectItem value={selected} disabled>{selected}</SelectItem>}
                        {choices.map(v => <SelectItem key={v} value={v}>{v === "H264" ? "OpenH264" : v}</SelectItem>)}
                    </SelectField>
                </label>
            })}
            {(["video_quality","video_fps"] as const).map(key =>
                <label key={key} data-setting-key={`desk.${key}`} className="grid gap-1 text-sm">{t(`settings.choice.${key}`)}
                    <Input type="number" min={key === "video_quality" ? 0 : 1} max={key === "video_quality" ? 63 : 4294967295}
                        required value={Number.isNaN(current[key]) ? "" : current[key]}
                        onChange={e => setPatch({...patch,[key]:e.target.valueAsNumber})}/>
                </label>)}
            <label data-setting-key="desk.audio_device" className="grid gap-1 text-sm">{t("settings.choice.flow")}
                <SelectField value={audio?.audio_data_flow ?? "default"} onValueChange={value =>
                    setPatch({...patch,audio_device:value === "default" ? null : {audio_data_flow:value === "Render" ? "Render" : "Capture"}})}>
                    {(["default","Render","Capture"] as const).map(flow => <SelectItem key={flow} value={flow}>{t(`settings.choice.${flow}`)}</SelectItem>)}
                </SelectField>
            </label>
            {current.wayland_supported && <label data-setting-key="desk.wayland_control_mode" className="grid gap-1 text-sm">{t("settings.choice.wayland_control_mode")}
                <SelectField value={current.wayland_control_mode ?? "default"} onValueChange={v => setPatch({...patch,wayland_control_mode:v === "default" ? null : v})}>
                    <SelectItem value="default">{t("settings.choice.default")}</SelectItem>
                    {["auto","none","uinput","portal"].map(v => <SelectItem key={v} value={v}>{v}</SelectItem>)}
                </SelectField>
            </label>}
            {audio && <label className="grid gap-1 text-sm">{t("settings.choice.device")}
                <Input value={audio.audio_device_id ?? ""} placeholder={t("settings.choice.default")}
                    onChange={e => setPatch({...patch,audio_device:{...audio,audio_device_id:e.target.value || null}})}/>
            </label>}
            {(["show_mouse","enable_dirty_rect","adaptive_bitrate"] as const).map(key =>
                <label key={key} data-setting-key={`desk.${key}`} className="flex items-center justify-between gap-2 text-sm">{t(`settings.choice.${key}`)}
                    <Switch checked={current[key]} onCheckedChange={v => setPatch({...patch,[key]:v})}/>
                </label>)}
            <Button className="w-fit" type="submit" disabled={!Object.keys(changes).length}>{t("settings.choice.save")}</Button>
        </fieldset>
    </form>
}

export function TerminalPreferences() {
    const { t } = useTranslation()
    const { toast } = useToast()
    const client = useQueryClient()
    const query = useQueryTerminalPreferences()
    const update = useUpdateTerminalPreferences()
    const [patch, setPatch] = useState<TerminalPatch>({})
    const changes = pendingChanges(patch, query.data?.data)
    useSettingsDraft(Object.keys(changes).length > 0)
    if (!query.data?.data) return <Retry loading={query.isLoading} retry={() => query.refetch()} />
    const { commands, current_terminal } = {...query.data.data,...patch}
    const value = JSON.stringify(current_terminal ?? null)
    return <div className="flex flex-wrap items-end gap-3">
        <label data-setting-key="terminal.current_terminal" className="grid gap-1 text-sm">{t("settings.choice.terminal")}
            <SelectField value={value} disabled={query.isFetching || update.isPending}
                onValueChange={v => setPatch({current_terminal: commands.find(c => JSON.stringify(c) === v) ?? null})}>
                <SelectItem value="null">{t("settings.choice.default")}</SelectItem>
                {current_terminal && !commands.some(c => JSON.stringify(c) === value) && <SelectItem value={value} disabled>{current_terminal.join(" ")}</SelectItem>}
                {commands.map(c => <SelectItem key={JSON.stringify(c)} value={JSON.stringify(c)}>{c.join(" ")}</SelectItem>)}
            </SelectField>
        </label>
        <Button disabled={changes.current_terminal === undefined || update.isPending || query.isFetching}
            onClick={async () => {
                try {
                    const saved = await update.mutateAsync({ data: changes })
                    client.setQueryData(queryTerminalPreferencesQueryKey(), saved)
                    setPatch({})
                    toast({title: t("pages.system.settings.success")})
                } catch (error) {
                    toast({ variant: "destructive", title: String(error) })
                }
            }}>{t("settings.choice.save")}</Button>
    </div>
}
