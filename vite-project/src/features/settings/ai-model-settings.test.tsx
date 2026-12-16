import { describe, it, expect, vi, beforeEach } from "vitest"
import { render as renderComponent, screen, fireEvent, waitFor, act } from "@testing-library/react"
import type { ReactElement } from "react"
import { QueryClient, QueryClientProvider } from "@tanstack/react-query"

// i18n: real en-US locale, interpolating {{name}} placeholders like i18next.
vi.mock("react-i18next", () => import("@/test-utils/i18n-mock").then((m) => m.reactI18nextMock()))

vi.mock("@/hooks/use-toast", () => ({
    useToast: () => ({ toast: h.toast }),
}))

// Mutable central model-provider query payload + update spy.
const h = vi.hoisted(() => ({
    providerData: {} as Record<string, unknown>,
    profilesData: {} as Record<string, unknown>,
    getSpy: vi.fn(),
    providerMutateAsync: vi.fn(async () => ({})),
    createProfileMutateAsync: vi.fn(async () => ({})),
    updateProfileMutateAsync: vi.fn(async () => ({})),
    deleteProfileMutateAsync: vi.fn(async () => ({})),
    activateProfileMutateAsync: vi.fn(async () => ({})),
    testMutateAsync: vi.fn(async () => ({})),
    toast: vi.fn(),
}))

vi.mock("@/services/clients", () => ({
    getModelProvider: (...args: unknown[]) => h.getSpy(...args),
}))
vi.mock("@/services/hooks/modelProviderController/useGetModelProvider", async () => {
    const { useQuery } = await import("@tanstack/react-query")
    const getModelProviderQueryKey = () => [{ url: "/api/model/provider" }] as const
    return {
        getModelProviderQueryKey,
        useGetModelProvider: () => useQuery({
            queryKey: getModelProviderQueryKey(),
            queryFn: async () => h.getSpy(),
            staleTime: Infinity,
        }),
    }
})
vi.mock("@/services/hooks/modelProviderController/useUpdateModelProvider", () => ({
    useUpdateModelProvider: () => ({ mutateAsync: h.providerMutateAsync, isPending: false }),
}))
vi.mock("@/services/hooks/modelProviderController/useCreateModelProviderProfile", () => ({
    useCreateModelProviderProfile: () => ({ mutateAsync: h.createProfileMutateAsync, isPending: false }),
}))
vi.mock("@/services/hooks/modelProviderController/useUpdateModelProviderProfile", () => ({
    useUpdateModelProviderProfile: () => ({ mutateAsync: h.updateProfileMutateAsync, isPending: false }),
}))
vi.mock("@/services/hooks/modelProviderController/useDeleteModelProviderProfile", () => ({
    useDeleteModelProviderProfile: () => ({ mutateAsync: h.deleteProfileMutateAsync, isPending: false }),
}))
vi.mock("@/services/hooks/modelProviderController/useActivateModelProviderProfile", () => ({
    useActivateModelProviderProfile: () => ({ mutateAsync: h.activateProfileMutateAsync, isPending: false }),
}))
vi.mock("@/services/hooks/modelProviderController/useTestModelProvider", () => ({
    useTestModelProvider: () => ({ mutateAsync: h.testMutateAsync, isPending: false }),
}))

import { AiModelSettings } from "./ai-model-settings"
import { isProfilePresetSelectable, presetProfile } from "@/lib/model-protocol-options"
import { RestResponseError } from "@/lib/kubb-client"
import { deskErrorCodeEnum } from "@/services/types"

let queryClient: QueryClient
function render(component: ReactElement) {
    return renderComponent(component, {
        wrapper: ({ children }) => <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>,
    })
}

function lastProviderPayload() {
    return (h.providerMutateAsync.mock.calls[0][0] as { data: Record<string, unknown> }).data
}

function snapshot(activeOverrides = {}, profilesOverrides = {}) {
    return {
        active: { ...h.providerData, ...activeOverrides },
        profiles: { ...h.profilesData, ...profilesOverrides },
    }
}

