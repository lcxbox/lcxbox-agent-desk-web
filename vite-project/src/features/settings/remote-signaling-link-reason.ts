import { deskErrorCodeEnum } from "@/services/types"
import { deskErrorKeyOr, type ErrorCodeKeyMap } from "@/lib/desk-error-i18n"

const CODE_TO_KEY: ErrorCodeKeyMap = {
    [deskErrorCodeEnum.CLIENT_VERSION_UNSUPPORTED]: "pages.remoteSignalingLink.versionUnsupported",
}

export function remoteSignalingLinkReasonKey(errorCode: number | null | undefined): string {
    return deskErrorKeyOr(CODE_TO_KEY, errorCode, "pages.remoteSignalingLink.genericBlocked")
}

export function remoteSignalingLinkTitleKey(_errorCode: number | null | undefined): string {
    return "pages.remoteSignalingLink.blockedTitle"
}
