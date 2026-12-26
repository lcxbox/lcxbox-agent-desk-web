import { beforeEach, describe, expect, it, vi } from "vitest"
import { fireEvent, render, screen, waitFor } from "@testing-library/react"

vi.mock("react-i18next", () => import("@/test-utils/i18n-mock").then((m) => m.reactI18nextMock()))

const h = vi.hoisted(() => ({
    initSystem: vi.fn(async (_request: { data: Record<string, unknown> }) => ({ success: true })),
    navigate: vi.fn(),
    bootstrapTokenRequired: false,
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
        data: { data: { bootstrap_token_required: h.bootstrapTokenRequired } },
        isLoading: false,
        isError: false,
        refetch: vi.fn(),
    }),
}))

import InitPage from "./init-page"

function fillAccountFields() {
    fireEvent.change(screen.getByPlaceholderText("Admin Username"), { target: { value: "owner" } })
    fireEvent.change(screen.getByPlaceholderText("Admin Password"), { target: { value: "secret1" } })
    fireEvent.change(screen.getByPlaceholderText("Confirm Password"), { target: { value: "secret1" } })
    fireEvent.click(screen.getByText("accept agreement"))
}

beforeEach(() => {
    h.initSystem.mockClear()
    h.navigate.mockClear()
    h.bootstrapTokenRequired = false
})

describe("InitPage", () => {
    it("renders a single-step form with no manager or host security controls", async () => {
        render(<InitPage />)
        expect(screen.queryByText("Skip")).not.toBeInTheDocument()
        expect(screen.queryByText("Next")).not.toBeInTheDocument()
        expect(screen.queryByRole("switch")).not.toBeInTheDocument()

        fillAccountFields()
        fireEvent.click(screen.getByRole("button", { name: "Finish" }))

        await waitFor(() => expect(h.initSystem).toHaveBeenCalledTimes(1))
        expect(h.initSystem).toHaveBeenCalledWith({
            data: {
                username: "owner",
                password: "secret1",
                telemetry_consent: true,
                bootstrap_token: undefined,
            },
        })
        expect("host" in h.initSystem.mock.calls[0][0].data).toBe(false)
        expect(h.navigate).toHaveBeenCalledWith("/")
    })

    it("requires bootstrap token when enabled and submits telemetry opt-out", async () => {
        h.bootstrapTokenRequired = true
        render(<InitPage />)
        fillAccountFields()

        const finishButton = screen.getByRole("button", { name: "Finish" })
        expect(finishButton).toBeDisabled()

        fireEvent.change(screen.getByLabelText("Deployment initialization token"), {
            target: { value: "deploy-secret" },
        })
        fireEvent.click(screen.getByRole("checkbox"))
        expect(finishButton).toBeEnabled()

        fireEvent.click(finishButton)
        await waitFor(() => expect(h.initSystem).toHaveBeenCalledTimes(1))
        expect(h.initSystem).toHaveBeenCalledWith({
            data: {
                username: "owner",
                password: "secret1",
                telemetry_consent: false,
                bootstrap_token: "deploy-secret",
            },
        })
    })
})