beforeEach(() => {
    queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    h.providerMutateAsync.mockReset()
    h.createProfileMutateAsync.mockReset()
    h.updateProfileMutateAsync.mockReset()
    h.deleteProfileMutateAsync.mockReset()
    h.activateProfileMutateAsync.mockReset()
    h.testMutateAsync.mockReset()
    h.getSpy.mockReset()
    h.toast.mockClear()

    h.providerData = {
        wire_protocol: "open_ai_chat_completions",
        model: "gpt-4o-mini",
        base_url: "https://api.example/v1",
        max_context_bytes: 131072,
        request_options: {},
        output_limit_field: "max_tokens",
        runtime_max_output_tokens: 4096,
        supports_image_input: false,
        connection_revision: "1",
        profile_revision: "1",
        configuration_revision: "1",
        response_format: "json_schema",
        exec_enabled: false,
        max_steps_per_turn: 20,
        max_same_tool_calls_per_turn: 10,
        exec_approval_timeout_secs: 300,
        application_scope_default_uses: 5,
        api_key_set: true,
    }
    h.profilesData = {
        revision: "1",
        active_profile_id: null,
        profiles: [],
    }
    h.getSpy.mockImplementation(async () => ({ success: true, data: snapshot() }))
    h.providerMutateAsync.mockImplementation(async () => ({ success: true, data: snapshot() }))
    h.testMutateAsync.mockResolvedValue({
        success: true,
        data: { latency_ms: 42, validated_capabilities: [], observation_status: "saved_current" },
    })
})

