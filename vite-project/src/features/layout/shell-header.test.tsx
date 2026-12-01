import { act, render, screen } from "@testing-library/react"
import { useState } from "react"
import { describe, expect, it } from "vitest"

import { PageTitle, ShellHeaderProvider, ShellStatus, ShellStatusSlot } from "./shell-header"

function Shell({ children, showsPageTitle = true }: { children: React.ReactNode; showsPageTitle?: boolean }) {
    const [statusTarget, setStatusTarget] = useState<HTMLElement | null>(null)
    return (
        <ShellHeaderProvider showsPageTitle={showsPageTitle} statusTarget={statusTarget}>
            <header>
                <ShellStatusSlot divider slotRef={setStatusTarget} />
            </header>
            <main>{children}</main>
        </ShellHeaderProvider>
    )
}

describe("ShellStatus", () => {
    it("renders nothing without a shell", () => {
        const { container } = render(<ShellStatus><span>status</span></ShellStatus>)
        expect(container).toBeEmptyDOMElement()
    })

    it("renders nothing while the shell slot is not mounted yet", () => {
        const { container } = render(
            <ShellHeaderProvider showsPageTitle statusTarget={null}>
                <ShellStatus><span>status</span></ShellStatus>
            </ShellHeaderProvider>,
        )
        expect(container).toBeEmptyDOMElement()
    })

    it("portals into the slot, follows updates and leaves an empty slot on unmount", () => {
        let setLabel!: (label: string | null) => void
        function Page() {
            const [label, update] = useState<string | null>("controlling")
            setLabel = update
            return <section>{label && <ShellStatus><span>{label}</span></ShellStatus>}</section>
        }
        render(<Shell><Page /></Shell>)
        const slot = screen.getByTestId("shell-status-slot")

        expect(slot).toHaveTextContent("controlling")
        expect(screen.getByRole("main")).not.toHaveTextContent("controlling")

        act(() => setLabel("connected"))
        expect(slot).toHaveTextContent("connected")
        expect(slot.childElementCount).toBe(1)

        act(() => setLabel(null))
        expect(slot).toBeEmptyDOMElement()
        // The divider lives on the slot itself, which hides while empty.
        expect(slot).toHaveClass("empty:hidden", "border-r")
    })
})

describe("PageTitle", () => {
    it("is visible without a shell and when the shell does not name the page", () => {
        const { rerender } = render(<PageTitle className="text-2xl">Memories</PageTitle>)
        expect(screen.getByRole("heading", { level: 1, name: "Memories" })).toHaveClass("text-2xl")

        rerender(<Shell showsPageTitle={false}><PageTitle as="h2" className="text-2xl">Memories</PageTitle></Shell>)
        const heading = screen.getByRole("heading", { level: 2, name: "Memories" })
        expect(heading).toHaveClass("text-2xl")
        expect(heading).not.toHaveClass("sr-only")
    })

    it("stays in the document but is visually hidden when the shell names the page", () => {
        render(<Shell><PageTitle className="text-2xl">Memories</PageTitle></Shell>)
        const heading = screen.getByRole("heading", { level: 1, name: "Memories" })
        expect(heading).toHaveClass("sr-only")
        expect(heading).not.toHaveClass("text-2xl")
    })
})
