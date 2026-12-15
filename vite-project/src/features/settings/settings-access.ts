import type { ServerInfo } from "@/services/types"

export function canOpenSetting(info: ServerInfo, page: string) {
    const mode = info.startup_mode
    if (mode === "session-worker") return false
    switch (page) {
        case "":
        case "flags":
        case "settings":
        case "log":
        case "ai-policy":
            return true
        case "turn":
            return mode === "default" || mode === "signaling"
        case "virtual-display":
            return info.platform === "windows" && mode !== "signaling"
        case "desk-connection":
        case "turn-client":
        case "security":
            return mode !== "signaling"
        default:
            // The remaining settings are hosted by the co-located signal service.
            return mode !== "desk-server"
    }
}