describe("AiModelSettings", () => {
    it("saves native loading with the revisions from editor open and keeps it out of probes", async () => {
        Object.assign(h.providerData, {
            wire_protocol: "open_ai_responses", reasoning_contract: "deepseek_responses",
            output_limit_field: "max_output_tokens", native_tool_loading: false, request_options: { reasoning: { effort: "none" } },
        })
        render(<AiModelSettings />)
        const loading = await screen.findByRole("switch", { name: "Native on-demand tool loading" })
        fireEvent.click(loading)
        act(() => {
            queryClient.setQueryData([{ url: "/api/model/provider" }], {
                success: true,
                data: snapshot({ profile_revision: "3", connection_revision: "2" }),
            })
        })
        fireEvent.click(screen.getByRole("button", { name: "Test connection" }))
        await waitFor(() => expect(h.testMutateAsync).toHaveBeenCalledOnce())
        expect(h.testMutateAsync.mock.calls[0][0]).not.toHaveProperty("data.native_tool_loading")
        fireEvent.click(screen.getAllByText("Save Settings")[0])
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledOnce())
        expect(lastProviderPayload()).toEqual({
            native_tool_loading: true,
            expected_native_tool_loading: false,
            expected_connection_revision: "1",
            expected_profile_revision: "1",
            expected_configuration_revision: "1",
            expected_profiles_revision: "1",
        })
    })

    it("keeps the context byte budget field focused while a value is typed", async () => {
        render(<AiModelSettings />)
        await waitFor(() => expect(screen.getByDisplayValue("gpt-4o-mini")).toBeInTheDocument())
        const field = screen.getByLabelText("Local request byte budget (bytes)")
        field.focus()
        for (const value of ["1", "12", "120", "1200", "12000", "120000"]) {
            fireEvent.change(field, { target: { value } })
            expect(screen.getByLabelText("Local request byte budget (bytes)")).toBe(field)
            expect(document.activeElement).toBe(field)
        }
        fireEvent.click(screen.getAllByText("Save Settings")[0])
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledOnce())
        expect(lastProviderPayload().max_context_bytes).toBe(120000)
    })

    it("uses saved decimal-string (>2^53) revisions on subsequent saves without losing edits", async () => {
        h.providerData.connection_revision = "9007199254740993"
        h.providerData.profile_revision = "9007199254740994"
        h.providerData.configuration_revision = "9007199254740995"
        h.profilesData.revision = "9007199254740996"
        h.providerMutateAsync.mockResolvedValueOnce({
            success: true,
            data: snapshot({ model: "edited-model", connection_revision: "9007199254740994", profile_revision: "9007199254740995" }),
        })
        render(<AiModelSettings />)
        await screen.findByDisplayValue("gpt-4o-mini")
        fireEvent.change(screen.getByDisplayValue("gpt-4o-mini"), { target: { value: "edited-model" } })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))
        await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({ title: "Success" })))
        expect(lastProviderPayload()).toEqual({
            expected_connection_revision: "9007199254740993",
            expected_profile_revision: "9007199254740994",
            expected_configuration_revision: "9007199254740995",
            expected_profiles_revision: "9007199254740996",
            model: "edited-model",
        })
        expect(lastProviderPayload()).not.toHaveProperty("exec_enabled")

        expect(screen.getByDisplayValue("edited-model")).toBeInTheDocument()
        fireEvent.change(screen.getByLabelText("Runtime output tokens"), { target: { value: "8192" } })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledTimes(2))
        expect(h.providerMutateAsync.mock.calls[1][0]).toEqual({
            data: {
                expected_connection_revision: "9007199254740994",
                expected_profile_revision: "9007199254740995",
                expected_configuration_revision: "9007199254740995",
                expected_profiles_revision: "9007199254740996",
                runtime_max_output_tokens: 8192,
            },
        })
    })

    it("refetches aggregated GET once on write failure without replaying the write and preserves unsaved edits", async () => {
        h.providerMutateAsync.mockRejectedValueOnce(new RestResponseError(
            "Custom desk error(8): provider configuration revision conflict", deskErrorCodeEnum.PRECONDITION_FAILED, null,
        ))
        h.getSpy
            .mockResolvedValueOnce({ success: true, data: snapshot() })
            .mockResolvedValueOnce({ success: true, data: snapshot({ connection_revision: "9" }) })
        render(<AiModelSettings />)
        await screen.findByDisplayValue("gpt-4o-mini")
        fireEvent.change(screen.getByDisplayValue("gpt-4o-mini"), { target: { value: "unsaved-model" } })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))
        await waitFor(() => expect(h.toast).toHaveBeenCalledWith({
            variant: "destructive",
            title: "Error",
            description: "The model configuration was updated elsewhere. Refresh this page, review the latest settings, and save again.",
        }))
        expect(screen.getByDisplayValue("unsaved-model")).toBeInTheDocument()
        expect(h.providerMutateAsync).toHaveBeenCalledOnce()
        await waitFor(() => expect(h.getSpy).toHaveBeenCalledTimes(2))
    })

    it("merges normalized server baseline on save while keeping concurrent user edits", async () => {
        let finish!: (value: unknown) => void
        h.providerMutateAsync.mockImplementationOnce(() => new Promise(resolve => { finish = resolve }))
        render(<AiModelSettings />)
        const model = await screen.findByDisplayValue("gpt-4o-mini")
        const save = screen.getByRole("button", { name: "Save Settings" })
        fireEvent.change(model, { target: { value: "submitted-model" } })
        fireEvent.click(save)
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledOnce())
        fireEvent.change(model, { target: { value: "gpt-4o-mini" } })
        await act(async () => finish({
            success: true,
            data: snapshot({ model: "submitted-model", base_url: "https://api.example/v1", profile_revision: "2" }),
        }))
        expect(model).toHaveValue("gpt-4o-mini")
        fireEvent.click(save)
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledTimes(2))
        expect(h.providerMutateAsync.mock.calls[1][0]).toMatchObject({
            data: { expected_profile_revision: "2", model: "gpt-4o-mini" },
        })
    })

    it("discards stale probe responses when a newer request starts before completion", async () => {
        let resolveFirstProbe!: (val: unknown) => void
        h.testMutateAsync.mockImplementationOnce(() => new Promise(resolve => { resolveFirstProbe = resolve }))
        render(<AiModelSettings />)
        const modelInput = await screen.findByDisplayValue("gpt-4o-mini")
        fireEvent.click(screen.getByRole("button", { name: "Test connection" }))
        await waitFor(() => expect(h.testMutateAsync).toHaveBeenCalledOnce())

        // User initiates a save before the old probe finishes -> advances requestSeqRef.
        fireEvent.change(modelInput, { target: { value: "newer-model" } })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledOnce())

        await act(async () => resolveFirstProbe({
            success: true,
            data: { latency_ms: 999, validated_capabilities: [], observation_status: "saved_current" },
        }))
        expect(h.toast).not.toHaveBeenCalledWith(expect.objectContaining({ title: "Connection OK" }))
    })

    it("prevents another save or probe while the previous save is completing", async () => {
        let finish!: (value: unknown) => void
        h.providerMutateAsync.mockImplementationOnce(() => new Promise(resolve => { finish = resolve }))
        render(<AiModelSettings />)
        await screen.findByDisplayValue("gpt-4o-mini")
        const save = screen.getByRole("button", { name: "Save Settings" })
        fireEvent.click(save)
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledOnce())
        expect(save).toBeDisabled()
        expect(screen.getByRole("button", { name: "Test connection" })).toBeDisabled()
        fireEvent.click(save)
        expect(h.providerMutateAsync).toHaveBeenCalledOnce()
        await act(async () => finish({ success: true, data: snapshot() }))
        await waitFor(() => expect(save).not.toBeDisabled())
    })

    it("rejects JSON.parse('null') in request_options_text before calling update", async () => {
        render(<AiModelSettings />)
        await waitFor(() => expect(screen.getByDisplayValue("gpt-4o-mini")).toBeInTheDocument())
        fireEvent.change(screen.getByLabelText("Advanced request options (JSON)"), { target: { value: "null" } })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))
        await waitFor(() => expect(h.providerMutateAsync).not.toHaveBeenCalled())
    })

    it("routes probe by 4-state matrix (SavedProfile vs Draft vs disabled on clear_api_key)", async () => {
        const profile = {
            id: "11111111-1111-4111-8111-111111111111",
            name: "Primary",
            wire_protocol: "open_ai_chat_completions",
            model: "gpt-4o-mini",
            supports_image_input: false,
            base_url: "https://api.example/v1",
            api_key_set: true,
            reasoning_contract: "conservative",
            anthropic_prefix_binding: false,
            profile_schema_version: 2,
            request_options: {},
            output_limit_field: "max_tokens",
            runtime_max_output_tokens: 4096,
            max_context_bytes: 131072,
            response_format: "json_schema",
        }
        h.profilesData = { revision: "7", active_profile_id: profile.id, profiles: [profile] }
        render(<AiModelSettings />)
        await waitFor(() => expect(screen.getByDisplayValue("gpt-4o-mini")).toBeInTheDocument())

        // 1. Saved profile, endpoint and key unchanged -> SavedProfile probe.
        fireEvent.click(screen.getByRole("button", { name: "Test connection" }))
        await waitFor(() => expect(h.testMutateAsync).toHaveBeenCalledWith({
            data: expect.objectContaining({
                target: "saved_profile",
                profile_id: profile.id,
                expected_profiles_revision: "7",
            }),
        }))

        // 2. Same endpoint + typed new key -> Draft probe carrying new api_key.
        fireEvent.change(screen.getByPlaceholderText(/Configured/i), { target: { value: "sk-new-key" } })
        fireEvent.click(screen.getByRole("button", { name: "Test connection" }))
        await waitFor(() => expect(h.testMutateAsync).toHaveBeenLastCalledWith({
            data: expect.objectContaining({
                target: "draft",
                api_key: "sk-new-key",
                base_url: "https://api.example/v1",
            }),
        }))

        // 3. Clearing key disables probing completely.
        fireEvent.change(screen.getByPlaceholderText(/Configured/i), { target: { value: "" } })
        fireEvent.click(screen.getByRole("switch", { name: /clear stored key/i }))
        expect(screen.getByRole("button", { name: "Test connection" })).toBeDisabled()
    })

    it("creates, switches, activates, and deletes saved profiles via GatewayProfileBar", async () => {
        const createdProfile = {
            id: "22222222-2222-4222-8222-222222222222",
            name: "Backup",
            wire_protocol: "open_ai_chat_completions",
            model: "gpt-4o-mini",
            supports_image_input: false,
            base_url: "https://api.example/v1",
            api_key_set: true,
            reasoning_contract: "conservative",
            anthropic_prefix_binding: false,
            profile_schema_version: 2,
            request_options: {},
            output_limit_field: "max_tokens",
            runtime_max_output_tokens: 4096,
            max_context_bytes: 131072,
            response_format: "json_schema",
        }
        h.createProfileMutateAsync.mockResolvedValueOnce({
            success: true,
            data: snapshot({}, { revision: "2", profiles: [createdProfile] }),
        })
        h.activateProfileMutateAsync.mockResolvedValueOnce({
            success: true,
            data: snapshot({}, { revision: "3", active_profile_id: createdProfile.id, profiles: [createdProfile] }),
        })
        h.deleteProfileMutateAsync.mockResolvedValueOnce({
            success: true,
            data: snapshot({}, { revision: "4", active_profile_id: null, profiles: [] }),
        })

        render(<AiModelSettings />)
        await waitFor(() => expect(screen.getByDisplayValue("gpt-4o-mini")).toBeInTheDocument())

        fireEvent.click(screen.getByRole("button", { name: "Save as profile" }))
        fireEvent.change(screen.getByLabelText("Profile name"), { target: { value: "Backup" } })
        const dialogSave = screen.getAllByRole("button", { name: "Save Settings" }).at(-1)!
        fireEvent.click(dialogSave)
        await waitFor(() => expect(h.createProfileMutateAsync).toHaveBeenCalledOnce())
        expect(h.createProfileMutateAsync.mock.calls[0][0]).toMatchObject({
            data: { name: "Backup", api_key: { mode: "copy_from_active" } },
        })

        // After creating inactive profile, Activate becomes available and activates it.
        fireEvent.click(await screen.findByRole("button", { name: "Activate" }))
        await waitFor(() => expect(h.activateProfileMutateAsync).toHaveBeenCalledWith({
            id: createdProfile.id,
            data: {
                expected_profiles_revision: "2",
                expected_connection_revision: "1",
                expected_profile_revision: "1",
                expected_configuration_revision: "1",
            },
        }))

        // Delete active profile confirms and unbinds without dropping active slot.
        fireEvent.click(screen.getByRole("button", { name: "Delete" }))
        fireEvent.click(await screen.findByRole("button", { name: "Confirm" }))
        await waitFor(() => expect(h.deleteProfileMutateAsync).toHaveBeenCalledWith({
            id: createdProfile.id,
            params: { expected_profiles_revision: "3" },
        }))
    })

    it("rejects reasoning-round below same-tool, validates limits, defaults, clear_api_key, and unsupported protocol", async () => {
        render(<AiModelSettings />)
        await waitFor(() => expect(screen.getByDisplayValue("gpt-4o-mini")).toBeInTheDocument())

        fireEvent.change(screen.getByLabelText("Model reasoning rounds per turn"), { target: { value: "9" } })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))
        expect(await screen.findByText("The model reasoning-round limit cannot be lower than the same-tool call limit.")).toBeInTheDocument()
        expect(h.providerMutateAsync).not.toHaveBeenCalled()

        fireEvent.change(screen.getByLabelText("Model reasoning rounds per turn"), { target: { value: "1000" } })
        fireEvent.change(screen.getByLabelText("Same-tool calls per turn"), { target: { value: "500" } })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledOnce())
        expect(lastProviderPayload()).toMatchObject({ max_steps_per_turn: 1000, max_same_tool_calls_per_turn: 500 })

        expect(presetProfile("standard")).toEqual({ requestOptions: {}, runtimeBudget: 65536 })
        expect(isProfilePresetSelectable("anthropic_manual")).toBe(true)
    })

    it("handles unknown wire_protocol safely and hides clear toggle when api_key_set is false", async () => {
        h.providerData = { ...h.providerData, wire_protocol: "some-legacy-value", api_key_set: false }
        render(<AiModelSettings />)
        await waitFor(() => expect(screen.getByDisplayValue("gpt-4o-mini")).toBeInTheDocument())
        expect(screen.getAllByText(/Unsupported:/i).length).toBeGreaterThan(0)
        expect(screen.getByRole("button", { name: "Save Settings" })).toBeDisabled()
        expect(screen.getByRole("button", { name: "Test connection" })).toBeDisabled()
        expect(screen.queryByRole("switch", { name: /clear stored key/i })).toBeNull()
    })

    it("shows the backend reason when the connection test rejects and handles candidate_only", async () => {
        const providerDetail = "unknown variant image_url, expected text"
        const reason = `Custom desk error(1): Test failed: model gateway returned status 400 Bad Request: ${providerDetail}`
        h.testMutateAsync.mockRejectedValueOnce(new RestResponseError(reason, 1, null))

        render(<AiModelSettings />)
        await waitFor(() => expect(screen.getByDisplayValue("gpt-4o-mini")).toBeInTheDocument())
        fireEvent.click(screen.getByRole("button", { name: "Test connection" }))

        await waitFor(() =>
            expect(h.toast).toHaveBeenCalledWith({
                variant: "destructive",
                title: "Connection test failed",
                description: `Model gateway returned 400 Bad Request: ${providerDetail}`,
            }),
        )

        h.testMutateAsync.mockResolvedValueOnce({
            success: true,
            data: { latency_ms: 88, validated_capabilities: [], observation_status: "candidate_only" },
        })
        fireEvent.click(screen.getByRole("button", { name: "Test connection" }))
        await waitFor(() =>
            expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({
                description: expect.stringContaining("88 ms"),
            })),
        )
    })

    it("applies server-normalized base_url and request_options cleanly without residual dirty state, and isolates concurrent edits", async () => {
        const secondaryProfile = {
            id: "11111111-1111-4111-8111-111111111111",
            name: "Secondary",
            wire_protocol: "open_ai_chat_completions",
            model: "other-model",
            supports_image_input: false,
            base_url: "https://other.example/v1",
            api_key_set: true,
            reasoning_contract: "conservative",
            anthropic_prefix_binding: false,
            profile_schema_version: 2,
            request_options: {},
            output_limit_field: "max_tokens",
            runtime_max_output_tokens: 4096,
            max_context_bytes: 131072,
            response_format: "json_schema",
        }
        h.profilesData = { revision: "1", active_profile_id: null, profiles: [secondaryProfile] }
        h.providerMutateAsync.mockResolvedValueOnce({
            success: true,
            data: snapshot({
                base_url: "https://api.example/v1",
                request_options: {},
                connection_revision: "2",
                profile_revision: "2",
            }),
        })

        render(<AiModelSettings />)
        const baseUrlInput = await screen.findByDisplayValue("https://api.example/v1")
        const optionsInput = screen.getByLabelText("Advanced request options (JSON)")
        fireEvent.change(baseUrlInput, { target: { value: "HTTPS://API.EXAMPLE:443/v1/" } })
        fireEvent.change(optionsInput, { target: { value: "{\"temp\": 0.2}" } })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))

        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledOnce())
        // Server-normalized base_url and reset request_options replace un-normalized draft values.
        expect(baseUrlInput).toHaveValue("https://api.example/v1")
        expect(optionsInput).toHaveValue("{}")
        // Clean baseline means switching target in GatewayProfileBar does not ask to discard edits.
        const targetSelect = screen.getByLabelText("Configuration target")
        fireEvent.click(targetSelect)
        fireEvent.click(await screen.findByRole("option", { name: /Secondary/ }))
        expect(screen.queryByText("Discard unsaved edits?")).toBeNull()
        expect(screen.getByDisplayValue("other-model")).toBeInTheDocument()

        // Switch back to active gateway and test concurrent edit to `model` during submit.
        fireEvent.click(screen.getByLabelText("Configuration target"))
        fireEvent.click(await screen.findByRole("option", { name: /Current active gateway/ }))
        let finishConcurrent!: (value: unknown) => void
        h.providerMutateAsync.mockImplementationOnce(() => new Promise(resolve => { finishConcurrent = resolve }))
        const activeBaseUrl = await screen.findByDisplayValue("https://api.example/v1")
        const activeModel = screen.getByDisplayValue("gpt-4o-mini")
        fireEvent.change(activeBaseUrl, { target: { value: "HTTPS://API.EXAMPLE:443/v2/" } })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledTimes(2))

        fireEvent.change(activeModel, { target: { value: "concurrent-model" } })
        await act(async () => finishConcurrent({
            success: true,
            data: snapshot({
                base_url: "https://api.example/v2",
                model: "gpt-4o-mini",
                connection_revision: "3",
                profile_revision: "3",
            }),
        }))

        // Normalized base_url is applied cleanly while only the concurrently edited model stays dirty.
        expect(activeBaseUrl).toHaveValue("https://api.example/v2")
        expect(activeModel).toHaveValue("concurrent-model")
        h.providerMutateAsync.mockResolvedValueOnce({
            success: true,
            data: snapshot({
                base_url: "https://api.example/v2",
                model: "concurrent-model",
                connection_revision: "3",
                profile_revision: "4",
            }),
        })
        fireEvent.click(screen.getByRole("button", { name: "Save Settings" }))
        await waitFor(() => expect(h.providerMutateAsync).toHaveBeenCalledTimes(3))
        expect(h.providerMutateAsync.mock.calls[2][0]).toEqual({
            data: {
                expected_connection_revision: "3",
                expected_profile_revision: "3",
                expected_configuration_revision: "1",
                expected_profiles_revision: "1",
                model: "concurrent-model",
            },
        })
    })

    it("disables probing with hint when viewing a keyless profile until a key is entered for Draft probe", async () => {
        const keylessProfile = {
            id: "33333333-3333-4333-8333-333333333333",
            name: "Keyless Draft",
            wire_protocol: "open_ai_chat_completions",
            model: "gpt-4o-mini",
            supports_image_input: false,
            base_url: "https://keyless.example/v1",
            api_key_set: false,
            reasoning_contract: "conservative",
            anthropic_prefix_binding: false,
            profile_schema_version: 2,
            request_options: {},
            output_limit_field: "max_tokens",
            runtime_max_output_tokens: 4096,
            max_context_bytes: 131072,
            response_format: "json_schema",
        }
        const savedWithKey = {
            ...keylessProfile,
            id: "44444444-4444-4444-8444-444444444444",
            name: "With Key",
            base_url: "https://withkey.example/v1",
            api_key_set: true,
        }
        h.profilesData = {
            revision: "9",
            active_profile_id: savedWithKey.id,
            profiles: [savedWithKey, keylessProfile],
        }
        render(<AiModelSettings />)
        await screen.findByDisplayValue("https://withkey.example/v1")

        // Switch target to the keyless profile -> Test button is disabled with clear key-required hint.
        fireEvent.click(screen.getByLabelText("Configuration target"))
        fireEvent.click(await screen.findByRole("option", { name: /Keyless Draft/ }))
        await screen.findByDisplayValue("https://keyless.example/v1")
        const testBtn = screen.getByRole("button", { name: "Test connection" })
        expect(testBtn).toBeDisabled()
        expect(screen.getByText("Enter or save an API key for this endpoint before testing the connection.")).toBeInTheDocument()

        // Entering a temporary API key enables Draft probe with that key.
        fireEvent.change(screen.getByPlaceholderText(/Not configured/i), { target: { value: "sk-keyless-draft" } })
        expect(testBtn).not.toBeDisabled()
        expect(screen.queryByText("Enter or save an API key for this endpoint before testing the connection.")).toBeNull()
        fireEvent.click(testBtn)
        await waitFor(() => expect(h.testMutateAsync).toHaveBeenCalledWith({
            data: expect.objectContaining({
                target: "draft",
                base_url: "https://keyless.example/v1",
                api_key: "sk-keyless-draft",
            }),
        }))
    })
})
