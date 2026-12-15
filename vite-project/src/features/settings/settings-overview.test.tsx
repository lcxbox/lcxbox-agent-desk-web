import { describe, it, expect, vi } from "vitest"
import { render } from "@testing-library/react"
import { SettingsLayout } from "./settings-layout"
import { MemoryRouter, Routes, Route } from "react-router-dom"

// i18n: real en-US locale, so the rendered card titles match production copy.
vi.mock("react-i18next", () => import("@/test-utils/i18n-mock").then((m) => m.reactI18nextMock()))

// Mutable server info so each case can pick the startup mode under test.
const h = vi.hoisted(() => ({
    startupMode: "default" as string,
    platform: "linux",
}))

vi.mock("@/services/hooks/systemController/useQueryServerInfo", () => ({
    useQueryServerInfo: () => ({
        data: {
            data: {
                startup_mode: h.startupMode,
                platform: h.platform,
            },
        },
    }),
}))

import { SettingsOverview } from "./settings-overview"

function renderFor(startupMode: string, platform = "linux") {
    h.platform = platform
    h.startupMode = startupMode
    const { container } = render(
        <MemoryRouter>
            <SettingsOverview />
        </MemoryRouter>,
    )
    return container
}

const aiModelLink = (c: HTMLElement) => c.querySelector('a[href="/system/ai-model"]')
const approvalModelLink = (c: HTMLElement) => c.querySelector('a[href="/system/approval-model"]')
const aiPolicyLink = (c: HTMLElement) => c.querySelector('a[href="/system/ai-policy"]')

describe("SettingsOverview AI settings placement", () => {
    // The AI model config lives under the Signal category (the central brain
    // dials the model), so it renders when the signal section does and is hidden
    // on a desk-server-only edge.
    it("shows the AI model card in signaling mode (Signal category)", () => {
        const c = renderFor("signaling")
        expect(c.querySelector('a[href="/system/model-metrics-settings"]')).not.toBeNull()
        expect(aiModelLink(c)).not.toBeNull()
        expect(approvalModelLink(c)).not.toBeNull()
        expect(aiPolicyLink(c)).not.toBeNull()
    })

    it("shows the AI model card in default mode", () => {
        const c = renderFor("default")
        expect(c.querySelector('a[href="/system/model-metrics-settings"]')).not.toBeNull()
        expect(aiModelLink(c)).not.toBeNull()
        expect(approvalModelLink(c)).not.toBeNull()
        expect(aiPolicyLink(c)).not.toBeNull()
    })

    it("shows only the local AI policy card on a desk-server edge", () => {
        const c = renderFor("desk-server")
        expect(c.querySelector('a[href="/system/model-metrics-settings"]')).toBeNull()
        expect(aiModelLink(c)).toBeNull()
        expect(approvalModelLink(c)).toBeNull()
        expect(aiPolicyLink(c)).not.toBeNull()
    })

    it("shows approval model configuration on a service-daemon", () => {
        expect(approvalModelLink(renderFor("service-daemon"))).not.toBeNull()
    })

    it.each(["default", "desk-server", "signaling", "service-daemon"])("limits system entries on %s", mode => {
        const c = renderFor(mode)
        expect(c.querySelector('a[href="/system/flags"]')).not.toBeNull()
        expect(c.querySelector('a[href="/system/virtual-display"]')).toBeNull()
        expect(!!c.querySelector('a[href="/system/turn"]')).toBe(["default", "signaling"].includes(mode))
        expect(!!c.querySelector('a[href="/system/signal-token"]')).toBe(mode !== "desk-server")
        expect(!!renderFor(mode, "windows").querySelector('a[href="/system/virtual-display"]')).toBe(mode !== "signaling")
    })

    it.each([
        ["signaling", "desk-connection", false],
        ["signaling", "security", false],
        ["desk-server", "signal-token", false],
        ["service-daemon", "turn", false],
        ["service-daemon", "turn-client", true],
        ["service-daemon", "virtual-display", false],
        ["service-daemon", "approval-model", true],
        ["desk-server", "ai-policy", true],
    ] as const)("checks direct access from %s to %s", (mode, page, allowed) => {
        h.startupMode = mode
        h.platform = "linux"
        const { container } = render(<MemoryRouter initialEntries={["/system/" + page + "/"]}>
            <Routes>
                <Route path="/system" element={<SettingsLayout />}>
                    <Route index element={<div>overview</div>} />
                    <Route path={page} element={<div>editor</div>} />
                </Route>
            </Routes>
        </MemoryRouter>)
        expect(container.textContent).toBe(allowed ? "editor" : "overview")
    })

    it("uses icons and concise descriptions on the newer overview cards", () => {
        const c = renderFor("default")
        const cards = [
            ["approval-model", "Configure and test the independent model for AI automatic approval."],
            ["web-search", "Choose the web search service for the AI Agent."],
            ["schedule-budget", "Set runtime budget limits for independent automatic tasks."],
            ["goal-budget", "Set runtime budget limits for long-running goals."],
            ["context-management", "Choose summary and trimming settings for long conversations."],
            ["redaction-rules", "Add custom credential formats replaced before content is sent to the model."],
            ["ai-agent-data", "Configure AI memory quotas, inactive eviction TTL, history retention, and retrieval limits."],
            ["model-metrics-settings", "Choose whether to collect model call statistics, how long to keep records and storage limits."],
        ]
        for (const [path, description] of cards) {
            const card = c.querySelector(`a[href="/system/${path}"]`)
            expect(card?.querySelector("svg.text-primary")).not.toBeNull()
            const summary = card?.querySelector(".text-muted-foreground")
            expect(summary?.textContent).toBe(description)
            expect(summary?.classList.contains("line-clamp-2")).toBe(true)
        }
    })
})
