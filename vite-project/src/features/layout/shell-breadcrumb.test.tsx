import { act, fireEvent, render, renderHook, screen, within } from "@testing-library/react"
import { createInstance, type i18n as I18n } from "i18next"
import { I18nextProvider } from "react-i18next"
import { createMemoryRouter, matchRoutes, Outlet, RouterProvider, type RouteObject } from "react-router-dom"
import { beforeEach, describe, expect, it, vi } from "vitest"

import en from "@/locales/en-US"
import zh from "@/locales/zh-CN"

type User = { access: string; target_connection_id?: string | null }
const queries = vi.hoisted(() => ({
    user: undefined as User | undefined,
    startupMode: undefined as string | undefined,
}))
vi.mock("@/services/hooks/userController/useGetCurrentUser", () => ({
    useGetCurrentUser: () => ({ data: queries.user ? { data: queries.user } : undefined }),
}))
vi.mock("@/services/hooks/systemController/useQueryServerInfo", () => ({
    useQueryServerInfo: () => ({
        data: queries.startupMode ? { data: { startup_mode: queries.startupMode } } : undefined,
    }),
}))

import { router } from "@/app/router"
import { resolveCrumbs, type Crumb } from "./route-crumbs"
import { ShellBreadcrumb } from "./shell-breadcrumb"
import { useNavItems } from "./use-nav-items"

type RouteNode = { path?: string; index?: boolean; handle?: unknown; children?: RouteNode[] }

const layoutRoute = (router.routes as RouteNode[]).find((route) => route.path === "/")!
const zhKeys = zh as Record<string, string>
const enKeys = en as Record<string, string>

function crumbKeys(path: string): string[] {
    const matches = matchRoutes(router.routes as RouteObject[], path) ?? []
    return resolveCrumbs(matches.map((match) => ({ handle: match.route.handle }))).map((crumb) => crumb.titleKey)
}

/** The real route tree with every page replaced by an outlet, so only route metadata matters. */
function stubRoutes(routes: RouteNode[]): RouteObject[] {
    return routes.map((route) =>
        route.index
            ? { index: true, handle: route.handle, element: null }
            : {
                  path: route.path,
                  handle: route.handle,
                  element: <Outlet />,
                  children: route.children ? stubRoutes(route.children) : undefined,
              },
    )
}

async function renderAt(path: string, lng = "zh-CN") {
    const i18n = createInstance()
    await i18n.init({
        lng,
        resources: { "zh-CN": { translation: zh }, "en-US": { translation: en } },
    })
    const memoryRouter = createMemoryRouter(
        [{ path: "/", element: <><ShellBreadcrumb /><Outlet /></>, children: stubRoutes(layoutRoute.children!) }],
        { initialEntries: [path] },
    )
    render(
        <I18nextProvider i18n={i18n}>
            <RouterProvider router={memoryRouter} />
        </I18nextProvider>,
    )
    return { i18n, memoryRouter }
}

function shellNav(i18n: I18n) {
    return screen.getByRole("navigation", { name: i18n.t("menu.breadcrumb") })
}

function crumbItems(i18n: I18n) {
    return within(shellNav(i18n)).queryAllByRole("listitem")
}

function labels(i18n: I18n) {
    return crumbItems(i18n).map((item) => item.textContent)
}

function parentHref(i18n: I18n, label: string) {
    return within(shellNav(i18n)).queryByText(label)?.closest("a[href]")?.getAttribute("href") ?? null
}

beforeEach(() => {
    queries.user = { access: "user" }
    queries.startupMode = "default"
})

