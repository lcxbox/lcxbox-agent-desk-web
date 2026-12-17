import type { UseFormReturn } from "react-hook-form"
import { useTranslation } from "react-i18next"

import { Checkbox } from "@/components/ui/checkbox"
import {
    FormControl,
    FormField,
    FormItem,
    FormLabel,
    FormMessage,
} from "@/components/ui/form"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import {
    Select,
    SelectContent,
    SelectItem,
    SelectTrigger,
    SelectValue,
} from "@/components/ui/select"
import { Slider } from "@/components/ui/slider"
import { TabsContent } from "@/components/ui/tabs"
import type {
    EncoderInputLimits,
    RemoteAccessInitializedData,
    OperationSystemEnum,
    Resolution,
    VideoEncoderCapabilityWireItem,
    VideoEncoderId,
} from "@/services/types"
import {
    classifyVideoEncoderCapabilities,
    type DeskConfigFormSettings,
} from "./desk-config-model"

type DeskConfigAdvancedTabProps = {
    adaptiveBitrateEnabled: boolean
    adaptiveQualityEnabled: boolean
    form: UseFormReturn<DeskConfigFormSettings>
    initData: RemoteAccessInitializedData | null
    onAdaptiveBitrateChange: (enabled: boolean) => void
    onAdaptiveQualityChange: (enabled: boolean) => void
}

