// Pure helpers shared by the repeatable post-login setup wizard.

import {
    MAX_MODEL_CONTEXT_TOKENS,
    MIN_MODEL_CONTEXT_TOKENS,
    modelProtocols,
} from "@/lib/model-protocol-options"
import type {
    ApprovalModelPublic,
    ConnectionVerifyResult,
    ModelProviderPublic,
    SecuritySettings,
} from "@/services/types"
import { deskErrorCodeEnum } from "@/services/types"

export const DEFAULT_MANAGER_DOMAIN = "lcxbox.app"

// Bare host[:port] with no scheme or path; the backend resolves wss/ws from it.
export const DOMAIN_RE = /^[a-zA-Z0-9.-]+(:\d{1,5})?$/

export const SECURITY_CAPABILITIES = [
    "allow_remote_control",
    "allow_clipboard_sync",
    "allow_system_audio_capture",
    "allow_private_screen",
    "allow_whiteboard",
    "allow_terminal",
    "allow_file_browse",
    "allow_file_delete",
    "allow_file_transfer",
] as const

export type SecurityCapability = (typeof SECURITY_CAPABILITIES)[number]
export type SecurityToggles = Record<SecurityCapability, boolean | null>

export type SetupWizardStepId =
    | "host-readiness"
    | "outbound"
    | "host-security"
    | "ai-models"
    | "turn"
    | "summary"

const DEFAULT_STEPS: SetupWizardStepId[] = [
    "host-readiness",
    "outbound",
    "host-security",
    "ai-models",
    "turn",
    "summary",
]
const SERVICE_DAEMON_STEPS: SetupWizardStepId[] = [
    "host-readiness",
    "outbound",
    "host-security",
    "ai-models",
    "summary",
]
const DESK_SERVER_STEPS: SetupWizardStepId[] = [
    "host-readiness",
    "outbound",
    "host-security",
    "summary",
]
const SIGNALING_STEPS: SetupWizardStepId[] = ["ai-models", "turn", "summary"]

/** Return the ordered setup wizard steps applicable to the running startup mode. */
export function getSetupWizardSteps(startupMode: string | null | undefined): SetupWizardStepId[] {
    switch (startupMode) {
        case "default":
            return [...DEFAULT_STEPS]
        case "service-daemon":
            return [...SERVICE_DAEMON_STEPS]
        case "desk-server":
            return [...DESK_SERVER_STEPS]
        case "signaling":
            return [...SIGNALING_STEPS]
        default:
            return ["summary"]
    }
}

/**
 * Merge capability toggle edits (and optional `approval_timeout`) onto the
 * currently loaded `SecuritySettings`. When `approval_timeout` is omitted from
 * `patch`, the stored value is preserved verbatim (including `0` for never timeout).
 */
export function mergeSecurityCapabilities(
    current: SecuritySettings,
    patch: Partial<SecurityToggles> & { approval_timeout?: number | null },
): SecuritySettings {
    const hasTimeoutPatch = Object.prototype.hasOwnProperty.call(patch, "approval_timeout")
    return {
        ...current,
        ...patch,
        approval_timeout: hasTimeoutPatch
            ? (patch.approval_timeout ?? null)
            : (current.approval_timeout ?? null),
    }
}

/**
 * Decide what a manager verification result means:
 *   - "advance": authenticated and (for manager) the console is up
 *   - "token": reachable but token was rejected or console is unavailable
 *   - "unreachable": could not reach the target
 */
export function managerNextDecision(
    result: ConnectionVerifyResult | null | undefined,
): "advance" | "token" | "unreachable" {
    if (result?.auth_ok && result.console_ok !== false) return "advance"
    if (result?.reached) return "token"
    return "unreachable"
}

/** Whether a reachable target answered only over plaintext (`ws`/`http`). */
export function isInsecureConnection(
    result: ConnectionVerifyResult | null | undefined,
): boolean {
    return !!result?.reached && result.secure === false
}

/**
 * Whether the probe hard-refused a public plaintext dial because
 * `require_secure_signaling` is enabled.
 */
export function isInsecureTransportRefused(
    result: ConnectionVerifyResult | null | undefined,
): boolean {
    return result?.error_code === deskErrorCodeEnum.CONNECTION_INSECURE_TRANSPORT
}

/** Derive the `/console/` URL matching the resolved manager signaling URL or domain. */
export function resolveConsoleUrl(resolvedUrl: string, domain: string): string {
    let origin: string | null = null
    const resolved = resolvedUrl.trim()
    if (resolved) {
        try {
            const url = new URL(resolved)
            const httpProtocol =
                url.protocol === "ws:" ? "http:" : url.protocol === "wss:" ? "https:" : url.protocol
            origin = `${httpProtocol}//${url.host}`
        } catch {
            origin = null
        }
    }
    if (!origin) {
        const host = domain.trim() || DEFAULT_MANAGER_DOMAIN
        origin = `https://${host}`
    }
    return `${origin}/console/`
}

/** Whether the active main AI gateway has complete fields to copy into the approval model. */
export function canReuseGatewayForApproval(config: ModelProviderPublic | null | undefined): boolean {
    if (!config) return false
    if (!config.model?.trim() || !config.base_url?.trim() || !config.api_key_set) return false
    if (!modelProtocols.some((protocol) => protocol === config.wire_protocol)) return false
    const runtimeBudget = config.runtime_max_output_tokens
    const maxContext = config.max_context_tokens
    return (
        typeof runtimeBudget === "number"
        && Number.isSafeInteger(runtimeBudget)
        && runtimeBudget >= 1
        && typeof maxContext === "number"
        && Number.isSafeInteger(maxContext)
        && maxContext >= MIN_MODEL_CONTEXT_TOKENS
        && maxContext <= MAX_MODEL_CONTEXT_TOKENS
    )
}

/** Whether an approval model already stores fields/credentials that reuse would overwrite. */
export function hasExistingApprovalConfig(config: ApprovalModelPublic | null | undefined): boolean {
    if (!config) return false
    return Boolean(
        config.wire_protocol
        || config.model?.trim()
        || config.base_url?.trim()
        || config.api_key_set,
    )
}
