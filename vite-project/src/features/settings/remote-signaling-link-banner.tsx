import { useTranslation } from "react-i18next"
import { AlertTriangle, Loader2, RotateCw } from "lucide-react"

import { useQueryRemoteSignalingLinkStatus } from "@/services/hooks/managerLinkController/useQueryRemoteSignalingLinkStatus"
import { useRetryRemoteSignalingLink } from "@/services/hooks/managerLinkController/useRetryRemoteSignalingLink"
import {
    remoteSignalingLinkReasonKey,
    remoteSignalingLinkTitleKey,
} from "@/features/settings/remote-signaling-link-reason"

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Button } from "@/components/ui/button"
import { useToast } from "@/hooks/use-toast"

const STATUS_POLL_INTERVAL_MS = 10_000

/**
 * Shown on the Desk Connection page independently of ManagerLinkBanner:
 * when the OSS remote signaling server rejects registration (`126`),
 * auto-reconnect pauses without affecting the Manager link.
 */
export function RemoteSignalingLinkBanner() {
    const { t } = useTranslation()
    const { toast } = useToast()

    const { data: statusResponse, refetch } = useQueryRemoteSignalingLinkStatus({
        query: { refetchInterval: STATUS_POLL_INTERVAL_MS },
    })
    const { mutateAsync: retryLink, isPending: isRetrying } = useRetryRemoteSignalingLink()

    const status = statusResponse?.data
    if (!status?.blocked) {
        return null
    }

    const onRetry = async () => {
        try {
            await retryLink()
            await refetch()
            toast({
                title: t("pages.remoteSignalingLink.retrySucceed"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.remoteSignalingLink.retryFailed"),
            })
        }
    }

    return (
        <Alert variant="destructive" className="mb-6" data-testid="remote-signaling-link-banner">
            <AlertTriangle className="h-4 w-4" />
            <AlertTitle>{t(remoteSignalingLinkTitleKey(status.error_code))}</AlertTitle>
            <AlertDescription className="space-y-3">
                <p>{t(remoteSignalingLinkReasonKey(status.error_code))}</p>
                {status.message ? (
                    <p className="text-muted-foreground">{status.message}</p>
                ) : null}
                <Button size="sm" variant="outline" onClick={onRetry} disabled={isRetrying}>
                    {isRetrying ? (
                        <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                    ) : (
                        <RotateCw className="mr-2 h-4 w-4" />
                    )}
                    {isRetrying
                        ? t("pages.remoteSignalingLink.retrying")
                        : t("pages.remoteSignalingLink.retry")}
                </Button>
            </AlertDescription>
        </Alert>
    )
}
