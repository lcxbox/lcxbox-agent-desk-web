import { describe, it, expect, vi, beforeEach } from "vitest"
import { render, screen, fireEvent, waitFor } from "@testing-library/react"

vi.mock("react-i18next", () => import("@/test-utils/i18n-mock").then((m) => m.reactI18nextMock()))

const h = vi.hoisted(() => ({
    initSystem: vi.fn(async (_request: { data: Record<string, unknown> }) => ({ success: true })),
    navigate: vi.fn(), hostRequired: true,
}))

vi.mock("react-router-dom", () => ({ useNavigate: () => h.navigate }))
vi.mock("@tanstack/react-query", () => ({ useQueryClient: () => ({ removeQueries: vi.fn() }) }))
vi.mock("@/hooks/use-toast", () => ({ useToast: () => ({ toast: vi.fn() }) }))
vi.mock("@/components/mode-toggle", () => ({ ModeToggle: () => null }))
vi.mock("@/components/language-toggle", () => ({ LanguageToggle: () => null }))
vi.mock("@/components/telemetry-disclosure", () => ({ TelemetryDisclosure: () => null }))
vi.mock("@/components/legal-agreement", () => ({
    AgreementConsent: ({ onCheckedChange }: { onCheckedChange: (checked: boolean) => void }) => (
        <button type="button" onClick={() => onCheckedChange(true)}>accept agreement</button>
    ),
}))
vi.mock("@/services/hooks/systemController/useInitSystem", () => ({
    useInitSystem: () => ({ mutateAsync: h.initSystem }),
}))
vi.mock("@/services/hooks/systemController/useInitRequirements", () => ({
    useInitRequirements: () => ({
        data: { data: { bootstrap_token_required: false, host_required: h.hostRequired } },
        isLoading: false,
        isError: false,
        refetch: vi.fn(),
    }),
}))
vi.mock("@/services/hooks/connectionController/useVerifyConnection", () => ({
    useVerifyConnection: () => ({ mutateAsync: vi.fn() }),
}))

import InitPage from "./init-page"

/** Fill the account step and skip the manager step to reach the last step. */
function reachTheSecurityStep() {
    render(<InitPage />)
    fireEvent.change(screen.getByPlaceholderText("Admin Username"), { target: { value: "owner" } })
    fireEvent.change(screen.getByPlaceholderText("Admin Password"), { target: { value: "secret1" } })
    fireEvent.change(screen.getByPlaceholderText("Confirm Password"), { target: { value: "secret1" } })
    fireEvent.click(screen.getByText("accept agreement"))
    fireEvent.click(screen.getByText("Next"))
    if (h.hostRequired) fireEvent.click(screen.getByText("Skip"))
}

function submittedPayload() {
    return h.initSystem.mock.calls[0][0].data
}

beforeEach(() => {
    h.initSystem.mockClear()
    h.hostRequired = true
})

describe("InitPage", () => {
    it("skips all host choices for standalone signaling", async () => {
        h.hostRequired = false
        reachTheSecurityStep()
        expect(screen.queryByText("Skip")).not.toBeInTheDocument()
        expect(screen.queryByRole("switch")).not.toBeInTheDocument()
        fireEvent.click(screen.getByText("Finish"))
        await waitFor(() => expect(h.initSystem).toHaveBeenCalled())
        expect(submittedPayload().host).toBeUndefined()
    })

    it("offers AI commands on and submits the switch", async () => {
        reachTheSecurityStep()
        const commands = screen.getByRole("switch", { name: "Allow AI to run commands" })
        expect(commands).toBeChecked()

        fireEvent.click(screen.getByText("Finish"))
        await waitFor(() => expect(h.initSystem).toHaveBeenCalled())
        expect((submittedPayload().host as {ai_exec_enabled: boolean}).ai_exec_enabled).toBe(true)
    })

    it("submits AI commands off when the owner turns the switch off", async () => {
        reachTheSecurityStep()
        fireEvent.click(screen.getByRole("switch", { name: "Allow AI to run commands" }))

        fireEvent.click(screen.getByText("Finish"))
        await waitFor(() => expect(h.initSystem).toHaveBeenCalled())
        expect((submittedPayload().host as {ai_exec_enabled: boolean}).ai_exec_enabled).toBe(false)
    })
})
