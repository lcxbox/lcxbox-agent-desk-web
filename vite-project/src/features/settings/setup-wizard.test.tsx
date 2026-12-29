import { beforeEach, describe, expect, it, vi } from "vitest"
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { QueryClient, QueryClientProvider } from "@tanstack/react-query"
import { MemoryRouter } from "react-router-dom"
import type {
    ApprovalGatewaySnapshotPublic,
    ModelGatewaySnapshotPublic,
    OutboundView,
    SecuritySettings,
    ServerInfo,
    TurnSettings,
} from "@/services/types"

vi.mock("react-i18next", () => import("@/test-utils/i18n-mock").then((m) => m.reactI18nextMock()))

const h = vi.hoisted(() => ({
    serverInfo: null as ServerInfo | null,
    outbound: null as OutboundView | null,
    security: null as SecuritySettings | null,
    mainModel: null as ModelGatewaySnapshotPublic | null,
    approvalModel: null as ApprovalGatewaySnapshotPublic | null,
    turnSettings: null as TurnSettings | null,
    markVisited: vi.fn(async () => ({ success: true, data: { visited: true } })),
    verifyConnection: vi.fn(),
    updateOutbound: vi.fn(async () => ({ success: true, data: null })),
    updateSecurity: vi.fn(async () => ({ success: true, data: null })),
    updateAiAgent: vi.fn(async () => ({ success: true, data: { enabled: true, revision: "2" } })),
    updateAiPolicy: vi.fn(async () => ({ success: true, data: null })),
    updateMainModel: vi.fn(async () => ({ success: true, data: null })),
    testMainModel: vi.fn(async () => ({ success: true, data: { latency_ms: 12 } })),
    updateApprovalModel: vi.fn(async () => ({ success: true, data: null })),
    testApprovalModel: vi.fn(async () => ({
        success: true,
        data: { latency_ms: 18, observation_status: "candidate_only" },
    })),
    reuseApproval: vi.fn(async () => ({ success: true, data: null })),
    updateTurnSettings: vi.fn(async () => ({ success: true, data: null })),
    refetchServerInfo: vi.fn(async () => ({})),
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
        refetch: h.refetchServerInfo,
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
    queryAiAgentSettingsQueryKey: () => [{ url: "/api/desk/settings/ai-agent" }] as const,
    useQueryAiAgentSettings: () => ({ data: { data: { enabled: true, revision: "1" } }, refetch: vi.fn() }),
}))
vi.mock("@/services/hooks/aiModelController/useUpdateAiAgentSettings", () => ({
    useUpdateAiAgentSettings: () => ({ mutateAsync: h.updateAiAgent, isPending: false }),
}))
vi.mock("@/services/hooks/aiModelController/useQueryAiPolicySettings", () => ({
    useQueryAiPolicySettings: () => ({
        data: {
            data: {
                exec_enabled: true,
                exec_pty_enabled: true,
                exec_pty_supported: true,
                interactive_elevation_enabled: false,
                interactive_elevation_supported: false,
                max_concurrent_executions: 4,
                max_background_executions: 4,
                max_command_runtime_seconds: 300,
            },
        },
        refetch: vi.fn(),
    }),
}))
vi.mock("@/services/hooks/aiModelController/useUpdateAiPolicySettings", () => ({
    useUpdateAiPolicySettings: () => ({ mutateAsync: h.updateAiPolicy, isPending: false }),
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
    useUpdateApprovalModelProvider: () => ({ mutateAsync: h.updateApprovalModel, isPending: false }),
}))
vi.mock("@/services/hooks/approvalModelProviderController/useTestApprovalModelProvider", () => ({
    useTestApprovalModelProvider: () => ({ mutateAsync: h.testApprovalModel, isPending: false }),
}))
vi.mock("@/services/hooks/approvalModelProviderController/useReuseAiGatewayForApproval", () => ({
    useReuseAiGatewayForApproval: () => ({ mutateAsync: h.reuseApproval, isPending: false }),
}))
vi.mock("@/services/hooks/turnController/useGetTurnInfo", () => ({
    getTurnInfoQueryKey: () => [{ url: "/api/turn/info" }] as const,
}))
vi.mock("@/services/hooks/turnController/useQueryTurnSettings", () => ({
    useQueryTurnSettings: () => ({
        data: h.turnSettings ? { data: h.turnSettings } : undefined,
        refetch: vi.fn(),
    }),
}))
vi.mock("@/services/hooks/turnController/useUpdateTurnSettings", () => ({
    useUpdateTurnSettings: () => ({ mutateAsync: h.updateTurnSettings, isPending: false }),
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
            response_format: "json_object",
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
            max_context_tokens: 131072,
            runtime_max_output_tokens: 2048,
            output_limit_field: "max_tokens",
            reasoning_contract: "conservative",
            anthropic_prefix_binding: false,
            request_options: {},
            connection_revision: "ac-1",
            profile_revision: "ap-1",
            configuration_revision: "acfg-1",
            available: true,
        },
        profiles: { revision: "aps-1", active_profile_id: null, profiles: [] },
    } as unknown as ApprovalGatewaySnapshotPublic
    h.turnSettings = {
        enable_turn: true,
        realm: "localhost",
        interfaces: [],
        relay_min_port: 50000,
        relay_max_port: 50050,
    } as TurnSettings
})

