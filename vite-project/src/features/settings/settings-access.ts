import type { ServerInfo } from "@/services/types"

export function canOpenSetting(info: ServerInfo, page: string) {
    const mode = info.startup_mode
    if (mode === "session-worker") return false
    switch (page) {
        case "":
        case "setup-wizard":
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
        case "security":
            return mode !== "signaling"
        case "signal-token":
        case "device-codes":
        case "ai-model":
        case "approval-model":
        case "web-search":
        case "speech-gateway":
        case "issue-connections":
        case "agent-skills":
        case "redaction-rules":
            return mode !== "desk-server"
        default:
            return false
    }
}
