import { useState } from "react"
import { useLocation, useNavigate } from "react-router-dom"
import { useQueryClient } from "@tanstack/react-query"
import { useTranslation } from "react-i18next"
import {
    Dialog,
    DialogContent,
    DialogDescription,
    DialogFooter,
    DialogHeader,
    DialogTitle,
} from "@/components/ui/dialog"
import { Button } from "@/components/ui/button"
import { AsyncButton } from "@/components/async-button"
import { useToast } from "@/hooks/use-toast"
import { useGetCurrentUser } from "@/services/hooks/userController/useGetCurrentUser"
import { useQueryServerInfo } from "@/services/hooks/systemController/useQueryServerInfo"
import {
    getSetupWizardStatusQueryKey,
    useGetSetupWizardStatus,
} from "@/services/hooks/setupWizardController/useGetSetupWizardStatus"
import { useMarkSetupWizardVisited } from "@/services/hooks/setupWizardController/useMarkSetupWizardVisited"
import type { GetSetupWizardStatusQueryResponse } from "@/services/types"

/**
 * Prompts the local administrator once (persisted in `config.toml`, never
 * `localStorage`) when entering any authenticated non-wizard route before the
 * setup wizard has been opened or dismissed.
 */
export function SetupWizardPrompt() {
    const { t } = useTranslation()
    const { toast } = useToast()
    const location = useLocation()
    const navigate = useNavigate()
    const queryClient = useQueryClient()
    const [dismissed, setDismissed] = useState(false)

    const currentUserQuery = useGetCurrentUser()
    const serverInfoQuery = useQueryServerInfo()

    const user = currentUserQuery.data?.data
    const serverInfo = serverInfoQuery.data?.data
    const shouldQuery = Boolean(
        user
        && serverInfo
        && user.access !== "device_user"
        && serverInfo.startup_mode !== "session-worker"
        && location.pathname !== "/system/setup-wizard",
    )

    const statusQuery = useGetSetupWizardStatus({
        query: { enabled: shouldQuery },
    })
    const markVisited = useMarkSetupWizardVisited()

    const visited = statusQuery.data?.data?.visited
    const open = shouldQuery && !dismissed && visited === false

    const persistVisited = async () => {
        try {
            await markVisited.mutateAsync()
            const key = getSetupWizardStatusQueryKey()
            queryClient.setQueryData<GetSetupWizardStatusQueryResponse>(key, (old) =>
                old?.data ? { ...old, data: { ...old.data, visited: true } } : old,
            )
            void queryClient.invalidateQueries({ queryKey: key })
        } catch {
            // Keep UI responsive; a later entry can retry persisting the flag.
        }
    }

    const handleOpenWizard = async () => {
        if (markVisited.isPending) return
        await persistVisited()
        setDismissed(true)
        navigate("/system/setup-wizard")
    }

    const handleSkip = async () => {
        if (markVisited.isPending) return
        await persistVisited()
        setDismissed(true)
        toast({
            title: t("pages.setupWizard.promptSkippedTitle"),
            description: t("pages.setupWizard.promptSkippedDesc"),
        })
    }

    if (!open) return null

    return (
        <Dialog open={open} onOpenChange={(next) => { if (!next) void handleSkip() }}>
            <DialogContent>
                <DialogHeader>
                    <DialogTitle>{t("pages.setupWizard.promptTitle")}</DialogTitle>
                    <DialogDescription>{t("pages.setupWizard.promptDesc")}</DialogDescription>
                </DialogHeader>
                <DialogFooter className="gap-2">
                    <Button variant="outline" onClick={() => void handleSkip()}>
                        {t("pages.setupWizard.promptLater")}
                    </Button>
                    <AsyncButton
                        pending={markVisited.isPending}
                        pendingLabel={t("pages.setupWizard.opening")}
                        onClick={() => void handleOpenWizard()}
                    >
                        {t("pages.setupWizard.promptOpen")}
                    </AsyncButton>
                </DialogFooter>
            </DialogContent>
        </Dialog>
    )
}
