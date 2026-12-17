import type {
    AudioDevice,
    AudioEncoderId,
    DisplayInfo,
    EncoderInputLimits,
    OperationSystemEnum,
    RemoteAccessInitializedData,
    RemoteSessionSettings,
    SelectedAudioDevice,
    VideoEncoderCapability,
    VideoEncoderCapabilityWireItem,
    VideoEncoderId,
} from "@/services/types"
import type { DeskDevicePreferencesV1 } from "./desk-preferences"

export type DeskConfigFormSettings = {
    enable_audio: boolean
    adaptive_web_page_resolution: boolean
    audio_capture: string | null
    audio_device: SelectedAudioDevice | null
    audio_encoder: AudioEncoderId | null
    enable_dirty_rect: boolean
    image_capture: string
    show_mouse: boolean
    video_device_name: string
    video_encoder: VideoEncoderId | null
    video_fps?: number
    video_quality: number
    wayland_control_mode: "auto" | "none" | "uinput" | "portal"
}

export type DeskConfigSubmission = RemoteSessionSettings & {
    adaptive_web_page_resolution: boolean
    wayland_control_mode: DeskConfigFormSettings["wayland_control_mode"]
}

export const DESK_CONFIG_DEFAULTS: DeskConfigFormSettings = {
    adaptive_web_page_resolution: true,
    audio_capture: null,
    audio_device: null,
    audio_encoder: null,
    enable_audio: true,
    enable_dirty_rect: true,
    image_capture: "",
    show_mouse: true,
    video_device_name: "",
    video_encoder: null,
    video_fps: undefined,
    video_quality: 22,
    wayland_control_mode: "auto",
}

/** Host suggestions remain authoritative until this browser has saved a choice. */
export function preferSavedDeskValue<T>(
    preferences: DeskDevicePreferencesV1 | null,
    saved: T,
    suggested: T,
): T {
    return preferences === null ? suggested : saved
}

export function formatDisplayLabel(device: DisplayInfo): string {
    const name = device.display_device_name ?? device.device_name
    const coordinates = device.desktop_coordinates
    const width = coordinates.right - coordinates.left
    const height = coordinates.bottom - coordinates.top
    return `${name} (${width}x${height})`
}

export function canEnableAdaptiveResolution(
    selectedDeviceName: string | undefined | null,
    virtualDisplayDeviceName: string | undefined | null,
    physicalDisplayModeSupported = false,
    physicalDisplayAvailable = false,
): boolean {
    return !!selectedDeviceName && (
        selectedDeviceName === virtualDisplayDeviceName
        || (physicalDisplayModeSupported && physicalDisplayAvailable)
    )
}

export function adaptiveSelectionKey(captureBackend: string, deviceName: string): string {
    return `${captureBackend}\u0000${deviceName}`
}

export function hasNoDisplaysForMode(
    selectedImageCapture: string | undefined | null,
    videoDeviceList: ReadonlyArray<DisplayInfo> | undefined | null,
): boolean {
    return (
        !!selectedImageCapture
        && (!videoDeviceList || videoDeviceList.length === 0)
    )
}

export function shouldShowNoDisplayWarning(
    captureUnavailable: boolean,
    noDisplaysForMode: boolean,
): boolean {
    return noDisplaysForMode && !captureUnavailable
}

export function shouldShowAdminPrivilegeWarning(
    isAdmin: boolean | undefined,
    operationSystem: OperationSystemEnum | undefined,
): boolean {
    // macOS desktop hosts are expected to run in the signed-in user's
    // session. Their capabilities are controlled by TCC permissions rather
    // than by running the server as root, so the generic admin warning does
    // not apply there.
    return isAdmin === false && operationSystem !== "Mac"
}

export function pickDefaultDeviceName(
    devices: ReadonlyArray<DisplayInfo>,
): string {
    if (devices.length === 0) return ""

    const primary = devices.find((device) => {
        const coordinates = device.desktop_coordinates
        return coordinates.left === 0 && coordinates.top === 0
    })
    return (primary ?? devices[0]).device_name ?? ""
}

const CAPTURE_PREFERRED_ORDER = [
    "WGC",
    "DXGI",
    "GDI",
    "WAYLANDPORTAL",
    "X11",
] as const

