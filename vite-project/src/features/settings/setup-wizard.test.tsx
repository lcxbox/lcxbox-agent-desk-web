import { beforeEach, describe, expect, it, vi } from "vitest"
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { QueryClient, QueryClientProvider } from "@tanstack/react-query"
import { MemoryRouter } from "react-router-dom"
import type {
    ApprovalGatewaySnapshotPublic,
    ModelGatewaySnapshotPublic,
    OutboundView,
    SecuritySettings,
    ServerInfo,
} from "@/services/types"

vi.mock("react-i18next", () => import("@/test-utils/i18n-mock").then((m) => m.reactI18nextMock()))

const h = vi.hoisted(() => ({
    serverInfo: null as ServerInfo | null,
    outbound: null as OutboundView | null,
    security: null as SecuritySettings | null,
    mainModel: null as ModelGatewaySnapshotPublic | null,
    approvalModel: null as ApprovalGatewaySnapshotPublic | null,
    markVisited: vi.fn(async () => ({ success: true, data: { visited: true } })),
    verifyConnection: vi.fn(),
    updateOutbound: vi.fn(async () => ({ success: true, data: null })),
    updateSecurity: vi.fn(async () => ({ success: true, data: null })),
    updateMainModel: vi.fn(async () => ({ success: true, data: null })),
    testMainModel: vi.fn(async () => ({ success: true, data: { latency_ms: 12 } })),
    reuseApproval: vi.fn(async () => ({ success: true, data: null })),
    confirm: vi.fn(async () => true),
    toast: vi.fn(),
}))

