import { useState } from "react"
import { Separator } from "@/components/ui/separator"
import {
    SidebarInset,
    SidebarProvider,
    SidebarTrigger,
} from "@/components/ui/sidebar"
import { AppSidebar } from "./app-sidebar"
import { ModeToggle } from "@/components/mode-toggle"
import { LanguageToggle } from "@/components/language-toggle"
import { Outlet } from "react-router-dom"
import RequireAuth from "@/features/auth/require-auth"
import { ShellBreadcrumb } from "./shell-breadcrumb"
import { ShellHeaderProvider, ShellStatusSlot } from "./shell-header"
import { SetupWizardPrompt } from "./setup-wizard-prompt"

function Layout() {
    const [statusTarget, setStatusTarget] = useState<HTMLElement | null>(null)
    return (
        <ShellHeaderProvider showsPageTitle statusTarget={statusTarget}>
            <SidebarProvider>
                <AppSidebar />
                <SidebarInset className="min-w-0">
                    <header className="flex h-16 shrink-0 items-center justify-between gap-2 transition-[width,height] ease-linear group-has-[[data-collapsible=icon]]/sidebar-wrapper:h-12 border-b px-4">
                        <div className="flex min-w-0 items-center gap-2">
                            <SidebarTrigger className="-ml-1" />
                            <Separator orientation="vertical" className="mr-2 h-4" />
                            <ShellBreadcrumb />
                        </div>
                        <div className="flex shrink-0 items-center gap-2">
                            <ShellStatusSlot divider slotRef={setStatusTarget} />
                            <LanguageToggle />
                            <ModeToggle />
                        </div>
                    </header>
                    <div className="flex flex-1 flex-col overflow-hidden relative p-4 pt-0">
                        <div className="flex-1 relative rounded-xl bg-muted/50 overflow-hidden">
                            <Outlet />
                        </div>
                    </div>
                </SidebarInset>
                <SetupWizardPrompt />
            </SidebarProvider>
        </ShellHeaderProvider>
    )
}

export function AuthenticatedLayout() {
    return (
        <RequireAuth>
            <Layout />
        </RequireAuth>
    )
}