export function orderCaptureModes(modes: ReadonlyArray<string>): string[] {
    return [
        ...CAPTURE_PREFERRED_ORDER.filter((mode) => modes.includes(mode)),
        ...modes
            .filter((mode) => !CAPTURE_PREFERRED_ORDER.includes(
                mode as typeof CAPTURE_PREFERRED_ORDER[number],
            ))
            .sort(),
    ]
}

export interface CaptureTargetNormalization {
    effectiveMode: string
    effectiveDeviceName: string
    staleMode: string | null
    staleDevice: string | null
    hasUsableCaptureTarget: boolean
}

export type VideoDeviceMap = Readonly<Record<string, ReadonlyArray<DisplayInfo>>>

export function normalizeCaptureTarget(
    savedMode: string | undefined | null,
    savedDeviceName: string | undefined | null,
    videoDeviceList: VideoDeviceMap | undefined | null,
): CaptureTargetNormalization {
    const devicesByMode = videoDeviceList ?? {}
    const usableModes = orderCaptureModes(Object.keys(devicesByMode))
        .filter((mode) => (devicesByMode[mode]?.length ?? 0) > 0)
    const requestedMode = savedMode ?? ""
    const effectiveMode = requestedMode
        && usableModes.includes(requestedMode)
        ? requestedMode
        : usableModes[0] ?? ""
    const devices = effectiveMode ? devicesByMode[effectiveMode] ?? [] : []
    const requestedDevice = savedDeviceName ?? ""
    const effectiveDeviceName = requestedDevice
        && devices.some((device) => device.device_name === requestedDevice)
        ? requestedDevice
        : pickDefaultDeviceName(devices)

    return {
        effectiveMode,
        effectiveDeviceName,
        staleMode: requestedMode && requestedMode !== effectiveMode
            ? requestedMode
            : null,
        staleDevice: requestedDevice && requestedDevice !== effectiveDeviceName
            ? requestedDevice
            : null,
        hasUsableCaptureTarget: !!effectiveMode && !!effectiveDeviceName,
    }
}

export function canConnectCaptureTarget(
    mode: string | undefined | null,
    deviceName: string | undefined | null,
    videoDeviceList: VideoDeviceMap | undefined | null,
): boolean {
    if (!mode || !deviceName || !videoDeviceList) return false
    return (videoDeviceList[mode] ?? [])
        .some((device) => device.device_name === deviceName)
}

export type AudioDeviceMap = Readonly<Record<string, ReadonlyArray<AudioDevice>>>

/**
 * A host advertises one capture-mode key per compiled audio backend, so the
 * map stays non-empty even on a machine without a single sound device (a
 * Windows box with no audio hardware still reports `{ WASAPI: [] }`). Only a
 * mode that actually enumerates devices can drive a capture pipeline.
 */
export function usableAudioCaptureModes(
    audioDeviceList: AudioDeviceMap | undefined | null,
): string[] {
    const devicesByMode = audioDeviceList ?? {}
    return Object.keys(devicesByMode)
        .filter((mode) => (devicesByMode[mode]?.length ?? 0) > 0)
}

export function hasUsableAudioDevices(
    audioDeviceList: AudioDeviceMap | undefined | null,
): boolean {
    return usableAudioCaptureModes(audioDeviceList).length > 0
}

export function resolveAudioCaptureMode(
    preferred: string | null | undefined,
    suggested: string | null | undefined,
    audioDeviceList: AudioDeviceMap | undefined | null,
): string | null {
    const usable = usableAudioCaptureModes(audioDeviceList)
    for (const candidate of [preferred, suggested]) {
        if (candidate && usable.includes(candidate)) return candidate
    }
    return usable[0] ?? null
}

/**
 * Whether this session can carry audio at all: the browser must be allowed to
 * play system audio, the host must accept a controller-owned audio toggle, and
 * it must expose both a real capture device and an encoder for it.
 */
export function isAudioCapabilityAvailable(
    initData: RemoteAccessInitializedData | null | undefined,
    systemAudioAllowed: boolean,
): boolean {
    if (!initData || !systemAudioAllowed) return false
    return initData.session_settings_capabilities.capture_audio !== "unsupported"
        && hasUsableAudioDevices(initData.audio_device_list)
        && (initData.audio_encoder_list?.length ?? 0) > 0
}

export function videoEncoderId(value: string | null | undefined): VideoEncoderId | null {
    switch (value?.toUpperCase()) {
        case "X264": return "X264"
        case "H264":
        case "OPENH264": return "OpenH264"
        case "VP8": return "VP8"
        case "VP9": return "VP9"
        case "AV1": return "AV1"
        default: return null
    }
}