describe("SetupWizard", () => {
    it("marks visited on mount, crops steps by startup_mode, and omits config navigation links", async () => {
        h.serverInfo = { ...h.serverInfo!, startup_mode: "default" }
        const view = renderWizard()
        await waitFor(() => expect(h.markVisited).toHaveBeenCalledTimes(1))

        for (const label of [
            /Desktop Permissions/,
            /Outbound Connection/,
            /Security & AI Policy/,
            /AI & Approval Models/,
            /TURN Relay/,
        ]) {
            fireEvent.click(screen.getByRole("button", { name: label }))
            expect(screen.queryAllByRole("link")).toHaveLength(0)
        }
        view.unmount()

        h.serverInfo = { ...h.serverInfo!, startup_mode: "signaling" }
        const sigView = renderWizard()
        expect(screen.queryByRole("button", { name: /Desktop Permissions/ })).toBeNull()
        expect(screen.queryByRole("button", { name: /Outbound Connection/ })).toBeNull()
        expect(await screen.findByRole("switch", { name: "Enable AI Agent" })).toBeInTheDocument()
        sigView.unmount()

        h.serverInfo = { ...h.serverInfo!, startup_mode: "desk-server" }
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /Summary & Service/ }))
        expect(screen.queryByRole("link", { name: "Desk" })).toBeNull()
        expect(screen.queryByRole("link", { name: "AI Agent" })).toBeNull()
        expect(screen.queryByRole("link", { name: "System Settings" })).toBeNull()
    })

    it("keeps service installation only in Summary step and exposes manual refresh on host readiness", async () => {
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

            fireEvent.click(screen.getByRole("button", { name: "Refresh status" }))
            await waitFor(() => expect(h.refetchServerInfo).toHaveBeenCalledTimes(1))

            fireEvent.click(screen.getByRole("button", { name: /Summary & Service/ }))
            expect(screen.getByText(/migrates your saved config\.toml/)).toBeInTheDocument()
            expect(screen.getByRole("button", { name: "Install Service" })).toBeInTheDocument()
        } finally {
            Object.defineProperty(window, "location", { configurable: true, value: originalLocation })
        }
    })

    it("saves require_secure_signaling immediately and supports standalone signaling verification and save", async () => {
        h.outbound = {
            ...h.outbound!,
            signaling_url: "wss://sig-old.example.com/api/desk/signaling",
            signaling_token_configured: true,
            signaling_revision: "sig-9",
        }
        h.verifyConnection.mockResolvedValueOnce({
            data: { ok: true, reached: true, auth_ok: true, secure: true },
        })

        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /Outbound Connection/ }))

        fireEvent.click(screen.getByRole("switch", { name: /Require TLS for public signaling/i }))
        await waitFor(() =>
            expect(h.updateOutbound).toHaveBeenCalledWith({
                data: { require_secure_signaling: false },
            }),
        )

        const sigCard = screen.getByText("Standalone Signaling Server").parentElement!.parentElement!
        fireEvent.click(within(sigCard).getByRole("button", { name: "Verify connection" }))
        await waitFor(() =>
            expect(h.verifyConnection).toHaveBeenCalledWith({
                data: { target: "signaling", expected_revision: "sig-9" },
            }),
        )

        fireEvent.change(within(sigCard).getByLabelText("Remote Signaling Server URL"), {
            target: { value: "wss://sig-new.example.com/api/desk/signaling" },
        })
        fireEvent.click(within(sigCard).getByRole("button", { name: "Save" }))
        await waitFor(() => expect(h.confirm).toHaveBeenCalledTimes(1))
        await waitFor(() =>
            expect(h.updateOutbound).toHaveBeenLastCalledWith({
                data: {
                    signaling: {
                        expected_revision: "sig-9",
                        url: "wss://sig-new.example.com/api/desk/signaling",
                        confirm_reuse: true,
                    },
                },
            }),
        )
    })

    it("fences out-of-order probes, verifies saved Manager token by revision, and confirms URL reuse", async () => {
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
        const mgrCard = screen.getByText("Enterprise Manager").parentElement!.parentElement!

        fireEvent.click(within(mgrCard).getByRole("button", { name: "Verify connection" }))
        await waitFor(() => expect(h.verifyConnection).toHaveBeenCalledTimes(1))
        expect(h.verifyConnection).toHaveBeenLastCalledWith({
            data: { target: "manager", expected_revision: "rev-7" },
        })

        const domainInput = within(mgrCard).getByLabelText("Manager domain")
        h.verifyConnection.mockReset()
        h.verifyConnection.mockImplementationOnce(
            () => new Promise((resolve) => { resolveFirst = resolve }),
        )
        fireEvent.change(domainInput, { target: { value: "slow.example.com" } })
        fireEvent.click(within(mgrCard).getByRole("button", { name: "Resolve" }))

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
        fireEvent.click(within(mgrCard).getByRole("button", { name: "Verify connection" }))
        await waitFor(() => expect(h.verifyConnection).toHaveBeenCalledTimes(2))
        expect(h.verifyConnection).toHaveBeenLastCalledWith({
            data: { target: "manager", input: "fresh.example.com", token: undefined },
        })

        fireEvent.click(within(mgrCard).getByRole("button", { name: /Advanced/ }))
        fireEvent.change(within(mgrCard).getByLabelText("Full connection URL"), {
            target: { value: "wss://new.example.com/api/desk/signaling" },
        })
        fireEvent.click(within(mgrCard).getByRole("button", { name: "Save" }))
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
        const mgrCard = screen.getByText("Enterprise Manager").parentElement!.parentElement!

        fireEvent.change(within(mgrCard).getByLabelText("Manager domain"), {
            target: { value: "brand-new.example.com" },
        })
        fireEvent.change(within(mgrCard).getByLabelText("API token"), {
            target: { value: "new-secret" },
        })
        fireEvent.click(within(mgrCard).getByRole("button", { name: "Save" }))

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

    it("requires re-entering api_key when switching main AI model protocol and resets protocol-specific fields", async () => {
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /AI & Approval Models/ }))
        const mainCard = screen.getByText("Main Conversation Model").closest("[class*='rounded-xl']")! as HTMLElement

        // default mode also shows AI Agent toggle
        expect(screen.getByRole("switch", { name: "Enable AI Agent" })).toBeInTheDocument()

        fireEvent.click(within(mainCard).getByRole("combobox"))
        fireEvent.click(await screen.findByRole("option", { name: "OpenAI Responses" }))

        expect(within(mainCard).getByText(/Re-enter the API key/i)).toBeInTheDocument()
        expect(within(mainCard).getByRole("button", { name: "Save" })).toBeDisabled()
        expect(within(mainCard).getByRole("button", { name: "Test connection" })).toBeDisabled()

        fireEvent.change(within(mainCard).getByLabelText("API Key"), {
            target: { value: "sk-new" },
        })
        fireEvent.click(within(mainCard).getByRole("button", { name: "Test connection" }))
        await waitFor(() => expect(h.testMainModel).toHaveBeenCalledTimes(1))
        expect(h.testMainModel).toHaveBeenCalledWith({
            data: expect.objectContaining({
                target: "draft",
                wire_protocol: "open_ai_responses",
                output_limit_field: "max_output_tokens",
                reasoning_contract: "conservative",
                anthropic_prefix_binding: false,
                request_options: {},
                api_key: "sk-new",
            }),
        })

        fireEvent.click(within(mainCard).getByRole("button", { name: "Save" }))
        await waitFor(() => expect(h.updateMainModel).toHaveBeenCalledTimes(1))
        expect(h.updateMainModel).toHaveBeenCalledWith({
            data: expect.objectContaining({
                wire_protocol: "open_ai_responses",
                output_limit_field: "max_output_tokens",
                reasoning_contract: "conservative",
                anthropic_prefix_binding: false,
                request_options: {},
                api_key: "sk-new",
            }),
        })
    })

    it("supports editing approval_timeout and configuring independent approval model with candidate_only hint", async () => {
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /Security & AI Policy/ }))

        fireEvent.click(screen.getByRole("button", { name: "Allow all (unattended)" }))
        fireEvent.click(screen.getByLabelText("Approval Timeout"))
        fireEvent.click(await screen.findByRole("option", { name: "2m" }))
        fireEvent.click(screen.getAllByRole("button", { name: "Save" })[0])

        await waitFor(() => expect(h.updateSecurity).toHaveBeenCalledTimes(1))
        expect(h.updateSecurity).toHaveBeenCalledWith({
            data: expect.objectContaining({
                allow_remote_control: true,
                allow_terminal: true,
                approval_timeout: 120,
            }),
        })

        fireEvent.click(screen.getByRole("button", { name: /AI & Approval Models/ }))
        fireEvent.click(screen.getByRole("button", { name: /Configure independent approval model/i }))
        const approvalCard = screen.getByText("AI Approval Model").closest("[class*='rounded-xl']")! as HTMLElement
        fireEvent.click(within(approvalCard).getByRole("button", { name: "Test connection" }))

        await waitFor(() => expect(h.testApprovalModel).toHaveBeenCalledTimes(1))
        await waitFor(() =>
            expect(h.toast).toHaveBeenCalledWith(
                expect.objectContaining({
                    description: expect.stringMatching(/do not record probe observations/i),
                }),
            ),
        )
    })

    it("sends manager expected_revision when toggling only manager_enabled", async () => {
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /Outbound Connection/ }))
        const mgrCard = screen.getByText("Enterprise Manager").parentElement!.parentElement!

        fireEvent.click(within(mgrCard).getByRole("switch", { name: "Enable manager connection" }))
        fireEvent.click(within(mgrCard).getByRole("button", { name: "Save" }))

        await waitFor(() =>
            expect(h.updateOutbound).toHaveBeenCalledWith({
                data: {
                    manager: { expected_revision: "rev-7" },
                    manager_enabled: false,
                },
            }),
        )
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

    it("allows adding TURN interfaces inline and blocks reversed port ranges", async () => {
        renderWizard()
        fireEvent.click(screen.getByRole("button", { name: /TURN Relay/ }))

        fireEvent.change(screen.getByLabelText("Relay Min Port"), { target: { value: "50100" } })
        fireEvent.change(screen.getByLabelText("Relay Max Port"), { target: { value: "50050" } })
        fireEvent.click(screen.getByRole("button", { name: "Save" }))
        expect(await screen.findByText(/Minimum port cannot exceed maximum port/i)).toBeInTheDocument()
        expect(h.updateTurnSettings).not.toHaveBeenCalled()

        fireEvent.change(screen.getByLabelText("Relay Min Port"), { target: { value: "50000" } })
        fireEvent.click(screen.getByRole("button", { name: /Add interface/i }))
        fireEvent.change(screen.getByLabelText("External Address"), {
            target: { value: "203.0.113.10:3478" },
        })
        fireEvent.click(screen.getByRole("button", { name: "Save" }))

        await waitFor(() =>
            expect(h.updateTurnSettings).toHaveBeenCalledWith({
                data: {
                    enable_turn: true,
                    realm: "localhost",
                    relay_min_port: 50000,
                    relay_max_port: 50050,
                    interfaces: [
                        {
                            transport: "udp",
                            listen: "0.0.0.0:3478",
                            external: "203.0.113.10:3478",
                        },
                    ],
                },
            }),
        )
    })
})