export function DeskConfigAdvancedTab({
    adaptiveBitrateEnabled,
    adaptiveQualityEnabled,
    form,
    initData,
    onAdaptiveBitrateChange,
    onAdaptiveQualityChange,
}: DeskConfigAdvancedTabProps) {
    const { t } = useTranslation()
    const captureMode = form.watch("image_capture")
    const capabilities = initData?.session_settings_capabilities
    const deviceName = form.watch("video_device_name")
    const display = captureMode
        ? initData?.video_device_list?.[captureMode]?.find(
            candidate => candidate.device_name === deviceName,
        )
        : undefined
    const sourceResolution = display?.current_capture_resolution ?? (
        display && display.desktop_coordinates.right > display.desktop_coordinates.left
            && display.desktop_coordinates.bottom > display.desktop_coordinates.top
            ? {
                width: display.desktop_coordinates.right - display.desktop_coordinates.left,
                height: display.desktop_coordinates.bottom - display.desktop_coordinates.top,
            }
            : undefined
    )
    const encoderState = classifyVideoEncoderCapabilities(
        initData?.video_encoder_capabilities,
        initData?.video_encoder_list ?? [],
    )
    const videoEncoderOptions = compatibleVideoEncoderOptions(
        initData?.video_encoder_list ?? [],
        initData?.video_encoder_capabilities,
    )

    const encoderCompatible = (settingName: string) => {
        if (!sourceResolution) return true
        const id = encoderIdForSetting(settingName)
        if (!id || encoderState.kind !== "supported") return true
        const capability = encoderState.capabilities.find(item => item.id === id)
        if (!capability || capability.input_support === "RuntimeProbeRequired") return true
        return limitsAcceptResolution(capability.input_support.Known, sourceResolution)
    }

    return (
        <TabsContent className="space-y-4 pt-4" value="advanced">
            <FormField
                control={form.control}
                name="video_encoder"
                render={({ field }) => {
                    const currentValue = field.value || "auto"
                    return (
                        <FormItem>
                            <FormLabel>{t("pages.desk.videoEncoder")}</FormLabel>
                            <Select
                                disabled={capabilities?.video_encoder === "unsupported"}
                                defaultValue={currentValue}
                                key={`video-encoder-${currentValue}`}
                                onValueChange={(value) => {
                                    field.onChange(value === "auto" ? null : value)
                                }}
                            >
                                <FormControl>
                                    <SelectTrigger>
                                        <SelectValue placeholder={t("pages.desk.autoBackendControl")} />
                                    </SelectTrigger>
                                </FormControl>
                                <SelectContent>
                                    <SelectItem value="auto">
                                        {t("pages.desk.autoBackendControl")}
                                    </SelectItem>
                                    {videoEncoderOptions.map(({ id, settingName }) => (
                                        <SelectItem
                                            disabled={!encoderCompatible(settingName)}
                                            key={id}
                                            value={id}
                                        >
                                            {id}
                                            {!encoderCompatible(settingName)
                                                ? ` — ${t("pages.desk.mediaPipeline.unsupportedAtResolution")}`
                                                : ""}
                                        </SelectItem>
                                    ))}
                                </SelectContent>
                            </Select>
                            <FormMessage />
                        </FormItem>
                    )
                }}
            />

            {shouldShowWaylandControlMode(initData?.operation_system) && (
                <FormField
                    control={form.control}
                    name="wayland_control_mode"
                    render={({ field }) => {
                        const currentValue = field.value || "auto"
                        return (
                            <FormItem>
                                <FormLabel>{t("pages.desk.waylandControlMode")}</FormLabel>
                                <Select
                                    defaultValue={currentValue}
                                    key={`wayland-control-${currentValue}`}
                                    onValueChange={field.onChange}
                                >
                                    <FormControl>
                                        <SelectTrigger>
                                            <SelectValue placeholder={t("pages.desk.autoBackendControl")} />
                                        </SelectTrigger>
                                    </FormControl>
                                    <SelectContent>
                                        <SelectItem value="auto">{t("pages.desk.autoBackendControl")}</SelectItem>
                                        <SelectItem value="portal">portal</SelectItem>
                                        <SelectItem value="uinput">uinput</SelectItem>
                                        <SelectItem value="none">none</SelectItem>
                                    </SelectContent>
                                </Select>
                                <FormMessage />
                            </FormItem>
                        )
                    }}
                />
            )}

            <FormField
                control={form.control}
                name="video_quality"
                render={({ field }) => (
                    <FormItem className="pt-2">
                        <FormLabel className="flex justify-between">
                            <span>
                                {t("pages.desk.videoQuality")} ({t("pages.desk.videoQualityDescription")})
                            </span>
                            <span className="text-muted-foreground">{field.value}</span>
                        </FormLabel>
                        <FormControl>
                            <Slider
                                className="py-2"
                                disabled={capabilities?.video_quality === "unsupported"}
                                max={63}
                                min={0}
                                onValueChange={(values) => field.onChange(values[0])}
                                step={1}
                                value={[field.value ?? 22]}
                            />
                        </FormControl>
                        <FormMessage />
                    </FormItem>
                )}
            />

            <div className="flex flex-row items-start space-x-3 rounded-md border p-2">
                <Checkbox
                    checked={adaptiveQualityEnabled}
                    disabled={capabilities?.video_quality === "unsupported"}
                    id="adaptive-quality-toggle"
                    onCheckedChange={(checked) => {
                        onAdaptiveQualityChange(checked === true)
                    }}
                />
                <div className="space-y-1 leading-none">
                    <Label htmlFor="adaptive-quality-toggle">
                        {t("pages.desk.adaptiveQuality")}
                    </Label>
                    <p className="text-xs text-muted-foreground">
                        {t("pages.desk.adaptiveQualityDescription")}
                    </p>
                </div>
            </div>

            <div className="flex flex-row items-start space-x-3 rounded-md border p-2">
                <Checkbox
                    checked={adaptiveBitrateEnabled}
                    disabled={capabilities?.adaptive_bitrate === "unsupported"}
                    id="adaptive-bitrate-toggle"
                    onCheckedChange={(checked) => {
                        onAdaptiveBitrateChange(checked === true)
                    }}
                />
                <div className="space-y-1 leading-none">
                    <Label htmlFor="adaptive-bitrate-toggle">
                        {t("pages.desk.adaptiveBitrateCap")}
                    </Label>
                    <p className="text-xs text-muted-foreground">
                        {t("pages.desk.adaptiveBitrateCapDescription")}
                    </p>
                </div>
            </div>

            <FormField
                control={form.control}
                name="video_fps"
                render={({ field }) => (
                    <FormItem>
                        <FormLabel>{t("pages.desk.maxFps")}</FormLabel>
                        <FormControl>
                            <Input
                                {...field}
                                disabled={capabilities?.video_fps === "unsupported"}
                                min={1}
                                onChange={(event) => {
                                    const value = event.target.value
                                    if (value === "") {
                                        field.onChange(undefined)
                                        return
                                    }
                                    const number = Number(value)
                                    field.onChange(number <= 0 ? undefined : number)
                                }}
                                placeholder={t("pages.desk.autoBackendControl")}
                                type="number"
                                value={field.value ?? ""}
                            />
                        </FormControl>
                        <FormMessage />
                    </FormItem>
                )}
            />

            <FormField
                control={form.control}
                name="enable_dirty_rect"
                render={({ field }) => (
                    <FormItem className="flex flex-row items-start space-y-0 space-x-3 rounded-md border p-2">
                        <FormControl>
                            <Checkbox
                                checked={field.value ?? true}
                                disabled={capabilities?.enable_dirty_rect === "unsupported"}
                                onCheckedChange={field.onChange}
                            />
                        </FormControl>
                        <div className="space-y-1 leading-none">
                            <FormLabel>{t("pages.desk.enableDirtyRect")}</FormLabel>
                            <p className="text-xs text-muted-foreground">
                                {t("pages.desk.enableDirtyRectDescription")}
                            </p>
                        </div>
                    </FormItem>
                )}
            />
        </TabsContent>
    )
}

