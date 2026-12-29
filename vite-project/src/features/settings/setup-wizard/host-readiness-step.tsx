import { useState } from "react"
import { useTranslation } from "react-i18next"
import { CheckCircle2, Loader2, RefreshCw } from "lucide-react"

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { useToast } from "@/hooks/use-toast"
import { errorCodeOf } from "@/lib/desk-error-i18n"
import {
    shouldShowWaylandLocalOnlyHint,
    waylandPortalReasonKey,
} from "@/features/desk/host-readiness-banners"
import { useAuthorizeWayland } from "@/services/hooks/hostReadinessController/useAuthorizeWayland"
import { useCancelWayland } from "@/services/hooks/hostReadinessController/useCancelWayland"
import { useRequestMacosPermissions } from "@/services/hooks/hostReadinessController/useRequestMacosPermissions"
import type { ServerInfo } from "@/services/types"
import { StatusBadge } from "./shared"

function newOperationId(): string {
    return (
        globalThis.crypto?.randomUUID?.()
        ?? `portal-${Date.now()}-${Math.random().toString(16).slice(2)}`
    )
}

interface HostReadinessStepProps {
    serverInfo: ServerInfo
    localPermissionOrigin: boolean
    onRefresh: () => Promise<unknown>
}

export function HostReadinessStep({
    serverInfo,
    localPermissionOrigin,
    onRefresh,
}: HostReadinessStepProps) {
    const { t } = useTranslation()
    const { toast } = useToast()
    const authorizeWayland = useAuthorizeWayland()
    const cancelWayland = useCancelWayland()
    const requestMacosPermissions = useRequestMacosPermissions()
    const [readinessPending, setReadinessPending] = useState<string | null>(null)
    const [refreshing, setRefreshing] = useState(false)

    const portal = serverInfo.wayland_portal
    const portalPending = portal?.phase === "preparing" || portal?.phase === "restoring"
    const showWaylandLocalHint = portal
        ? shouldShowWaylandLocalOnlyHint(
              localPermissionOrigin,
              portal.phase,
              portal.input_ready,
              portal.requires_local_action,
          )
        : false

    const macosPermissions = serverInfo.macos_permissions
    const macosMissing = Boolean(
        macosPermissions
        && (
            !macosPermissions.screen_recording
            || !macosPermissions.accessibility
            || !macosPermissions.input_monitoring
        ),
    )

    const runReadinessAction = async (key: string, action: () => Promise<unknown>) => {
        if (readinessPending) return
        setReadinessPending(key)
        try {
            await action()
            await onRefresh()
        } catch (error) {
            const code = errorCodeOf(error)
            toast({
                variant: "destructive",
                title: t("pages.hostReadiness.actionFailed"),
                description: t(
                    key.startsWith("wayland")
                        ? waylandPortalReasonKey(code)
                        : "pages.hostReadiness.retryLater",
                ),
            })
        } finally {
            setReadinessPending(null)
        }
    }

    const handleRefresh = async () => {
        if (refreshing) return
        setRefreshing(true)
        try {
            await onRefresh()
        } finally {
            setRefreshing(false)
        }
    }

    return (
        <Card>
            <CardHeader>
                <div className="flex flex-wrap items-center justify-between gap-2">
                    <div>
                        <CardTitle>{t("pages.setupWizard.step.host-readiness")}</CardTitle>
                        <CardDescription>
                            {t("pages.setupWizard.hostReadiness.description")}
                        </CardDescription>
                    </div>
                    <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        disabled={refreshing}
                        onClick={() => void handleRefresh()}
                    >
                        <RefreshCw className={`mr-1 h-3.5 w-3.5 ${refreshing ? "animate-spin" : ""}`} />
                        {t("pages.setupWizard.hostReadiness.refresh")}
                    </Button>
                </div>
            </CardHeader>
            <CardContent className="space-y-4">
                {macosPermissions ? (
                    <div className="space-y-4">
                        {!localPermissionOrigin && macosMissing && (
                            <Alert>
                                <AlertTitle>{t("pages.setupWizard.hostReadiness.localOnlyTitle")}</AlertTitle>
                                <AlertDescription>{t("pages.hostReadiness.localOnly")}</AlertDescription>
                            </Alert>
                        )}
                        <div className="space-y-2 rounded-lg border p-4">
                            {(
                                [
                                    ["screenRecording", macosPermissions.screen_recording],
                                    ["accessibility", macosPermissions.accessibility],
                                    ["inputMonitoring", macosPermissions.input_monitoring],
                                ] as const
                            ).map(([key, granted]) => (
                                <div key={key} className="flex items-center justify-between">
                                    <span className="text-sm font-medium">
                                        {t(`pages.system.settings.macos.permissions.${key}`)}
                                    </span>
                                    <Badge variant={granted ? "default" : "destructive"}>
                                        {t(
                                            granted
                                                ? "pages.system.settings.macos.permissions.granted"
                                                : "pages.system.settings.macos.permissions.notGranted",
                                        )}
                                    </Badge>
                                </div>
                            ))}
                        </div>
                        {serverInfo.background_start && (
                            <div className="flex items-center justify-between rounded-lg border p-4">
                                <span className="text-sm font-medium">
                                    {t("pages.system.settings.macos.backgroundStart.label")}
                                </span>
                                <Badge
                                    variant={
                                        serverInfo.background_start.loaded
                                            ? "default"
                                            : serverInfo.background_start.configured
                                              ? "outline"
                                              : "secondary"
                                    }
                                >
                                    {t(
                                        !serverInfo.background_start.configured
                                            ? "pages.system.settings.macos.backgroundStart.disabled"
                                            : serverInfo.background_start.loaded
                                              ? "pages.system.settings.macos.backgroundStart.running"
                                              : "pages.system.settings.macos.backgroundStart.configuredPending",
                                    )}
                                </Badge>
                            </div>
                        )}
                        {localPermissionOrigin && macosMissing && (
                            <Button
                                type="button"
                                disabled={readinessPending !== null}
                                onClick={() =>
                                    void runReadinessAction("macos", () =>
                                        requestMacosPermissions.mutateAsync(),
                                    )
                                }
                            >
                                {readinessPending === "macos" && (
                                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                                )}
                                {t("pages.system.settings.macos.permissions.request")}
                            </Button>
                        )}
                    </div>
                ) : portal ? (
                    <div className="space-y-4">
                        {showWaylandLocalHint && (
                            <Alert>
                                <AlertTitle>{t("pages.setupWizard.hostReadiness.localOnlyTitle")}</AlertTitle>
                                <AlertDescription>{t("pages.hostReadiness.localOnly")}</AlertDescription>
                            </Alert>
                        )}
                        <div className="space-y-2 rounded-lg border p-4">
                            <div className="flex items-center justify-between">
                                <span className="text-sm font-medium">
                                    {t(
                                        portal.phase === "ready"
                                            ? "pages.hostReadiness.wayland.readyTitle"
                                            : "pages.hostReadiness.wayland.title",
                                    )}
                                </span>
                                <StatusBadge
                                    tone={portal.phase === "ready" ? "ready" : "pending"}
                                    label={portal.phase}
                                />
                            </div>
                            <p className="text-sm text-muted-foreground">
                                {portalPending
                                    ? t("pages.hostReadiness.wayland.pending")
                                    : portal.phase === "ready"
                                      ? t("pages.hostReadiness.wayland.readyDescription", {
                                            persistence: portal.persistent_restore
                                                ? t("pages.hostReadiness.wayland.persistent")
                                                : t("pages.hostReadiness.wayland.sessionOnly"),
                                        })
                                      : portal.reason_code != null
                                        ? t(waylandPortalReasonKey(portal.reason_code))
                                        : t("pages.hostReadiness.wayland.description")}
                            </p>
                            {localPermissionOrigin && (
                                <div className="flex flex-wrap gap-2 pt-2">
                                    {portalPending && portal.operation_id ? (
                                        <Button
                                            type="button"
                                            size="sm"
                                            variant="outline"
                                            disabled={readinessPending !== null}
                                            onClick={() =>
                                                void runReadinessAction("wayland-cancel", () =>
                                                    cancelWayland.mutateAsync({
                                                        data: {
                                                            operation_id: portal.operation_id!,
                                                            generation: portal.generation,
                                                        },
                                                    }),
                                                )
                                            }
                                        >
                                            {t("common.cancel")}
                                        </Button>
                                    ) : portal.phase !== "unsupported" ? (
                                        <>
                                            {portal.phase === "ready" && !portal.input_ready && (
                                                <Button
                                                    type="button"
                                                    size="sm"
                                                    disabled={readinessPending !== null}
                                                    onClick={() =>
                                                        void runReadinessAction(
                                                            "wayland-screen_and_input",
                                                            () =>
                                                                authorizeWayland.mutateAsync({
                                                                    data: {
                                                                        operation_id: newOperationId(),
                                                                        target: "screen_and_input",
                                                                    },
                                                                }),
                                                        )
                                                    }
                                                >
                                                    {t("pages.hostReadiness.wayland.enableInput")}
                                                </Button>
                                            )}
                                            <Button
                                                type="button"
                                                size="sm"
                                                variant={portal.phase === "ready" ? "outline" : "default"}
                                                disabled={readinessPending !== null}
                                                onClick={() => {
                                                    const target =
                                                        portal.phase === "ready"
                                                            ? portal.input_ready
                                                                ? "screen_and_input"
                                                                : "screen_only"
                                                            : portal.recommended_target
                                                    void runReadinessAction(`wayland-${target}`, () =>
                                                        authorizeWayland.mutateAsync({
                                                            data: {
                                                                operation_id: newOperationId(),
                                                                target,
                                                            },
                                                        }),
                                                    )
                                                }}
                                            >
                                                {t(
                                                    portal.phase === "ready"
                                                        ? "pages.hostReadiness.wayland.reauthorize"
                                                        : "pages.hostReadiness.wayland.action",
                                                )}
                                            </Button>
                                        </>
                                    ) : null}
                                </div>
                            )}
                        </div>
                    </div>
                ) : (
                    <Alert>
                        <CheckCircle2 className="h-4 w-4" />
                        <AlertTitle>{t("pages.setupWizard.hostReadiness.noPromptTitle")}</AlertTitle>
                        <AlertDescription>
                            {t("pages.setupWizard.hostReadiness.noPromptDesc")}
                        </AlertDescription>
                    </Alert>
                )}
                <p className="text-xs text-muted-foreground">
                    {t("pages.setupWizard.hostReadiness.serviceLaterHint")}
                </p>
            </CardContent>
        </Card>
    )
}