describe("route crumb metadata", () => {
    it.each([
        ["/desk/list", ["menu.desk"]],
        ["/desk/device/x", ["menu.desk", "pages.deskDashboard.crumb"]],
        ["/desk/device/x/control", ["menu.desk", "menu.desktop"]],
        ["/desk/device/x/files", ["menu.desk", "menu.file-list"]],
        ["/desk/device/x/terminal", ["menu.desk", "menu.terminal"]],
        ["/desk/device/x/agent", ["menu.desk", "pages.aiAgent.title"]],
        ["/desk/device/x/browser-setup", ["menu.desk", "pages.aiAgent.browserSetup.crumb"]],
        ["/ai-agent", ["pages.aiAgent.title"]],
        ["/ai-agent/conversation", ["pages.aiAgent.title", "pages.aiAgent.conversations.personal"]],
        ["/ai-agent/conversations", ["pages.aiAgent.title", "pages.aiAgent.overview.conversationsTitle"]],
        ["/ai-agent/workbench", ["pages.aiAgent.title", "pages.aiAgent.workbench.title"]],
        ["/ai-agent/attention", ["pages.aiAgent.title", "pages.aiAgentAttention.title"]],
        ["/ai-agent/processing", ["pages.aiAgent.title", "pages.aiAgent.processing.title"]],
        ["/ai-agent/history", ["pages.aiAgent.title", "pages.aiAgent.historySearch.title"]],
        ["/ai-agent/memories", ["pages.aiAgent.title", "pages.aiAgent.memory.title"]],
        ["/ai-agent/personalization", ["pages.aiAgent.title", "pages.aiAgent.personalization.title"]],
        ["/ai-agent/skills", ["pages.aiAgent.title", "pages.agentSkills.personal.title"]],
        ["/schedules", ["pages.aiAgent.title", "schedules.title"]],
        ["/support", ["menu.support"]],
        ["/usage", ["menu.usage"]],
        ["/usage/turn", ["menu.usage", "menu.usage.turn"]],
        ["/usage/retention", ["menu.usage", "menu.usage.retention"]],
        ["/model-metrics", ["menu.usage", "modelMetrics.title"]],
        ["/system", ["menu.settings"]],
        ["/user/settings", ["pages.user.settings.title"]],
        ["/app", []],
    ])("%s resolves to %j", (path, keys) => {
        expect(crumbKeys(path)).toEqual(keys)
    })

    // Same keys as the matching cards on the settings overview.
    it.each([
        ["settings", "menu.settings.system"],
        ["log", "menu.settings.log"],
        ["turn", "menu.settings.turn"],
        ["turn-client", "menu.settings.turnClient"],
        ["signal-token", "menu.settings.signalToken"],
        ["device-codes", "menu.settings.deviceCode"],
        ["desk-connection", "menu.settings.deskConnection"],
        ["security", "menu.settings.security"],
        ["ai-policy", "menu.settings.aiPolicy"],
        ["virtual-display", "menu.settings.virtualDisplay"],
        ["ai-model", "menu.settings.aiModel"],
        ["approval-model", "pages.approvalModel.title"],
        ["model-metrics-settings", "modelMetrics.settingsTitle"],
        ["web-search", "pages.webSearch.title"],
        ["issue-connections", "pages.issueConnections.title"],
        ["agent-skills", "pages.agentSkills.platform.title"],
        ["schedule-budget", "schedules.policy.title"],
        ["subagent-policy", "pages.aiAgent.subagentPolicyTitle"],
        ["automation-policy", "pages.aiAgent.automationPolicyTitle"],
        ["web-research-policy", "pages.aiAgent.webResearchPolicyTitle"],
        ["goal-budget", "pages.aiAgent.goalBudgetPolicyTitle"],
        ["terminal-completion", "pages.terminalCompletion.title"],
        ["context-management", "pages.contextManagement.title"],
        ["redaction-rules", "pages.redactionRules.title"],
    ])("/system/%s ends on %s", (path, key) => {
        expect(crumbKeys(`/system/${path}`)).toEqual(["menu.settings", key])
    })

    it("names every page hosted by the shell, ending on the page itself", () => {
        const leaves: Array<{ path: string; own: Crumb[]; parent: Crumb[] }> = []
        const walk = (routes: RouteNode[], prefix: string, parent: Crumb[]) => {
            for (const route of routes) {
                const own = (route.handle as { crumbs?: Crumb[] } | undefined)?.crumbs ?? []
                const path = route.index ? prefix : `${prefix}/${route.path}`.replace(/\/+/g, "/")
                if (route.children) walk(route.children, path, own)
                else leaves.push({ path: path.replace(":deviceId", "x") || "/", own, parent })
            }
        }
        walk(layoutRoute.children!, "", [])
        // The root index only redirects; `/app` is the scaffold demo page.
        const named = leaves.filter((leaf) => leaf.path !== "/" && leaf.path !== "/app")

        expect(named.length).toBeGreaterThan(40)
        for (const leaf of named) {
            const keys = crumbKeys(leaf.path)
            expect(keys.length, leaf.path).toBeGreaterThan(0)
            // Only the settings and usage overviews end on their parent's crumb.
            const expected = leaf.own.length > 0 ? leaf.own : ["/system", "/usage"].includes(leaf.path) ? leaf.parent : []
            expect(expected.length, leaf.path).toBeGreaterThan(0)
            expect(keys.at(-1), leaf.path).toBe(expected.at(-1)!.titleKey)
        }
    })

    it("uses keys that exist in both locales", () => {
        const keys = new Set<string>()
        const walk = (routes: RouteNode[]) => {
            for (const route of routes) {
                for (const crumb of (route.handle as { crumbs?: Crumb[] } | undefined)?.crumbs ?? []) keys.add(crumb.titleKey)
                walk(route.children ?? [])
            }
        }
        walk(router.routes as RouteNode[])
        keys.add("menu.breadcrumb")

        expect(keys.size).toBeGreaterThan(40)
        for (const key of keys) {
            expect(zhKeys[key], `zh-CN ${key}`).toBeTruthy()
            expect(enKeys[key], `en-US ${key}`).toBeTruthy()
        }
    })
})