vi.mock("@/hooks/use-toast", () => ({ useToast: () => ({ toast: h.toast }) }))
vi.mock("@/components/confirm-dialog", () => ({
    useConfirm: () => ({ confirm: h.confirm, dialog: null }),
}))
vi.mock("@/features/layout/shell-header", () => ({
    PageTitle: ({ children }: { children: React.ReactNode }) => <h1>{children}</h1>,
}))
vi.mock("@/features/settings/manager-link-banner", () => ({ ManagerLinkBanner: () => null }))
vi.mock("@/features/settings/remote-signaling-link-banner", () => ({ RemoteSignalingLinkBanner: () => null }))
vi.mock("@/features/settings/turn-runtime-status", () => ({ TurnRuntimeStatus: () => null }))
vi.mock("@/features/layout/service-install-dialog", () => ({
    ServiceInstallDialog: ({ open }: { open: boolean }) => (open ? <div data-testid="service-install-dialog" /> : null),
}))
vi.mock("@/services/hooks/systemController/useQueryServerInfo", () => ({
    useQueryServerInfo: () => ({
        data: h.serverInfo ? { data: h.serverInfo } : undefined,
        refetch: vi.fn(),
    }),
}))
vi.mock("@/services/hooks/setupWizardController/useGetSetupWizardStatus", () => ({
    getSetupWizardStatusQueryKey: () => [{ url: "/api/system/setup-wizard/status" }] as const,
    useGetSetupWizardStatus: () => ({ data: { data: { visited: false } } }),
}))
vi.mock("@/services/hooks/setupWizardController/useMarkSetupWizardVisited", () => ({
    useMarkSetupWizardVisited: () => ({ mutateAsync: h.markVisited, isPending: false }),
}))
vi.mock("@/services/hooks/hostReadinessController/useAuthorizeWayland", () => ({
    useAuthorizeWayland: () => ({ mutateAsync: vi.fn() }),
}))
vi.mock("@/services/hooks/hostReadinessController/useCancelWayland", () => ({
    useCancelWayland: () => ({ mutateAsync: vi.fn() }),
}))
vi.mock("@/services/hooks/hostReadinessController/useRequestMacosPermissions", () => ({
    useRequestMacosPermissions: () => ({ mutateAsync: vi.fn() }),
}))
vi.mock("@/services/hooks/settingsController/useQueryOutbound", () => ({
    useQueryOutbound: () => ({ data: h.outbound ? { data: h.outbound } : undefined, refetch: vi.fn() }),
}))
vi.mock("@/services/hooks/settingsController/useUpdateOutbound", () => ({
    useUpdateOutbound: () => ({ mutateAsync: h.updateOutbound, isPending: false }),
}))
vi.mock("@/services/hooks/connectionController/useVerifyConnection", () => ({
    useVerifyConnection: () => ({ mutateAsync: h.verifyConnection }),
}))
vi.mock("@/services/hooks/settingsController/useQuerySettings", () => ({
    useQuerySettings: () => ({ data: { data: { host_access_indicator_enabled: true } }, refetch: vi.fn() }),
}))
vi.mock("@/services/hooks/settingsController/useUpdateSettings", () => ({
    useUpdateSettings: () => ({ mutateAsync: vi.fn(), isPending: false }),
}))
vi.mock("@/services/hooks/securityController/useQuerySecuritySettings", () => ({
    querySecuritySettingsQueryKey: () => [{ url: "/api/security/settings" }] as const,
    useQuerySecuritySettings: () => ({ data: h.security ? { data: h.security } : undefined }),
}))
vi.mock("@/services/hooks/securityController/useUpdateSecuritySettings", () => ({
    useUpdateSecuritySettings: () => ({ mutateAsync: h.updateSecurity, isPending: false }),
}))
vi.mock("@/services/hooks/aiModelController/useQueryAiAgentSettings", () => ({
    useQueryAiAgentSettings: () => ({ data: { data: { enabled: true, revision: "1" } }, refetch: vi.fn() }),
}))
vi.mock("@/services/hooks/aiModelController/useUpdateAiAgentSettings", () => ({
    useUpdateAiAgentSettings: () => ({ mutateAsync: vi.fn(), isPending: false }),
}))
vi.mock("@/services/hooks/aiModelController/useQueryAiPolicySettings", () => ({
    useQueryAiPolicySettings: () => ({ data: { data: { exec_enabled: false } }, refetch: vi.fn() }),
}))
vi.mock("@/services/hooks/aiModelController/useUpdateAiPolicySettings", () => ({
    useUpdateAiPolicySettings: () => ({ mutateAsync: vi.fn(), isPending: false }),
}))
vi.mock("@/services/hooks/aiModelController/useQueryCollectionPolicySettings", () => ({
    useQueryCollectionPolicySettings: () => ({ data: { data: { allow_screen: true, allow_logs: false } }, refetch: vi.fn() }),
}))
vi.mock("@/services/hooks/aiModelController/useUpdateCollectionPolicySettings", () => ({
    useUpdateCollectionPolicySettings: () => ({ mutateAsync: vi.fn(), isPending: false }),
}))
vi.mock("@/services/hooks/modelProviderController/useGetModelProvider", () => ({
    getModelProviderQueryKey: () => [{ url: "/api/model/provider" }] as const,
    useGetModelProvider: () => ({ data: h.mainModel ? { data: h.mainModel } : undefined, refetch: vi.fn() }),
}))
vi.mock("@/services/hooks/modelProviderController/useUpdateModelProvider", () => ({
    useUpdateModelProvider: () => ({ mutateAsync: h.updateMainModel, isPending: false }),
}))
vi.mock("@/services/hooks/modelProviderController/useTestModelProvider", () => ({
    useTestModelProvider: () => ({ mutateAsync: h.testMainModel, isPending: false }),
}))
vi.mock("@/services/hooks/approvalModelProviderController/useGetApprovalModelProvider", () => ({
    getApprovalModelProviderQueryKey: () => [{ url: "/api/model/approval-provider" }] as const,
    useGetApprovalModelProvider: () => ({
        data: h.approvalModel ? { data: h.approvalModel } : undefined,
        refetch: vi.fn(),
    }),
}))
vi.mock("@/services/hooks/approvalModelProviderController/useUpdateApprovalModelProvider", () => ({
    useUpdateApprovalModelProvider: () => ({ mutateAsync: vi.fn(), isPending: false }),
}))
vi.mock("@/services/hooks/approvalModelProviderController/useReuseAiGatewayForApproval", () => ({
    useReuseAiGatewayForApproval: () => ({ mutateAsync: h.reuseApproval, isPending: false }),
}))
vi.mock("@/services/hooks/turnController/useGetTurnInfo", () => ({
    getTurnInfoQueryKey: () => [{ url: "/api/turn/info" }] as const,
}))
vi.mock("@/services/hooks/turnController/useQueryTurnSettings", () => ({
    useQueryTurnSettings: () => ({
        data: { data: { enable_turn: false, realm: "localhost", interfaces: [] } },
        refetch: vi.fn(),
    }),
}))
vi.mock("@/services/hooks/turnController/useUpdateTurnSettings", () => ({
    useUpdateTurnSettings: () => ({ mutateAsync: vi.fn(), isPending: false }),
}))