export function parseKnownVideoEncoderCapability(
    item: VideoEncoderCapabilityWireItem,
): VideoEncoderCapability | null {
    if (!item || typeof item !== "object") return null
    const candidate = item as { id?: unknown; input_support?: unknown }
    if (typeof candidate.id !== "string") return null
    const knownId = videoEncoderId(candidate.id)
    if (!knownId || candidate.id !== knownId) return null
    const support = candidate.input_support
    if (support === "RuntimeProbeRequired") {
        return { id: knownId, input_support: "RuntimeProbeRequired" }
    }
    if (
        support
        && typeof support === "object"
        && "Known" in support
        && support.Known
        && typeof support.Known === "object"
    ) {
        const limits = support.Known as {
            width_alignment?: unknown
            height_alignment?: unknown
        }
        if (
            typeof limits.width_alignment === "number"
            && typeof limits.height_alignment === "number"
        ) {
            return {
                id: knownId,
                input_support: { Known: support.Known as EncoderInputLimits },
            }
        }
    }
    return null
}

export type VideoEncoderCapabilityState =
    | { kind: "omitted" }
    | { kind: "explicit_empty" }
    | { kind: "all_unknown" }
    | {
        kind: "supported"
        capabilities: VideoEncoderCapability[]
        knownIds: VideoEncoderId[]
    }

/**
 * Classify `RemoteAccessInitializedData.video_encoder_capabilities` into its
 * four forward-compatibility states:
 *   - `omitted`: legacy host (`undefined` / `null`) -> fall back to `video_encoder_list`
 *   - `explicit_empty`: host sent `[]` -> no compatible encoders
 *   - `all_unknown`: every advertised item was unknown -> no compatible encoders
 *   - `supported`: intersect known capability IDs with `video_encoder_list`
 */
export function classifyVideoEncoderCapabilities(
    capabilities: ReadonlyArray<VideoEncoderCapabilityWireItem> | null | undefined,
    availableList: ReadonlyArray<string>,
): VideoEncoderCapabilityState {
    if (capabilities == null) return { kind: "omitted" }
    if (capabilities.length === 0) return { kind: "explicit_empty" }

    const parsed = capabilities
        .map(parseKnownVideoEncoderCapability)
        .filter((item): item is VideoEncoderCapability => item !== null)
    if (parsed.length === 0) return { kind: "all_unknown" }

    const availableIds = new Set(
        availableList
            .map(videoEncoderId)
            .filter((value): value is VideoEncoderId => value !== null),
    )
    const seen = new Set<VideoEncoderId>()
    const knownIds: VideoEncoderId[] = []
    for (const capability of parsed) {
        if (availableIds.has(capability.id) && !seen.has(capability.id)) {
            seen.add(capability.id)
            knownIds.push(capability.id)
        }
    }
    return { kind: "supported", capabilities: parsed, knownIds }
}

export function hasCompatibleVideoEncoder(
    initData: RemoteAccessInitializedData | null | undefined,
): boolean {
    if (!initData) return false
    return resolveVideoEncoder(
        null,
        initData.suggested_session_settings?.video_encoder,
        initData.video_encoder_list ?? [],
        initData.video_encoder_capabilities,
    ) !== null
}

export function resolveVideoEncoder(
    preferred: string | null | undefined,
    suggested: string | null | undefined,
    available: ReadonlyArray<string>,
    capabilities?: ReadonlyArray<VideoEncoderCapabilityWireItem> | null,
): VideoEncoderId | null {
    const state = classifyVideoEncoderCapabilities(capabilities, available)
    if (state.kind === "explicit_empty" || state.kind === "all_unknown") {
        return null
    }
    const eligible = state.kind === "supported"
        ? state.knownIds
        : available
            .map(videoEncoderId)
            .filter((value): value is VideoEncoderId => value !== null)
    if (eligible.length === 0) return null

    const eligibleSet = new Set(eligible)
    for (const candidate of [videoEncoderId(preferred), videoEncoderId(suggested)]) {
        if (candidate && eligibleSet.has(candidate)) return candidate
    }
    return eligible[0] ?? null
}