export function shouldShowWaylandControlMode(
    operationSystem: OperationSystemEnum | undefined,
): boolean {
    return operationSystem === "Linux"
}

export function encoderIdForSetting(settingName: string): VideoEncoderId | undefined {
    switch (settingName.toUpperCase()) {
        case "X264": return "X264"
        case "H264":
        case "OPENH264": return "OpenH264"
        case "VP8": return "VP8"
        case "VP9": return "VP9"
        case "AV1": return "AV1"
        default: return undefined
    }
}

export function compatibleVideoEncoderOptions(
    settingNames: ReadonlyArray<string>,
    capabilities?: ReadonlyArray<VideoEncoderCapabilityWireItem> | null,
): Array<{ id: VideoEncoderId; settingName: string }> {
    const baseOptions = canonicalVideoEncoderOptions(settingNames)
    const state = classifyVideoEncoderCapabilities(capabilities, settingNames)
    if (state.kind === "omitted") return baseOptions
    if (state.kind !== "supported") return []
    const allowed = new Set(state.knownIds)
    return baseOptions.filter((option) => allowed.has(option.id))
}

export function canonicalVideoEncoderOptions(
    settingNames: ReadonlyArray<string>,
): Array<{ id: VideoEncoderId; settingName: string }> {
    const seen = new Set<VideoEncoderId>()
    const options: Array<{ id: VideoEncoderId; settingName: string }> = []
    for (const settingName of settingNames) {
        const id = encoderIdForSetting(settingName)
        if (!id || seen.has(id)) continue
        seen.add(id)
        options.push({ id, settingName })
    }
    return options
}

export function limitsAcceptResolution(limits: EncoderInputLimits, source: Resolution): boolean {
    if (source.width <= 0 || source.height <= 0) return false
    if (limits.width_alignment > 1 && source.width % limits.width_alignment !== 0) return false
    if (limits.height_alignment > 1 && source.height % limits.height_alignment !== 0) return false
    const maximum = source.width >= source.height
        ? limits.max_landscape
        : limits.max_portrait
    return !maximum || (source.width <= maximum.width && source.height <= maximum.height)
}
