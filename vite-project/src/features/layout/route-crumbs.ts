/**
 * Top-bar breadcrumb metadata carried on route `handle`s.
 *
 * Most console routes are flat siblings (`/ai-agent/memories` does not match
 * through `/ai-agent`, device pages do not match through `/desk/list`), so a
 * route declares its logical parents explicitly instead of the breadcrumb
 * deriving them from the match chain. Truly nested routes (`/system`, `/usage`)
 * contribute their own segment from the parent route; their index routes add
 * nothing and so end on the parent's crumb.
 */
export type Crumb = {
    /** i18n key of the segment label. */
    titleKey: string
    /** Destination of the segment when it is shown as a parent. */
    to?: string
}

export type CrumbHandle = { crumbs: Crumb[] }

export const DESK_CRUMB: Crumb = { titleKey: "menu.desk", to: "/desk/list" }
export const AI_AGENT_CRUMB: Crumb = { titleKey: "pages.aiAgent.title", to: "/ai-agent" }
export const SETTINGS_CRUMB: Crumb = { titleKey: "menu.settings", to: "/system/settings" }
export const USAGE_CRUMB: Crumb = { titleKey: "menu.usage", to: "/usage" }

export function crumbs(...items: Crumb[]): CrumbHandle {
    return { crumbs: items }
}

function crumbsOf(handle: unknown): Crumb[] {
    if (typeof handle !== "object" || handle === null || !("crumbs" in handle)) return []
    return (handle as CrumbHandle).crumbs
}

/** Concatenates the crumbs of every matched route, outermost first. */
export function resolveCrumbs(matches: readonly { handle: unknown }[]): Crumb[] {
    return matches.flatMap((match) => crumbsOf(match.handle))
}
