import { describe, it, expect, vi, beforeEach } from "vitest"
import { render, screen, fireEvent, waitFor } from "@testing-library/react"

vi.mock("react-i18next", () => import("@/test-utils/i18n-mock").then((m) => m.reactI18nextMock()))

vi.mock("@/hooks/use-toast", () => ({
    useToast: () => ({ toast: h.toast }),
}))

const h = vi.hoisted(() => ({
    startupMode: "default",
    policyData: {} as Record<string, unknown>,
    policyMutateAsync: vi.fn(async () => ({})),
    collectionData: {} as Record<string, unknown>,
    collectionMutateAsync: vi.fn(async () => ({})),
    revokeMutateAsync: vi.fn(async () => ({ success: true, data: { revoked: 2, in_use: 1 } })),
    toast: vi.fn(),
}))

vi.mock("@/services/hooks/systemController/useQueryServerInfo", () => ({
    useQueryServerInfo: () => ({ data: { data: { startup_mode: h.startupMode } } }),
}))
vi.mock("@/services/hooks/aiModelController/useQueryAiPolicySettings", () => ({
    useQueryAiPolicySettings: () => ({ data: { data: h.policyData }, isLoading: false, refetch: vi.fn(async () => ({ data: { data: h.policyData } })) }),
}))
vi.mock("@/services/hooks/aiModelController/useUpdateAiPolicySettings", () => ({
    useUpdateAiPolicySettings: () => ({ mutateAsync: h.policyMutateAsync, isPending: false }),
}))
vi.mock("@/services/hooks/aiModelController/useQueryCollectionPolicySettings", () => ({
    useQueryCollectionPolicySettings: () => ({ data: { data: h.collectionData }, isLoading: false, refetch: vi.fn(async () => ({ data: { data: h.collectionData } })) }),
}))
vi.mock("@/services/hooks/aiModelController/useUpdateCollectionPolicySettings", () => ({
    useUpdateCollectionPolicySettings: () => ({ mutateAsync: h.collectionMutateAsync, isPending: false }),
}))
vi.mock("@/services/hooks/aiModelController/useQueryAiAgentSettings", () => ({
    useQueryAiAgentSettings: () => ({
        data: { data: { enabled: true, revision: 1 } },
        isLoading: false,
        refetch: vi.fn(),
    }),
}))
vi.mock("@/services/hooks/aiModelController/useUpdateAiAgentSettings", () => ({
    useUpdateAiAgentSettings: () => ({ mutateAsync: vi.fn(), isPending: false }),
}))
vi.mock("@/services/hooks/aiModelController/useRevokeExecSandboxLabels", () => ({
    useRevokeExecSandboxLabels: () => ({ mutateAsync: h.revokeMutateAsync, isPending: false }),
}))

import { focusField } from "@/features/flags/settings-target"
import { AiPolicySettings } from "./ai-policy-settings"

beforeEach(() => {
    h.startupMode = "default"
    h.policyMutateAsync.mockClear()
    h.collectionMutateAsync.mockClear()
    h.revokeMutateAsync.mockClear()
    h.toast.mockClear()
    h.policyData = {
        exec_enabled: true,
        max_concurrent_executions: 7,
        max_background_executions: 3,
        max_command_runtime_seconds: 600,
        exec_pty_enabled: true,
        interactive_elevation_enabled: false,
        exec_pty_supported: true,
        interactive_elevation_supported: false,
    }
    h.collectionData = { allow_screen: false, allow_logs: true }
})