export function resolveAudioEncoder(
    preferred: string | null | undefined,
    suggested: string | null | undefined,
    available: ReadonlyArray<string>,
): AudioEncoderId | null {
    const candidates = [preferred, suggested, ...available]
    return candidates.some((value) => value?.toLowerCase() === "opus")
        && available.some((value) => value.toLowerCase() === "opus")
        ? "Opus"
        : null
}

/**
 * Convert nullable "auto" form values into a complete wire configuration and
 * pin host-unsupported fields to the host suggestion. This keeps the browser
 * controller capability-driven (not OS-name-driven), including Android hosts
 * whose FPS/quality/capture source are fixed.
 */
export function resolveExecutableDeskConfig(
    values: DeskConfigFormSettings,
    initData: RemoteAccessInitializedData,
): DeskConfigFormSettings {
    const suggested = initData.suggested_session_settings
    const capabilities = initData.session_settings_capabilities
    const fixed = <K extends keyof typeof capabilities>(key: K) => (
        capabilities[key] === "unsupported"
    )
    const resolved = { ...values }

    if (fixed("image_capture") && suggested.image_capture) {
        resolved.image_capture = suggested.image_capture
    }
    if (fixed("video_device_name") && suggested.video_device_name) {
        resolved.video_device_name = suggested.video_device_name
    }
    if (fixed("show_mouse")) resolved.show_mouse = suggested.show_mouse
    if (fixed("video_quality")) resolved.video_quality = suggested.video_quality
    if (fixed("video_fps")) resolved.video_fps = suggested.video_fps
    if (fixed("enable_dirty_rect")) {
        resolved.enable_dirty_rect = suggested.enable_dirty_rect
    }
    if (fixed("capture_audio")) resolved.enable_audio = suggested.capture_audio

    resolved.video_encoder = resolveVideoEncoder(
        fixed("video_encoder") ? null : resolved.video_encoder,
        suggested.video_encoder,
        initData.video_encoder_list,
        initData.video_encoder_capabilities,
    )

    if (resolved.enable_audio) {
        resolved.audio_capture = resolveAudioCaptureMode(
            fixed("audio_capture") ? suggested.audio_capture : resolved.audio_capture,
            suggested.audio_capture,
            initData.audio_device_list,
        )
        const devices = resolved.audio_capture
            ? initData.audio_device_list[resolved.audio_capture] ?? []
            : []
        const preferredDevice = fixed("audio_device")
            ? suggested.audio_device
            : resolved.audio_device
        const fallbackDevice = devices.find((device) => device.default) ?? devices[0]
        resolved.audio_device = preferredDevice && devices.some((device) => (
            device.data_flow === preferredDevice.audio_data_flow
            && (preferredDevice.audio_device_id === null
                || device.id === preferredDevice.audio_device_id)
        ))
            ? preferredDevice
            : suggested.audio_device && devices.some((device) => (
                device.data_flow === suggested.audio_device?.audio_data_flow
                && (suggested.audio_device.audio_device_id === null
                    || device.id === suggested.audio_device.audio_device_id)
            ))
                ? suggested.audio_device
                : fallbackDevice
                    ? {
                        audio_data_flow: fallbackDevice.data_flow,
                        audio_device_id: null,
                    }
                    : null
        resolved.audio_encoder = resolveAudioEncoder(
            fixed("audio_encoder") ? null : resolved.audio_encoder,
            suggested.audio_encoder,
            initData.audio_encoder_list,
        )
        // A host can advertise an audio backend with nothing behind it, and a
        // host-fixed `capture_audio` suggestion is no guarantee either. Without
        // a complete capture/device/encoder triple the wire settings cannot
        // describe an audio pipeline, so fall back to a video-only session
        // instead of an unusable configuration the host would reject.
        if (!resolved.audio_capture
            || !resolved.audio_device
            || !resolved.audio_encoder) {
            resolved.enable_audio = false
        }
    }

    return resolved
}

