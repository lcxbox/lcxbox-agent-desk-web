import { describe, expect, it } from "vitest"
import type { ApprovalModelPublic, ConnectionVerifyResult, ModelProviderPublic, SecuritySettings } from "@/services/types"
import { deskErrorCodeEnum } from "@/services/types"
import {
    canReuseGatewayForApproval,
    getSetupWizardSteps,
    hasExistingApprovalConfig,
    isInsecureConnection,
    isInsecureTransportRefused,
    managerNextDecision,
    mergeSecurityCapabilities,
    resolveConsoleUrl,
} from "./setup-wizard-logic"

function verifyResult(partial: Partial<ConnectionVerifyResult>): ConnectionVerifyResult {
    return {
        ok: false,
        reached: false,
        auth_ok: false,
        secure: false,
        error_code: deskErrorCodeEnum.SUCCESS,
        message: "",
        ...partial,
    }
}

describe("getSetupWizardSteps", () => {
    it("crops steps according to startup_mode", () => {
        expect(getSetupWizardSteps("default")).toEqual([
            "host-readiness",
            "outbound",
            "host-security",
            "ai-models",
            "turn",
            "summary",
        ])
        expect(getSetupWizardSteps("service-daemon")).toEqual([
            "host-readiness",
            "outbound",
            "host-security",
            "ai-models",
            "summary",
        ])
        expect(getSetupWizardSteps("desk-server")).toEqual([
            "host-readiness",
            "outbound",
            "host-security",
            "summary",
        ])
        expect(getSetupWizardSteps("signaling")).toEqual(["ai-models", "turn", "summary"])
        expect(getSetupWizardSteps("unknown")).toEqual(["summary"])
    })
})

describe("mergeSecurityCapabilities", () => {
    const base: SecuritySettings = {
        allow_remote_control: false,
        allow_clipboard_sync: null,
        allow_system_audio_capture: true,
        allow_private_screen: false,
        allow_whiteboard: false,
        allow_terminal: false,
        allow_file_browse: false,
        allow_file_delete: false,
        allow_file_transfer: false,
        approval_timeout: 0,
    }

    it("preserves approval_timeout = 0 (never timeout)", () => {
        const merged = mergeSecurityCapabilities({ ...base, approval_timeout: 0 }, { allow_terminal: true })
        expect(merged.allow_terminal).toBe(true)
        expect(merged.allow_clipboard_sync).toBeNull()
        expect(merged.approval_timeout).toBe(0)
    })

    it("preserves custom approval_timeout and null", () => {
        expect(mergeSecurityCapabilities({ ...base, approval_timeout: 120 }, { allow_remote_control: true }).approval_timeout).toBe(120)
        expect(mergeSecurityCapabilities({ ...base, approval_timeout: null }, { allow_remote_control: true }).approval_timeout).toBeNull()
    })

    it("applies explicit approval_timeout updates including 0 (never timeout)", () => {
        expect(mergeSecurityCapabilities({ ...base, approval_timeout: 120 }, { approval_timeout: 0 }).approval_timeout).toBe(0)
        expect(mergeSecurityCapabilities({ ...base, approval_timeout: 0 }, { approval_timeout: 60 }).approval_timeout).toBe(60)
    })
})

describe("connection helpers", () => {
    it("evaluates managerNextDecision", () => {
        expect(managerNextDecision(verifyResult({ auth_ok: true, reached: true, console_ok: true }))).toBe("advance")
        expect(managerNextDecision(verifyResult({ auth_ok: true, reached: true, console_ok: null }))).toBe("advance")
        expect(managerNextDecision(verifyResult({ auth_ok: true, reached: true, console_ok: false }))).toBe("token")
        expect(managerNextDecision(verifyResult({ auth_ok: false, reached: true }))).toBe("token")
        expect(managerNextDecision(verifyResult({ reached: false }))).toBe("unreachable")
        expect(managerNextDecision(null)).toBe("unreachable")
    })

    it("distinguishes plaintext warning from hard transport refusal", () => {
        expect(isInsecureConnection(verifyResult({ reached: true, secure: false }))).toBe(true)
        expect(isInsecureConnection(verifyResult({ reached: false, secure: false }))).toBe(false)
        expect(
            isInsecureTransportRefused(
                verifyResult({ reached: false, error_code: deskErrorCodeEnum.CONNECTION_INSECURE_TRANSPORT }),
            ),
        ).toBe(true)
        expect(isInsecureTransportRefused(verifyResult({ reached: true, secure: false }))).toBe(false)
    })

    it("derives console URLs preserving scheme and port", () => {
        expect(resolveConsoleUrl("wss://mgr.example.com:8443/api/desk/signaling", "")).toBe(
            "https://mgr.example.com:8443/console/",
        )
        expect(resolveConsoleUrl("ws://192.168.1.5:8080/api/desk/signaling", "")).toBe(
            "http://192.168.1.5:8080/console/",
        )
        expect(resolveConsoleUrl("", "custom.example.com")).toBe("https://custom.example.com/console/")
    })
})

describe("approval reuse helpers", () => {
    it("validates main gateway completeness before allowing reuse", () => {
        const valid = {
            wire_protocol: "open_ai_chat_completions",
            model: "gpt-4o-mini",
            base_url: "https://api.openai.com/v1",
            api_key_set: true,
            runtime_max_output_tokens: 4096,
            max_context_tokens: 131072,
        } as ModelProviderPublic
        expect(canReuseGatewayForApproval(valid)).toBe(true)
        expect(canReuseGatewayForApproval({ ...valid, api_key_set: false })).toBe(false)
        expect(canReuseGatewayForApproval({ ...valid, max_context_tokens: 100 })).toBe(false)
    })

    it("detects existing approval config fields for overwrite confirmation", () => {
        expect(hasExistingApprovalConfig(null)).toBe(false)
        expect(
            hasExistingApprovalConfig({
                wire_protocol: null,
                model: "",
                base_url: "",
                api_key_set: false,
            } as ApprovalModelPublic),
        ).toBe(false)
        expect(
            hasExistingApprovalConfig({
                wire_protocol: "open_ai_chat_completions",
                model: "",
                base_url: "",
                api_key_set: false,
            } as ApprovalModelPublic),
        ).toBe(true)
    })
})