describe("ShellBreadcrumb", () => {
    it("links parents to their overview and marks only the current page", async () => {
        const { i18n } = await renderAt("/desk/device/x/control")

        expect(labels(i18n)).toEqual(["桌面", "远程桌面"])
        expect(parentHref(i18n, "桌面")).toBe("/desk/list")
        const current = within(shellNav(i18n)).getAllByText((_, element) => element?.getAttribute("aria-current") === "page")
        expect(current).toHaveLength(1)
        expect(current[0]).toHaveTextContent("远程桌面")
        expect(current[0].closest("a[href]")).toBeNull()
    })

    it.each([
        ["/ai-agent/memories", [zhKeys["pages.aiAgent.title"], zhKeys["pages.aiAgent.memory.title"]], "/ai-agent"],
        ["/schedules", [zhKeys["pages.aiAgent.title"], zhKeys["schedules.title"]], "/ai-agent"],
        ["/model-metrics", ["用量统计", zhKeys["modelMetrics.title"]], "/usage"],
        ["/system/turn", ["设置", "TURN 设置"], "/system"],
        ["/usage/retention", ["用量统计", "数据保留"], "/usage"],
    ])("%s shows its parent chain", async (path, expected, href) => {
        const { i18n } = await renderAt(path)
        expect(labels(i18n)).toEqual(expected)
        expect(parentHref(i18n, expected[0])).toBe(href)
        expect(within(shellNav(i18n)).getAllByText((_, element) => element?.getAttribute("aria-current") === "page")).toHaveLength(1)
    })

    it.each(["/system", "/usage"])("shows the %s overview once, as the current page", async (path) => {
        const { i18n } = await renderAt(path)
        expect(crumbItems(i18n)).toHaveLength(1)
        expect(shellNav(i18n).querySelector("a[href]")).toBeNull()
    })

    it("stays empty on the scaffold demo page", async () => {
        const { i18n } = await renderAt("/app")
        expect(crumbItems(i18n)).toHaveLength(0)
    })

    it("returns to the overview from a parent crumb", async () => {
        const { i18n, memoryRouter } = await renderAt("/system/turn")
        fireEvent.click(within(shellNav(i18n)).getByText("设置"))
        expect(memoryRouter.state.location.pathname).toBe("/system")
        expect(labels(i18n)).toEqual(["设置"])
    })

    it("follows language changes for every segment", async () => {
        const { i18n } = await renderAt("/system/turn")
        await act(() => i18n.changeLanguage("en-US"))
        expect(labels(i18n)).toEqual([enKeys["menu.settings"], enKeys["menu.settings.turn"]])
        expect(shellNav(i18n)).toHaveAccessibleName(enKeys["menu.breadcrumb"])
    })

    it("does not link parents the sidebar withholds from a device code user", async () => {
        queries.user = { access: "device_user", target_connection_id: "c1" }
        const { i18n } = await renderAt("/desk/device/x/control")
        expect(labels(i18n)).toEqual(["桌面", "远程桌面"])
        expect(parentHref(i18n, "桌面")).toBeNull()
    })

    it("does not link the desk, AI or usage overviews on a desk server", async () => {
        queries.startupMode = "desk-server"
        const desk = await renderAt("/ai-agent/memories")
        expect(parentHref(desk.i18n, zhKeys["pages.aiAgent.title"])).toBeNull()
        await act(() => desk.memoryRouter.navigate("/usage/retention"))
        expect(parentHref(desk.i18n, "用量统计")).toBeNull()
        await act(() => desk.memoryRouter.navigate("/system/turn"))
        expect(parentHref(desk.i18n, "设置")).toBe("/system")
    })

    it("links nothing until the server mode is known, then matches the sidebar", async () => {
        queries.startupMode = undefined
        const pending = renderHook(() => useNavItems())
        expect(pending.result.current.navItems).toEqual([])

        const { i18n, memoryRouter } = await renderAt("/system/turn")
        expect(shellNav(i18n).querySelector("a[href]")).toBeNull()

        queries.startupMode = "desk-server"
        pending.rerender()
        const urls = pending.result.current.navItems.map((item) => item.url)
        expect(urls).toContain("/system")
        expect(urls).not.toContain("/usage")

        await act(() => memoryRouter.navigate("/system/turn?ready"))
        expect(parentHref(i18n, "设置")).toBe("/system")
        await act(() => memoryRouter.navigate("/usage/retention"))
        expect(parentHref(i18n, "用量统计")).toBeNull()
    })
})