export function toRemoteSessionSettings(
    values: DeskConfigFormSettings,
    adaptiveBitrate: boolean,
): DeskConfigSubmission {
    const videoFps = values.video_fps == null
        ? 60
        : Number(values.video_fps)

    if (!values.image_capture || !values.video_device_name || !values.video_encoder) {
        throw new Error("incomplete executable video settings")
    }
    if (values.enable_audio
        && (!values.audio_capture || !values.audio_device || !values.audio_encoder)) {
        throw new Error("incomplete executable audio settings")
    }

    return {
        adaptive_bitrate: adaptiveBitrate,
        audio: values.enable_audio ? {
            audio_capture: values.audio_capture!,
            audio_device: values.audio_device!,
            audio_encoder: values.audio_encoder!,
        } : null,
        enable_dirty_rect: values.enable_dirty_rect,
        image_capture: values.image_capture,
        show_mouse: values.show_mouse,
        video_device_name: values.video_device_name,
        video_encoder: values.video_encoder,
        video_fps: videoFps > 0 ? videoFps : 60,
        video_quality: Number(values.video_quality),
        adaptive_web_page_resolution: values.adaptive_web_page_resolution,
        wayland_control_mode: values.wayland_control_mode,
    }
}

/**
 * Saved in the device preferences instead of the virtual display's GDI name.
 * Windows hands the IDD the next `\\.\DISPLAYn` every time it is re-created
 * (each session after an idle period), so the GDI name of last session's
 * virtual display never matches the next one.
 */
export const VIRTUAL_DISPLAY_DEVICE = "lcxbox:virtual-display"

/**
 * The display a saved `videoDeviceName` means on this host now. The virtual
 * display placeholder resolves to the current virtual display; without one it
 * stays the placeholder, which no display matches (a stale saved display).
 */
export function resolveSavedDeviceName(
    saved: string | null | undefined,
    virtualDisplayName: string | null | undefined,
): string | null | undefined {
    if (saved !== VIRTUAL_DISPLAY_DEVICE) return saved
    return virtualDisplayName || saved
}

export function toDeskDevicePreferences(
    values: DeskConfigFormSettings,
    virtualDisplayName: string | null = null,
): DeskDevicePreferencesV1 {
    const explicitAudioDevice = values.audio_device?.audio_device_id?.trim()
    return {
        version: 1,
        captureAudio: values.enable_audio,
        imageCapture: values.image_capture || null,
        videoDeviceName: !values.video_device_name
            ? null
            : virtualDisplayName && values.video_device_name === virtualDisplayName
                ? VIRTUAL_DISPLAY_DEVICE
                : values.video_device_name,
        showMouse: values.show_mouse ?? true,
        adaptiveWebPageResolution:
            values.adaptive_web_page_resolution ?? true,
        videoEncoder: values.video_encoder ?? null,
        videoQuality: Number(values.video_quality),
        videoFps: values.video_fps == null || Number(values.video_fps) <= 0
            ? null
            : Number(values.video_fps),
        enableDirtyRect: values.enable_dirty_rect ?? true,
        audioCapture: values.audio_capture ?? null,
        audioDevice: explicitAudioDevice && values.audio_device
            ? {
                audioDataFlow: values.audio_device.audio_data_flow,
                audioDeviceId: explicitAudioDevice,
            }
            : null,
        audioEncoder: values.audio_encoder ?? null,
        waylandControlMode:
            (values.wayland_control_mode as DeskDevicePreferencesV1["waylandControlMode"])
            ?? "auto",
    }
}

/**
 * Whether the form, as just resolved against the host's current
 * `initData`, still carries every choice the user saved. An automatic
 * resume (after a host restart) may only submit when nothing was replaced
 * by a fallback: right after a reboot a display, encoder or audio device
 * can be briefly missing, and silently connecting with a substitute would
 * be a decision the user never made. Any difference keeps the dialog open.
 */
export function resumeKeepsSavedChoices(
    values: DeskConfigFormSettings,
    saved: DeskDevicePreferencesV1 | null,
    virtualDisplayName: string | null = null,
): boolean {
    if (!saved) return false
    if (saved.imageCapture && values.image_capture !== saved.imageCapture) return false
    if (saved.videoDeviceName && values.video_device_name
        !== resolveSavedDeviceName(saved.videoDeviceName, virtualDisplayName)) return false
    if (saved.videoEncoder
        && videoEncoderId(values.video_encoder) !== videoEncoderId(saved.videoEncoder)) return false
    if (saved.captureAudio) {
        if (!values.enable_audio) return false
        if (saved.audioCapture && values.audio_capture !== saved.audioCapture) return false
        if (saved.audioEncoder && values.audio_encoder !== saved.audioEncoder) return false
        if (saved.audioDevice && (
            values.audio_device?.audio_device_id !== saved.audioDevice.audioDeviceId
            || values.audio_device?.audio_data_flow !== saved.audioDevice.audioDataFlow
        )) return false
    }
    return true
}