describe("AiPolicySettings", () => {
    it("shows only the agent master switch on a signaling server", () => {
        h.startupMode = "signaling"
        render(<AiPolicySettings />)
        expect(screen.getByRole("switch")).toHaveAttribute("data-setting-key", "ai_agent.enabled")
        expect(screen.queryByText("Save Settings")).toBeNull()
    })

    const lanSwitch = () => screen.getByRole("switch", { name: "Receive secrets over unencrypted LAN connections" })
    const savePolicy = async () => {
        fireEvent.click(screen.getAllByText("Save Settings")[0])
        await waitFor(() => expect(h.policyMutateAsync).toHaveBeenCalled())
        return (h.policyMutateAsync.mock.calls[0][0] as { data: Record<string, unknown> }).data
    }

    it("asks before receiving secrets over unencrypted LAN connections and keeps it off when cancelled", async () => {
        render(<AiPolicySettings />)
        fireEvent.click(lanSwitch())
        expect(await screen.findByText(/Other devices on the same LAN may intercept secrets/)).toBeInTheDocument()
        fireEvent.click(screen.getByRole("button", { name: "Cancel" }))
        await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())
        expect(lanSwitch()).toHaveAttribute("aria-checked", "false")
        expect((await savePolicy()).allow_secrets_over_lan_plain_ws).toBe(false)
    })

    it("turns LAN secrets on only after confirmation and reports the reconnection", async () => {
        render(<AiPolicySettings />)
        fireEvent.click(lanSwitch())
        fireEvent.click(await screen.findByRole("button", { name: "Turn on" }))
        await waitFor(() => expect(lanSwitch()).toHaveAttribute("aria-checked", "true"))
        expect((await savePolicy()).allow_secrets_over_lan_plain_ws).toBe(true)
        await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({
            description: "Turned on. Affected connections are reconnecting.",
        })))
    })

    it("turns LAN secrets off without confirmation", async () => {
        h.policyData = { ...h.policyData, allow_secrets_over_lan_plain_ws: true }
        render(<AiPolicySettings />)
        await waitFor(() => expect(lanSwitch()).toHaveAttribute("aria-checked", "true"))
        fireEvent.click(lanSwitch())
        expect(screen.queryByRole("alertdialog")).toBeNull()
        expect(lanSwitch()).toHaveAttribute("aria-checked", "false")
        expect((await savePolicy()).allow_secrets_over_lan_plain_ws).toBe(false)
        await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({
            description: expect.stringMatching(/^Turned off\. Affected connections are reconnecting/),
        })))
    })

    it("saves the Desk Server command switch from its own form", async () => {
        render(<AiPolicySettings />)
        await waitFor(() => expect(screen.getByDisplayValue("7")).toBeInTheDocument())

        fireEvent.click(screen.getAllByText("Save Settings")[0])
        await waitFor(() => expect(h.policyMutateAsync).toHaveBeenCalled())

        const payload = (h.policyMutateAsync.mock.calls[0][0] as { data: Record<string, unknown> }).data
        expect(payload.exec_enabled).toBe(true)
        expect(payload.max_concurrent_executions).toBe(7)
        expect(payload.exec_pty_enabled).toBe(true)
        expect(payload.interactive_elevation_enabled).toBe(false)
        // Not a Windows host: the label idle time is neither shown nor sent.
        expect(payload.windows_sandbox_label_idle_minutes).toBeUndefined()
        expect(screen.queryByText("Revoke sandbox labels")).toBeNull()
    })

    it("saves the background task limit within 1-64", async () => {
        render(<AiPolicySettings />)
        const limit = await screen.findByRole("spinbutton", { name: "Background task limit" })
        expect(limit).toHaveValue(3)
        fireEvent.change(limit, { target: { value: "65" } })
        fireEvent.click(screen.getAllByText("Save Settings")[0])
        // Validation rejects the out-of-range value before anything is sent.
        await new Promise((resolve) => setTimeout(resolve, 50))
        expect(h.policyMutateAsync).not.toHaveBeenCalled()

        fireEvent.change(limit, { target: { value: "64" } })
        const payload = await savePolicy()
        expect(payload.max_background_executions).toBe(64)
        expect(payload.max_concurrent_executions).toBe(7)
    })

    it("saves the concurrent command limit within 1-128", async () => {
        render(<AiPolicySettings />)
        const limit = await screen.findByRole("spinbutton", { name: "Concurrent command limit" })
        expect(limit).toHaveValue(7)
        fireEvent.change(limit, { target: { value: "129" } })
        fireEvent.click(screen.getAllByText("Save Settings")[0])
        await new Promise((resolve) => setTimeout(resolve, 50))
        expect(h.policyMutateAsync).not.toHaveBeenCalled()

        fireEvent.change(limit, { target: { value: "128" } })
        const payload = await savePolicy()
        expect(payload.max_concurrent_executions).toBe(128)
    })

    it("on Windows, saves the sandbox label idle time and revokes labels", async () => {
        h.policyData.windows_sandbox_label_idle_supported = true
        h.policyData.windows_sandbox_label_idle_minutes = 45
        const { container } = render(<AiPolicySettings />)
        const idle = await screen.findByDisplayValue("45")
        expect(focusField(container, "ai_policy.windows_sandbox_label_idle_minutes")).toBe(true)
        expect(idle).toHaveFocus()
        expect(h.revokeMutateAsync).not.toHaveBeenCalled()
        fireEvent.change(idle, { target: { value: "90" } })

        fireEvent.click(screen.getAllByText("Save Settings")[0])
        await waitFor(() => expect(h.policyMutateAsync).toHaveBeenCalled())
        const payload = (h.policyMutateAsync.mock.calls[0][0] as { data: Record<string, unknown> }).data
        expect(payload.windows_sandbox_label_idle_minutes).toBe(90)

        fireEvent.click(screen.getByRole("button", { name: "Revoke" }))
        await waitFor(() => expect(h.revokeMutateAsync).toHaveBeenCalled())
        await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({
            description: "Revoked 2 label(s); 1 still in use and will be revoked automatically.",
        })))
    })

    it("turns the device command switch off", async () => {
        render(<AiPolicySettings />)
        const commands = await screen.findByRole("switch", { name: "Allow AI to run commands" })
        expect(commands).toBeChecked()

        fireEvent.click(commands)
        fireEvent.click(screen.getAllByText("Save Settings")[0])
        await waitFor(() => expect(h.policyMutateAsync).toHaveBeenCalled())

        const payload = (h.policyMutateAsync.mock.calls[0][0] as { data: Record<string, unknown> }).data
        expect(payload.exec_enabled).toBe(false)
    })

    it("resets elevation when ordinary PTY is disabled", async () => {
        h.policyData.interactive_elevation_enabled = true
        h.policyData.interactive_elevation_supported = true
        render(<AiPolicySettings />)

        const ptySwitch = await screen.findByRole("switch", { name: "One-shot PTY execution" })
        const elevationSwitch = screen.getByRole("switch", { name: "Interactive elevation" })
        expect(ptySwitch).toBeChecked()
        expect(elevationSwitch).toBeChecked()

        fireEvent.click(ptySwitch)
        expect(elevationSwitch).not.toBeChecked()
        expect(elevationSwitch).toBeDisabled()
    })

    it("shows elevation as unavailable when root containment is not ready", async () => {
        render(<AiPolicySettings />)

        const elevationSwitch = await screen.findByRole("switch", { name: "Interactive elevation" })
        expect(elevationSwitch).toBeDisabled()
        expect(
            screen.getByText("Unavailable unless this host is a root Linux ServiceDaemon with ready systemd containment."),
        ).toBeInTheDocument()
    })

    it("saves the Desk Server evidence collection policy separately", async () => {
        render(<AiPolicySettings />)
        await waitFor(() => expect(screen.getByDisplayValue("7")).toBeInTheDocument())

        fireEvent.click(screen.getAllByText("Save Settings")[1])
        await waitFor(() => expect(h.collectionMutateAsync).toHaveBeenCalled())

        const payload = (h.collectionMutateAsync.mock.calls[0][0] as { data: Record<string, unknown> }).data
        expect(payload.allow_logs).toBe(true)
        expect(payload.allow_screen).toBe(false)
    })
})