import { SetupWizard } from "./setup-wizard"

function renderWizard() {
    const queryClient = new QueryClient()
    return render(
        <QueryClientProvider client={queryClient}>
            <MemoryRouter initialEntries={["/system/setup-wizard"]}>
                <SetupWizard />
            </MemoryRouter>
        </QueryClientProvider>,
    )
}

beforeEach(() => {
    vi.clearAllMocks()
    h.serverInfo = {
        startup_mode: "default",
        platform: "linux",
        service_installed: false,
        service_running: false,
        server_binary_available: true,
        is_admin: true,
        default_install_path: "/opt/lcxbox",
        macos_permissions: null,
        background_start: null,
        wayland_portal: null,
    } as ServerInfo
    h.outbound = {
        manager_url: "wss://old.example.com/api/desk/signaling",
        manager_token_configured: true,
        manager_revision: "rev-7",
        manager_enabled: true,
        signaling_url: null,
        signaling_token_configured: false,
        signaling_revision: "sig-1",
        require_secure_signaling: true,
    }
    h.security = {
        allow_remote_control: false,
        allow_clipboard_sync: null,
        allow_system_audio_capture: null,
        allow_private_screen: null,
        allow_whiteboard: null,
        allow_terminal: false,
        allow_file_browse: null,
        allow_file_delete: null,
        allow_file_transfer: null,
        approval_timeout: 0,
    }
    h.mainModel = {
        active: {
            wire_protocol: "open_ai_chat_completions",
            model: "gpt-4o-mini",
            base_url: "https://api.openai.com/v1",
            api_key_set: true,
            max_context_tokens: 131072,
            runtime_max_output_tokens: 4096,
            output_limit_field: "max_tokens",
            reasoning_contract: "deepseek_chat",
            anthropic_prefix_binding: true,
            request_options: { extra: 1 },
            connection_revision: "mc-1",
            profile_revision: "mp-1",
            configuration_revision: "mcfg-1",
        },
        profiles: { revision: "mps-1", active_profile_id: null, profiles: [] },
    } as unknown as ModelGatewaySnapshotPublic
    h.approvalModel = {
        active: {
            enabled: true,
            wire_protocol: "open_ai_chat_completions",
            model: "old-approval",
            base_url: "https://old.example.com/v1",
            api_key_set: true,
            connection_revision: "ac-1",
            profile_revision: "ap-1",
            configuration_revision: "acfg-1",
            available: true,
        },
        profiles: { revision: "aps-1", active_profile_id: null, profiles: [] },
    } as unknown as ApprovalGatewaySnapshotPublic
})

