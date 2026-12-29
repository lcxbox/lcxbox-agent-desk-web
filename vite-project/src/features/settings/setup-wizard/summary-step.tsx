import { Link } from "react-router-dom"
import { useTranslation } from "react-i18next"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import type { SetupWizardStepId } from "@/features/settings/setup-wizard-logic"
import type { ServerInfo } from "@/services/types"
import { StatusBadge, type StepTone } from "./shared"

interface SummaryStepProps {
    steps: SetupWizardStepId[]
    serverInfo: ServerInfo
    startupMode: string | undefined
    canInstallService: boolean
    getStepStatus: (stepId: SetupWizardStepId) => { tone: StepTone; label: string }
    onJump: (stepId: SetupWizardStepId) => void
    onOpenServiceDialog: () => void
}

export function SummaryStep({
    steps,
    serverInfo,
    startupMode,
    canInstallService,
    getStepStatus,
    onJump,
    onOpenServiceDialog,
}: SummaryStepProps) {
    const { t } = useTranslation()

    return (
        <div className="space-y-4">
            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.setupWizard.step.summary")}</CardTitle>
                    <CardDescription>{t("pages.setupWizard.summary.description")}</CardDescription>
                </CardHeader>
                <CardContent className="space-y-3">
                    {steps
                        .filter((stepId) => stepId !== "summary")
                        .map((stepId) => {
                            const stepStatus = getStepStatus(stepId)
                            return (
                                <div
                                    key={stepId}
                                    className="flex items-center justify-between gap-4 rounded-lg border p-3"
                                >
                                    <div className="flex items-center gap-3">
                                        <span className="text-sm font-medium">
                                            {t(`pages.setupWizard.step.${stepId}`)}
                                        </span>
                                        <StatusBadge tone={stepStatus.tone} label={stepStatus.label} />
                                    </div>
                                    <Button
                                        type="button"
                                        variant="outline"
                                        size="sm"
                                        onClick={() => onJump(stepId)}
                                    >
                                        {t("pages.setupWizard.summary.jump")}
                                    </Button>
                                </div>
                            )
                        })}
                </CardContent>
            </Card>

            {canInstallService && (
                <Card className="border-amber-500/50 bg-amber-500/10 dark:border-amber-500/30">
                    <CardHeader>
                        <CardTitle>
                            {t(
                                serverInfo.platform === "linux"
                                    ? "pages.system.settings.serviceManagement.linuxTitle"
                                    : "pages.system.settings.serviceManagement.title",
                            )}
                        </CardTitle>
                        <CardDescription>
                            {t(
                                serverInfo.platform === "linux"
                                    ? "pages.setupWizard.summary.linuxServiceNotice"
                                    : "pages.setupWizard.summary.windowsServiceNotice",
                            )}
                        </CardDescription>
                    </CardHeader>
                    <CardContent className="flex flex-wrap items-center justify-between gap-4">
                        <p className="text-sm text-muted-foreground">
                            {serverInfo.service_installed
                                ? t(
                                      serverInfo.service_running
                                          ? "pages.system.settings.serviceManagement.installed"
                                          : "pages.system.settings.serviceManagement.stopped",
                                  )
                                : t("pages.system.settings.serviceManagement.notInstalled")}
                        </p>
                        {!serverInfo.service_installed && (
                            serverInfo.platform === "windows" && !serverInfo.is_admin ? (
                                <Badge variant="destructive">
                                    {t("pages.layout.serviceBanner.needsAdmin")}
                                </Badge>
                            ) : (
                                <Button type="button" onClick={onOpenServiceDialog}>
                                    {t("pages.layout.serviceBanner.installButton")}
                                </Button>
                            )
                        )}
                    </CardContent>
                </Card>
            )}

            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.setupWizard.summary.nextActions")}</CardTitle>
                </CardHeader>
                <CardContent className="flex flex-wrap gap-2">
                    {startupMode !== "desk-server" && (
                        <>
                            <Button asChild>
                                <Link to="/desk/list">{t("menu.desk")}</Link>
                            </Button>
                            <Button asChild variant="outline">
                                <Link to="/ai-agent">{t("pages.aiAgent.title")}</Link>
                            </Button>
                        </>
                    )}
                    {serverInfo.platform === "windows" && startupMode !== "signaling" && (
                        <Button asChild variant="outline">
                            <Link to="/system/virtual-display">
                                {t("menu.settings.virtualDisplay")}
                            </Link>
                        </Button>
                    )}
                </CardContent>
            </Card>
        </div>
    )
}
