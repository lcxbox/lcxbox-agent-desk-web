import { beforeEach, describe, expect, it, vi } from "vitest"
import { fireEvent, render, screen, waitFor } from "@testing-library/react"
import { QueryClient, QueryClientProvider } from "@tanstack/react-query"
import { MemoryRouter } from "react-router-dom"
import type { CurrentUserDto, ServerInfo } from "@/services/types"
import { getSetupWizardStatusQueryKey } from "@/services/hooks/setupWizardController/useGetSetupWizardStatus"

vi.mock("react-i18next", () => import("@/test-utils/i18n-mock").then((m) => m.reactI18nextMock()))

const h = vi.hoisted(() => ({
    user: undefined as CurrentUserDto | undefined,
    serverInfo: undefined as ServerInfo | undefined,
    statusVisited: false as boolean | undefined,
    statusQueryEnabled: [] as boolean[],
    markVisited: vi.fn(async () => ({ success: true, data: { visited: true } })),
    navigate: vi.fn(),
    toast: vi.fn(),
}))

vi.mock("react-router-dom", async (importOriginal) => {
    const actual = await importOriginal<typeof import("react-router-dom")>()
    return {
        ...actual,
        useNavigate: () => h.navigate,
    }
})
vi.mock("@/hooks/use-toast", () => ({ useToast: () => ({ toast: h.toast }) }))
vi.mock("@/services/hooks/userController/useGetCurrentUser", () => ({
    useGetCurrentUser: () => ({ data: h.user ? { data: h.user } : undefined }),
}))
vi.mock("@/services/hooks/systemController/useQueryServerInfo", () => ({
    useQueryServerInfo: () => ({ data: h.serverInfo ? { data: h.serverInfo } : undefined }),
}))
vi.mock("@/services/hooks/setupWizardController/useGetSetupWizardStatus", () => ({
    getSetupWizardStatusQueryKey: () => [{ url: "/api/system/setup-wizard/status" }] as const,
    useGetSetupWizardStatus: (options?: { query?: { enabled?: boolean } }) => {
        const enabled = options?.query?.enabled ?? true
        h.statusQueryEnabled.push(enabled)
        return {
            data: enabled && h.statusVisited !== undefined
                ? { data: { visited: h.statusVisited } }
                : undefined,
        }
    },
}))
vi.mock("@/services/hooks/setupWizardController/useMarkSetupWizardVisited", () => ({
    useMarkSetupWizardVisited: () => ({
        mutateAsync: h.markVisited,
        isPending: false,
    }),
}))

import { SetupWizardPrompt } from "./setup-wizard-prompt"

function renderPrompt(pathname = "/desk/list") {
    const queryClient = new QueryClient()
    queryClient.setQueryData(getSetupWizardStatusQueryKey(), {
        success: true,
        data: { visited: false },
    })
    const result = render(
        <QueryClientProvider client={queryClient}>
            <MemoryRouter initialEntries={[pathname]}>
                <SetupWizardPrompt />
            </MemoryRouter>
        </QueryClientProvider>,
    )
    return { ...result, queryClient }
}

beforeEach(() => {
    h.user = { name: "owner", access: "admin" }
    h.serverInfo = { startup_mode: "default", platform: "macos" } as ServerInfo
    h.statusVisited = false
    h.statusQueryEnabled = []
    h.markVisited.mockClear()
    h.navigate.mockClear()
    h.toast.mockClear()
})

describe("SetupWizardPrompt", () => {
    it("waits for both user and serverInfo before enabling the status query", () => {
        h.user = undefined
        const first = renderPrompt()
        expect(h.statusQueryEnabled.at(-1)).toBe(false)
        expect(screen.queryByRole("dialog")).toBeNull()
        first.unmount()

        h.user = { name: "owner", access: "admin" }
        h.serverInfo = undefined
        renderPrompt()
        expect(h.statusQueryEnabled.at(-1)).toBe(false)
        expect(screen.queryByRole("dialog")).toBeNull()
    })

    it("suppresses prompt for device_user, session-worker, wizard route, and visited state", () => {
        h.user = { name: "guest", access: "device_user", target_connection_id: "c1" }
        let view = renderPrompt()
        expect(h.statusQueryEnabled.at(-1)).toBe(false)
        expect(screen.queryByRole("dialog")).toBeNull()
        view.unmount()

        h.user = { name: "owner", access: "admin" }
        h.serverInfo = { startup_mode: "session-worker", platform: "linux" } as ServerInfo
        view = renderPrompt()
        expect(h.statusQueryEnabled.at(-1)).toBe(false)
        view.unmount()

        h.serverInfo = { startup_mode: "default", platform: "linux" } as ServerInfo
        view = renderPrompt("/system/setup-wizard")
        expect(h.statusQueryEnabled.at(-1)).toBe(false)
        view.unmount()

        h.statusVisited = true
        renderPrompt("/desk/list")
        expect(screen.queryByRole("dialog")).toBeNull()
    })

    it("persists visited, updates cache, and navigates when opening the wizard", async () => {
        const { queryClient } = renderPrompt()
        expect(await screen.findByRole("dialog")).toBeInTheDocument()

        fireEvent.click(screen.getByRole("button", { name: "Open Wizard" }))
        await waitFor(() => expect(h.markVisited).toHaveBeenCalledTimes(1))
        await waitFor(() => expect(h.navigate).toHaveBeenCalledWith("/system/setup-wizard"))
        const cached = queryClient.getQueryData<{ data: { visited: boolean } }>(
            getSetupWizardStatusQueryKey(),
        )
        expect(cached?.data.visited).toBe(true)
    })

    it("persists visited, updates cache, and shows reminder toast when skipping", async () => {
        const { queryClient } = renderPrompt()
        expect(await screen.findByRole("dialog")).toBeInTheDocument()

        fireEvent.click(screen.getByRole("button", { name: "Not Now" }))
        await waitFor(() => expect(h.markVisited).toHaveBeenCalledTimes(1))
        await waitFor(() => expect(h.toast).toHaveBeenCalledTimes(1))
        const cached = queryClient.getQueryData<{ data: { visited: boolean } }>(
            getSetupWizardStatusQueryKey(),
        )
        expect(cached?.data.visited).toBe(true)
        expect(h.navigate).not.toHaveBeenCalled()
    })
})
