import { createContext, useContext, type ReactNode } from "react"
import { createPortal } from "react-dom"

import { cn } from "@/lib/utils"

/**
 * What the surrounding app shell offers the page it hosts. Pages read it to
 * decide whether their own title bar is redundant and where page status goes.
 * `null` (no provider) means the page is rendered without a shell, e.g. the
 * finite-grant session route, and keeps its own chrome.
 */
export type ShellHeader = {
    /** Top-bar node that page status portals into; null until the shell has mounted it. */
    statusTarget: HTMLElement | null
    /** True when the shell already names the page (breadcrumb). */
    showsPageTitle: boolean
}

const ShellHeaderContext = createContext<ShellHeader | null>(null)

export function useShellHeader(): ShellHeader | null {
    return useContext(ShellHeaderContext)
}

export function ShellHeaderProvider({
    children,
    showsPageTitle,
    statusTarget,
}: ShellHeader & { children: ReactNode }) {
    return (
        <ShellHeaderContext.Provider value={{ showsPageTitle, statusTarget }}>
            {children}
        </ShellHeaderContext.Provider>
    )
}

/**
 * The top-bar element status portals into. The shell keeps the node in state
 * (`slotRef` is a state setter) so pages re-render once it exists. It collapses
 * while empty, so the divider it draws towards the following controls
 * disappears with it.
 */
export function ShellStatusSlot({
    divider,
    slotRef,
}: {
    divider: boolean
    slotRef: (node: HTMLElement | null) => void
}) {
    return (
        <div
            ref={slotRef}
            data-testid="shell-status-slot"
            className={cn("flex min-w-0 items-center gap-3 empty:hidden sm:gap-4", divider && "border-r pr-3")}
        />
    )
}

/** Renders page status into the shell top bar; renders nothing without a ready slot. */
export function ShellStatus({ children }: { children: ReactNode }) {
    const shell = useShellHeader()
    if (!shell?.statusTarget) return null
    return createPortal(children, shell.statusTarget)
}

/**
 * A page-name heading. When the shell already shows the page name, it stays in
 * the document for assistive technology but is visually hidden.
 */
export function PageTitle({
    as: Heading = "h1",
    children,
    className,
}: {
    as?: "h1" | "h2"
    children: ReactNode
    className?: string
}) {
    const shell = useShellHeader()
    return <Heading className={shell?.showsPageTitle ? "sr-only" : className}>{children}</Heading>
}
