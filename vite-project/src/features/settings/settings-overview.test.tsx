import { describe, it, expect, vi } from "vitest"
import { render } from "@testing-library/react"
import { MemoryRouter } from "react-router-dom"

// i18n: real en-US locale, so the rendered card titles match production copy.
vi.mock("react-i18next", () => import("@/test-utils/i18n-mock").then((m) => m.reactI18nextMock()))

// Mutable server info so each case can pick the startup mode under test.
const h = vi.hoisted(() => ({
    startupMode: "default" as string,
    backgroundStart: null as unknown,
}))

vi.mock("@/services/hooks/systemController/useQueryServerInfo", () => ({
    useQueryServerInfo: () => ({
        data: {
            data: {
                startup_mode: h.startupMode,
                background_start: h.backgroundStart,
            },
        },
    }),
}))

import { SettingsOverview } from "./settings-overview"

function renderFor(startupMode: string) {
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
        expect(aiPolicyLink(c)).toBeNull()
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

    it("hides approval model configuration on a service-daemon without model provider routes", () => {
        expect(approvalModelLink(renderFor("service-daemon"))).toBeNull()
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