describe("SetupWizard", () => {
    it("marks visited on mount and crops steps by startup_mode", async () => {
        h.serverInfo = { ...h.serverInfo!, startup_mode: "signaling" }
        const view = renderWizard()
        await waitFor(() => expect(h.markVisited).toHaveBeenCalledTimes(1))
        expect(screen.queryByRole("button", { name: /Desktop Permissions/ })).toBeNull()
        expect(screen.queryByRole("button", { name: /Outbound Connection/ })).toBeNull()
        expect(screen.getByRole("button", { name: /AI & Approval Models/ })).toBeInTheDocument()
        expect(screen.getByRole("button", { name: /TURN Relay/ })).toBeInTheDocument()
        // signaling mode includes the AI Agent switch in the AI models step
        expect(await screen.findByRole("switch", { name: "Enable AI Agent" })).toBeInTheDocument()
        view.unmount()

        h.serverInfo = { ...h.serverInfo!, startup_mode: "desk-server" }
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /Summary & Service/ }))
        expect(screen.queryByRole("link", { name: "Desk" })).toBeNull()
        expect(screen.queryByRole("link", { name: "AI Agent" })).toBeNull()
        expect(screen.getByRole("link", { name: "System Settings" })).toBeInTheDocument()
    })

    it("keeps service installation only in Summary step and shows OS notices (B3)", () => {
        const originalLocation = window.location
        Object.defineProperty(window, "location", {
            configurable: true,
            value: { ...originalLocation, hostname: "192.168.1.20" },
        })
        try {
            h.serverInfo = {
                ...h.serverInfo!,
                macos_permissions: {
                    screen_recording: false,
                    accessibility: true,
                    input_monitoring: true,
                    numbers_automation: false,
                    pages_automation: false,
                    keynote_automation: false,
                },
            }
            renderWizard()
            expect(screen.getByText("Open in a local browser")).toBeInTheDocument()
            expect(screen.queryByRole("button", { name: "Install Service" })).toBeNull()

            fireEvent.click(screen.getByRole("button", { name: /Summary & Service/ }))
            expect(screen.getByText(/migrates your saved config\.toml/)).toBeInTheDocument()
            expect(screen.getByRole("button", { name: "Install Service" })).toBeInTheDocument()
        } finally {
            Object.defineProperty(window, "location", { configurable: true, value: originalLocation })
        }
    })

    it("fences out-of-order probes, verifies saved token by revision, and confirms URL reuse (B1)", async () => {
        let resolveFirst!: (value: unknown) => void
        h.verifyConnection.mockImplementationOnce(
            () => new Promise((resolve) => { resolveFirst = resolve }),
        )
        h.verifyConnection.mockResolvedValueOnce({
            data: {
                ok: true,
                reached: true,
                auth_ok: true,
                console_ok: true,
                secure: true,
                scheme: "wss",
                resolved_url: "wss://old.example.com/api/desk/signaling",
            },
        })

        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /Outbound Connection/ }))

        // Unchanged URL + blank token verifies against saved revision
        fireEvent.click(screen.getByRole("button", { name: "Verify connection" }))
        await waitFor(() => expect(h.verifyConnection).toHaveBeenCalledTimes(1))
        expect(h.verifyConnection).toHaveBeenLastCalledWith({
            data: { target: "manager", expected_revision: "rev-7" },
        })

        // Out-of-order slow probe is discarded when domain changes
        const domainInput = screen.getByLabelText("Manager domain")
        h.verifyConnection.mockReset()
        h.verifyConnection.mockImplementationOnce(
            () => new Promise((resolve) => { resolveFirst = resolve }),
        )
        fireEvent.change(domainInput, { target: { value: "slow.example.com" } })
        fireEvent.click(screen.getByRole("button", { name: "Resolve" }))

        fireEvent.change(domainInput, { target: { value: "fresh.example.com" } })
        await act(async () => {
            resolveFirst({
                data: {
                    reached: true,
                    secure: true,
                    scheme: "wss",
                    resolved_url: "wss://slow.example.com/api/desk/signaling",
                },
            })
        })

        // Immediately clicking Verify after editing domain must probe fresh.example.com, NOT old saved URL
        h.verifyConnection.mockResolvedValueOnce({
            data: {
                ok: true,
                reached: true,
                auth_ok: true,
                console_ok: true,
                secure: true,
                scheme: "wss",
                resolved_url: "wss://fresh.example.com/api/desk/signaling",
            },
        })
        fireEvent.click(screen.getByRole("button", { name: "Verify connection" }))
        await waitFor(() => expect(h.verifyConnection).toHaveBeenCalledTimes(2))
        expect(h.verifyConnection).toHaveBeenLastCalledWith({
            data: { target: "manager", input: "fresh.example.com", token: undefined },
        })

        // Edit full URL without replacing token -> confirm reuse & send confirm_reuse: true
        fireEvent.click(screen.getByRole("button", { name: /Advanced/ }))
        fireEvent.change(screen.getByLabelText("Full connection URL"), {
            target: { value: "wss://new.example.com/api/desk/signaling" },
        })
        fireEvent.click(screen.getByRole("button", { name: "Save" }))
        await waitFor(() => expect(h.confirm).toHaveBeenCalledTimes(1))
        await waitFor(() =>
            expect(h.updateOutbound).toHaveBeenCalledWith({
                data: {
                    manager: {
                        expected_revision: "rev-7",
                        url: "wss://new.example.com/api/desk/signaling",
                        confirm_reuse: true,
                    },
                },
            }),
        )
    })

    it("resolves bare domain before saving and never sends a new token to a stale URL", async () => {
        h.verifyConnection.mockResolvedValueOnce({
            data: {
                reached: true,
                secure: true,
                scheme: "wss",
                resolved_url: "wss://brand-new.example.com/api/desk/signaling",
            },
        })
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /Outbound Connection/ }))

        fireEvent.change(screen.getByLabelText("Manager domain"), {
            target: { value: "brand-new.example.com" },
        })
        fireEvent.change(screen.getByLabelText("API token"), {
            target: { value: "new-secret" },
        })
        fireEvent.click(screen.getByRole("button", { name: "Save" }))

        await waitFor(() =>
            expect(h.verifyConnection).toHaveBeenCalledWith({
                data: { target: "manager", input: "brand-new.example.com" },
            }),
        )
        await waitFor(() =>
            expect(h.updateOutbound).toHaveBeenCalledWith({
                data: {
                    manager: {
                        expected_revision: "rev-7",
                        url: "wss://brand-new.example.com/api/desk/signaling",
                        token: "new-secret",
                    },
                },
            }),
        )
    })

    it("sends manager expected_revision when toggling only manager_enabled", async () => {
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /Outbound Connection/ }))

        fireEvent.click(screen.getByRole("switch", { name: "Enable manager connection" }))
        fireEvent.click(screen.getByRole("button", { name: "Save" }))

        await waitFor(() =>
            expect(h.updateOutbound).toHaveBeenCalledWith({
                data: {
                    manager: { expected_revision: "rev-7" },
                    manager_enabled: false,
                },
            }),
        )
    })

    it("resets protocol-specific fields when switching main AI model to open_ai_responses", async () => {
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /AI & Approval Models/ }))

        // Change protocol via Radix Select trigger
        fireEvent.click(screen.getByRole("combobox"))
        fireEvent.click(await screen.findByRole("option", { name: "OpenAI Responses" }))

        fireEvent.click(screen.getByRole("button", { name: "Test connection" }))
        await waitFor(() => expect(h.testMainModel).toHaveBeenCalledTimes(1))
        expect(h.testMainModel).toHaveBeenCalledWith({
            data: expect.objectContaining({
                target: "draft",
                wire_protocol: "open_ai_responses",
                output_limit_field: "max_output_tokens",
                reasoning_contract: "conservative",
                anthropic_prefix_binding: false,
                request_options: {},
            }),
        })

        // Save button lives on the main model card (first Save button on this step)
        fireEvent.click(screen.getByRole("button", { name: "Save" }))
        await waitFor(() => expect(h.updateMainModel).toHaveBeenCalledTimes(1))
        expect(h.updateMainModel).toHaveBeenCalledWith({
            data: expect.objectContaining({
                wire_protocol: "open_ai_responses",
                output_limit_field: "max_output_tokens",
                reasoning_contract: "conservative",
                anthropic_prefix_binding: false,
                request_options: {},
            }),
        })
    })

    it("preserves approval_timeout = 0 when saving security capabilities (B2)", async () => {
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /Security & AI Policy/ }))
        fireEvent.click(screen.getByRole("button", { name: "Allow all (unattended)" }))
        fireEvent.click(screen.getByRole("button", { name: "Save" }))

        await waitFor(() => expect(h.updateSecurity).toHaveBeenCalledTimes(1))
        expect(h.updateSecurity).toHaveBeenCalledWith({
            data: expect.objectContaining({
                allow_remote_control: true,
                allow_terminal: true,
                approval_timeout: 0,
            }),
        })
    })

    it("prompts confirmation before reusing main model over existing approval config", async () => {
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /AI & Approval Models/ }))
        fireEvent.click(screen.getByRole("button", { name: "Reuse AI gateway configuration" }))

        expect(await screen.findByRole("alertdialog")).toBeInTheDocument()
        fireEvent.click(screen.getByRole("button", { name: "Confirm overwrite" }))

        await waitFor(() => expect(h.reuseApproval).toHaveBeenCalledTimes(1))
        expect(h.reuseApproval).toHaveBeenCalledWith({
            data: {
                expected_configuration_revision: "acfg-1",
                expected_connection_revision: "ac-1",
                expected_profile_revision: "ap-1",
                expected_profiles_revision: "aps-1",
                expected_source_connection_revision: "mc-1",
                expected_source_profile_revision: "mp-1",
            },
        })
    })
})
