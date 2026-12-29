import { useCallback, useEffect, useRef, useState } from "react"
import { useTranslation } from "react-i18next"
import {
    AlertTriangle,
    CheckCircle2,
    ExternalLink,
    Loader2,
    Save,
    Settings2,
    ShieldCheck,
    XCircle,
} from "lucide-react"

import { AsyncButton } from "@/components/async-button"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Collapsible, CollapsibleContent } from "@/components/ui/collapsible"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { useToast } from "@/hooks/use-toast"
import { openExternalUrl } from "@/lib/open-external"
import { RestResponseError } from "@/lib/kubb-client"
import { ManagerLinkBanner } from "@/features/settings/manager-link-banner"
import { RemoteSignalingLinkBanner } from "@/features/settings/remote-signaling-link-banner"
import {
    DEFAULT_MANAGER_DOMAIN,
    DOMAIN_RE,
    isInsecureConnection,
    isInsecureTransportRefused,
    managerNextDecision,
    resolveConsoleUrl,
} from "@/features/settings/setup-wizard-logic"
import { useUpdateOutbound } from "@/services/hooks/settingsController/useUpdateOutbound"
import { useVerifyConnection } from "@/services/hooks/connectionController/useVerifyConnection"
import {
    deskErrorCodeEnum,
    type ConnectionVerifyResult,
    type OutboundPatch,
    type OutboundView,
} from "@/services/types"

type SchemeStatus =
    | { kind: "idle" }
    | { kind: "checking" }
    | { kind: "ok"; scheme: string; insecure: boolean }
    | { kind: "error"; message: string }

interface OutboundStepProps {
    savedOutbound: OutboundView | undefined
    refetchOutbound: () => Promise<unknown>
    confirm: (opts: { title: string; description?: string }) => Promise<boolean>
}

export function OutboundStep({ savedOutbound, refetchOutbound, confirm }: OutboundStepProps) {
    const { t } = useTranslation()
    const { toast } = useToast()
    const updateOutbound = useUpdateOutbound()
    const verifyConnection = useVerifyConnection()

    // Manager draft state
    const [domain, setDomain] = useState(DEFAULT_MANAGER_DOMAIN)
    const [managerUrl, setManagerUrl] = useState("")
    const [managerToken, setManagerToken] = useState("")
    const [clearManagerToken, setClearManagerToken] = useState(false)
    const [managerEnabled, setManagerEnabled] = useState(true)
    const [showAdvancedUrl, setShowAdvancedUrl] = useState(false)
    const [managerDirty, setManagerDirty] = useState(false)
    const [schemeStatus, setSchemeStatus] = useState<SchemeStatus>({ kind: "idle" })
    const [managerVerifyMessage, setManagerVerifyMessage] = useState<string | null>(null)
    const [managerVerifyOk, setManagerVerifyOk] = useState<boolean | null>(null)
    const [verifyingManager, setVerifyingManager] = useState(false)
    const managerProbeGenRef = useRef(0)

    // Standalone signaling draft state
    const [signalingUrl, setSignalingUrl] = useState("")
    const [signalingToken, setSignalingToken] = useState("")
    const [clearSignalingToken, setClearSignalingToken] = useState(false)
    const [signalingDirty, setSignalingDirty] = useState(false)
    const [signalingVerifyMessage, setSignalingVerifyMessage] = useState<string | null>(null)
    const [signalingVerifyOk, setSignalingVerifyOk] = useState<boolean | null>(null)
    const [verifyingSignaling, setVerifyingSignaling] = useState(false)
    const signalingProbeGenRef = useRef(0)

    const invalidateManagerProbe = useCallback(() => {
        managerProbeGenRef.current += 1
        setSchemeStatus({ kind: "idle" })
        setManagerVerifyMessage(null)
        setManagerVerifyOk(null)
        setVerifyingManager(false)
    }, [])

    const invalidateSignalingProbe = useCallback(() => {
        signalingProbeGenRef.current += 1
        setSignalingVerifyMessage(null)
        setSignalingVerifyOk(null)
        setVerifyingSignaling(false)
    }, [])

    useEffect(() => {
        if (!savedOutbound || managerDirty) return
        setManagerUrl(savedOutbound.manager_url ?? "")
        setManagerToken("")
        setClearManagerToken(false)
        setManagerEnabled(savedOutbound.manager_enabled !== false)
        if (savedOutbound.manager_url) {
            try {
                setDomain(new URL(savedOutbound.manager_url).host)
            } catch {
                setDomain(DEFAULT_MANAGER_DOMAIN)
            }
        } else {
            setDomain(DEFAULT_MANAGER_DOMAIN)
        }
    }, [savedOutbound, managerDirty])

    useEffect(() => {
        if (!savedOutbound || signalingDirty) return
        setSignalingUrl(savedOutbound.signaling_url ?? "")
        setSignalingToken("")
        setClearSignalingToken(false)
    }, [savedOutbound, signalingDirty])

    const verifyFailureMessage = (result: ConnectionVerifyResult | null | undefined): string => {
        if (isInsecureTransportRefused(result)) {
            return t("pages.init.manager.insecureTransportRefused")
        }
        return result?.message || t("pages.init.manager.unreachable")
    }

    const resolveDomainScheme = async () => {
        const value = domain.trim()
        if (!value) {
            invalidateManagerProbe()
            return
        }
        if (!DOMAIN_RE.test(value)) {
            managerProbeGenRef.current += 1
            setSchemeStatus({ kind: "error", message: t("pages.init.manager.domainInvalid") })
            return
        }
        const gen = ++managerProbeGenRef.current
        setSchemeStatus({ kind: "checking" })
        try {
            const res = await verifyConnection.mutateAsync({
                data: { target: "manager", input: value },
            })
            if (managerProbeGenRef.current !== gen) return
            const result = res.data
            if (result?.reached && result.resolved_url) {
                setManagerUrl(result.resolved_url)
                setSchemeStatus({
                    kind: "ok",
                    scheme: result.scheme || "wss",
                    insecure: isInsecureConnection(result),
                })
            } else {
                setSchemeStatus({ kind: "error", message: verifyFailureMessage(result) })
            }
        } catch {
            if (managerProbeGenRef.current !== gen) return
            setSchemeStatus({ kind: "error", message: t("pages.init.manager.unreachable") })
        }
    }

    const resolveAdvancedUrl = async () => {
        const value = managerUrl.trim()
        if (!value) {
            invalidateManagerProbe()
            return
        }
        const gen = ++managerProbeGenRef.current
        setSchemeStatus({ kind: "checking" })
        try {
            const res = await verifyConnection.mutateAsync({
                data: { target: "manager", input: value },
            })
            if (managerProbeGenRef.current !== gen) return
            const result = res.data
            if (result?.reached) {
                setSchemeStatus({
                    kind: "ok",
                    scheme: result.scheme || "",
                    insecure: isInsecureConnection(result),
                })
            } else {
                setSchemeStatus({ kind: "error", message: verifyFailureMessage(result) })
            }
        } catch {
            if (managerProbeGenRef.current !== gen) return
            setSchemeStatus({ kind: "error", message: t("pages.init.manager.unreachable") })
        }
    }

    const handleVerifyManager = async () => {
        const effectiveUrl = managerUrl.trim()
        const effectiveTarget = effectiveUrl || domain.trim()
        const typedToken = clearManagerToken ? "" : managerToken.trim()
        if (!effectiveTarget) return

        const canUseSaved =
            !typedToken
            && !clearManagerToken
            && Boolean(savedOutbound?.manager_token_configured)
            && effectiveUrl !== ""
            && effectiveUrl === (savedOutbound?.manager_url ?? "")

        const gen = ++managerProbeGenRef.current
        setVerifyingManager(true)
        setManagerVerifyMessage(null)
        setManagerVerifyOk(null)
        try {
            const res = await verifyConnection.mutateAsync({
                data: canUseSaved && savedOutbound
                    ? { target: "manager", expected_revision: savedOutbound.manager_revision }
                    : { target: "manager", input: effectiveTarget, token: typedToken || undefined },
            })
            if (managerProbeGenRef.current !== gen) return
            const result = res.data
            if (!effectiveUrl && result?.reached && result.resolved_url) {
                setManagerUrl(result.resolved_url)
            }
            const decision = managerNextDecision(result)
            if (decision === "advance") {
                setManagerVerifyOk(true)
                setManagerVerifyMessage(
                    isInsecureConnection(result)
                        ? t("pages.init.manager.insecureWarning")
                        : t("pages.init.manager.verifyOk"),
                )
            } else if (decision === "token") {
                setManagerVerifyOk(false)
                setManagerVerifyMessage(t("pages.init.manager.tokenRejected"))
            } else {
                setManagerVerifyOk(false)
                setManagerVerifyMessage(verifyFailureMessage(result))
            }
        } catch {
            if (managerProbeGenRef.current !== gen) return
            setManagerVerifyOk(false)
            setManagerVerifyMessage(t("pages.init.manager.unreachable"))
        } finally {
            if (managerProbeGenRef.current === gen) setVerifyingManager(false)
        }
    }

    const handleSaveManager = async () => {
        if (!savedOutbound) return
        let effectiveUrl: string | null = managerUrl.trim() || null
        if (!effectiveUrl && domain.trim()) {
            const trimmedDomain = domain.trim()
            if (!DOMAIN_RE.test(trimmedDomain)) {
                managerProbeGenRef.current += 1
                setSchemeStatus({ kind: "error", message: t("pages.init.manager.domainInvalid") })
                return
            }
            const gen = ++managerProbeGenRef.current
            setSchemeStatus({ kind: "checking" })
            try {
                const res = await verifyConnection.mutateAsync({
                    data: { target: "manager", input: trimmedDomain },
                })
                if (managerProbeGenRef.current !== gen) return
                const result = res.data
                if (!result?.reached || !result.resolved_url) {
                    const message = verifyFailureMessage(result)
                    setSchemeStatus({ kind: "error", message })
                    toast({
                        variant: "destructive",
                        title: t("pages.system.settings.error"),
                        description: message,
                    })
                    return
                }
                effectiveUrl = result.resolved_url
                setManagerUrl(effectiveUrl)
                setSchemeStatus({
                    kind: "ok",
                    scheme: result.scheme || "wss",
                    insecure: isInsecureConnection(result),
                })
            } catch {
                if (managerProbeGenRef.current !== gen) return
                const message = t("pages.init.manager.unreachable")
                setSchemeStatus({ kind: "error", message })
                toast({
                    variant: "destructive",
                    title: t("pages.system.settings.error"),
                    description: message,
                })
                return
            }
        }
        const savedUrl = savedOutbound.manager_url ?? null
        const typedToken = clearManagerToken ? "" : managerToken.trim()
        const urlChanged = effectiveUrl !== savedUrl
        const tokenProvided = typedToken.length > 0
        const enabledChanged = managerEnabled !== (savedOutbound.manager_enabled !== false)
        if (!urlChanged && !tokenProvided && !clearManagerToken && !enabledChanged) return

        const reuse = Boolean(
            savedOutbound.manager_token_configured && urlChanged && !tokenProvided && !clearManagerToken,
        )
        if (
            reuse
            && !(await confirm({ title: t("settings.choice.reuse", { url: effectiveUrl || "—" }) }))
        ) {
            return
        }
        if (
            savedOutbound.manager_token_configured
            && (tokenProvided || clearManagerToken)
            && !(await confirm({ title: t("settings.choice.replace") }))
        ) {
            return
        }

        const patch: OutboundPatch = {
            manager: {
                expected_revision: savedOutbound.manager_revision,
                ...(urlChanged ? { url: effectiveUrl } : {}),
                ...(clearManagerToken ? { token: null } : tokenProvided ? { token: typedToken } : {}),
                ...(reuse ? { confirm_reuse: true } : {}),
            },
            ...(enabledChanged ? { manager_enabled: managerEnabled } : {}),
        }

        try {
            await updateOutbound.mutateAsync({ data: patch })
            invalidateManagerProbe()
            setManagerDirty(false)
            setManagerToken("")
            setClearManagerToken(false)
            await refetchOutbound()
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.system.settings.updateSucceedMessage"),
            })
        } catch (error) {
            if (error instanceof RestResponseError && error.code === deskErrorCodeEnum.REVISION_CONFLICT) {
                invalidateManagerProbe()
                setManagerDirty(false)
                await refetchOutbound()
                toast({
                    variant: "destructive",
                    title: t("pages.system.settings.error"),
                    description: t("pages.setupWizard.outbound.conflict"),
                })
                return
            }
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.system.settings.updateFailedMessage"),
            })
        }
    }

    const handleVerifySignaling = async () => {
        const effectiveUrl = signalingUrl.trim()
        const typedToken = clearSignalingToken ? "" : signalingToken.trim()
        if (!effectiveUrl) return

        const canUseSaved =
            !typedToken
            && !clearSignalingToken
            && Boolean(savedOutbound?.signaling_token_configured)
            && effectiveUrl === (savedOutbound?.signaling_url ?? "")

        const gen = ++signalingProbeGenRef.current
        setVerifyingSignaling(true)
        setSignalingVerifyMessage(null)
        setSignalingVerifyOk(null)
        try {
            const res = await verifyConnection.mutateAsync({
                data: canUseSaved && savedOutbound
                    ? { target: "signaling", expected_revision: savedOutbound.signaling_revision }
                    : { target: "signaling", input: effectiveUrl, token: typedToken || undefined },
            })
            if (signalingProbeGenRef.current !== gen) return
            const result = res.data
            if (result?.auth_ok) {
                setSignalingVerifyOk(true)
                setSignalingVerifyMessage(
                    isInsecureConnection(result)
                        ? t("pages.init.manager.insecureWarning")
                        : t("pages.init.manager.verifyOk"),
                )
            } else if (result?.reached) {
                setSignalingVerifyOk(false)
                setSignalingVerifyMessage(t("pages.init.manager.tokenRejected"))
            } else {
                setSignalingVerifyOk(false)
                setSignalingVerifyMessage(verifyFailureMessage(result))
            }
        } catch {
            if (signalingProbeGenRef.current !== gen) return
            setSignalingVerifyOk(false)
            setSignalingVerifyMessage(t("pages.init.manager.unreachable"))
        } finally {
            if (signalingProbeGenRef.current === gen) setVerifyingSignaling(false)
        }
    }

    const handleSaveSignaling = async () => {
        if (!savedOutbound) return
        const effectiveUrl: string | null = signalingUrl.trim() || null
        const savedUrl = savedOutbound.signaling_url ?? null
        const typedToken = clearSignalingToken ? "" : signalingToken.trim()
        const urlChanged = effectiveUrl !== savedUrl
        const tokenProvided = typedToken.length > 0
        if (!urlChanged && !tokenProvided && !clearSignalingToken) return

        const reuse = Boolean(
            savedOutbound.signaling_token_configured && urlChanged && !tokenProvided && !clearSignalingToken,
        )
        if (
            reuse
            && !(await confirm({ title: t("settings.choice.reuse", { url: effectiveUrl || "—" }) }))
        ) {
            return
        }
        if (
            savedOutbound.signaling_token_configured
            && (tokenProvided || clearSignalingToken)
            && !(await confirm({ title: t("settings.choice.replace") }))
        ) {
            return
        }

        const patch: OutboundPatch = {
            signaling: {
                expected_revision: savedOutbound.signaling_revision,
                ...(urlChanged ? { url: effectiveUrl } : {}),
                ...(clearSignalingToken ? { token: null } : tokenProvided ? { token: typedToken } : {}),
                ...(reuse ? { confirm_reuse: true } : {}),
            },
        }
        try {
            await updateOutbound.mutateAsync({ data: patch })
            invalidateSignalingProbe()
            setSignalingDirty(false)
            setSignalingToken("")
            setClearSignalingToken(false)
            await refetchOutbound()
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.system.settings.updateSucceedMessage"),
            })
        } catch (error) {
            if (error instanceof RestResponseError && error.code === deskErrorCodeEnum.REVISION_CONFLICT) {
                invalidateSignalingProbe()
                setSignalingDirty(false)
                await refetchOutbound()
                toast({
                    variant: "destructive",
                    title: t("pages.system.settings.error"),
                    description: t("pages.setupWizard.outbound.conflict"),
                })
                return
            }
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.system.settings.updateFailedMessage"),
            })
        }
    }

    // Save immediately because `/api/connection/verify` reads the persisted backend value.
    const handleRequireSecureChange = async (checked: boolean) => {
        invalidateManagerProbe()
        invalidateSignalingProbe()
        try {
            await updateOutbound.mutateAsync({ data: { require_secure_signaling: checked } })
            await refetchOutbound()
            toast({
                title: t("pages.system.settings.success"),
                description: t("pages.system.settings.updateSucceedMessage"),
            })
        } catch {
            toast({
                variant: "destructive",
                title: t("pages.system.settings.error"),
                description: t("pages.system.settings.updateFailedMessage"),
            })
        }
    }

    return (
        <div className="space-y-4">
            <RemoteSignalingLinkBanner />
            <ManagerLinkBanner />

            <Card>
                <CardContent className="flex items-center justify-between gap-4 pt-6">
                    <div className="space-y-0.5">
                        <Label htmlFor="wizard-require-secure">
                            {t("pages.deskConnection.requireSecureSignaling")}
                        </Label>
                        <p className="text-xs text-muted-foreground">
                            {t("pages.deskConnection.requireSecureSignaling.description")}
                        </p>
                    </div>
                    <Switch
                        id="wizard-require-secure"
                        checked={savedOutbound?.require_secure_signaling ?? true}
                        disabled={!savedOutbound || updateOutbound.isPending}
                        onCheckedChange={(checked) => void handleRequireSecureChange(checked)}
                    />
                </CardContent>
            </Card>

            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.setupWizard.outbound.managerTitle")}</CardTitle>
                    <CardDescription>{t("pages.setupWizard.outbound.description")}</CardDescription>
                </CardHeader>
                <CardContent className="space-y-4">
                    <div className="flex items-center justify-between rounded-lg border p-4">
                        <div className="space-y-0.5">
                            <Label htmlFor="wizard-manager-enabled">
                                {t("pages.deskConnection.managerEnabled")}
                            </Label>
                            <p className="text-xs text-muted-foreground">
                                {t("pages.deskConnection.managerEnabled.description")}
                            </p>
                        </div>
                        <Switch
                            id="wizard-manager-enabled"
                            checked={managerEnabled}
                            onCheckedChange={(checked) => {
                                invalidateManagerProbe()
                                setManagerDirty(true)
                                setManagerEnabled(checked)
                            }}
                        />
                    </div>

                    <div className="space-y-2">
                        <Label htmlFor="wizard-manager-domain">
                            {t("pages.init.manager.domain")}
                        </Label>
                        <div className="flex gap-2">
                            <Input
                                id="wizard-manager-domain"
                                value={domain}
                                placeholder={DEFAULT_MANAGER_DOMAIN}
                                onChange={(e) => {
                                    invalidateManagerProbe()
                                    setManagerDirty(true)
                                    setDomain(e.target.value)
                                    setManagerUrl("")
                                }}
                                onBlur={() => void resolveDomainScheme()}
                            />
                            <Button
                                type="button"
                                variant="outline"
                                onClick={() => void resolveDomainScheme()}
                            >
                                {t("pages.setupWizard.outbound.resolve")}
                            </Button>
                        </div>
                        <WizardSchemeHint status={schemeStatus} />
                    </div>

                    <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        className="h-7 px-2 text-xs"
                        onClick={() => setShowAdvancedUrl((v) => !v)}
                    >
                        <Settings2 className="mr-1 h-3 w-3" />
                        {t("pages.init.manager.advanced")}
                    </Button>
                    <Collapsible open={showAdvancedUrl}>
                        <CollapsibleContent className="space-y-2">
                            <Label htmlFor="wizard-manager-url">
                                {t("pages.init.manager.url")}
                            </Label>
                            <Input
                                id="wizard-manager-url"
                                value={managerUrl}
                                placeholder="wss://lcxbox.app/api/desk/signaling"
                                onChange={(e) => {
                                    invalidateManagerProbe()
                                    setManagerDirty(true)
                                    const nextUrl = e.target.value
                                    setManagerUrl(nextUrl)
                                    if (!nextUrl.trim()) {
                                        setDomain("")
                                    } else {
                                        try {
                                            setDomain(new URL(nextUrl.trim()).host)
                                        } catch {
                                            // Keep current domain draft until URL is valid.
                                        }
                                    }
                                }}
                                onBlur={() => void resolveAdvancedUrl()}
                            />
                            <p className="text-xs text-muted-foreground">
                                {t("pages.init.manager.url.description")}
                            </p>
                        </CollapsibleContent>
                    </Collapsible>

                    <div className="space-y-2">
                        <div className="flex items-center justify-between">
                            <Label htmlFor="wizard-manager-token">
                                {t("pages.init.manager.token")}
                            </Label>
                            {savedOutbound?.manager_token_configured && (
                                <Badge variant="secondary">
                                    {t("pages.setupWizard.outbound.tokenSaved")}
                                </Badge>
                            )}
                        </div>
                        <div className="flex gap-2">
                            <Input
                                id="wizard-manager-token"
                                type="password"
                                autoComplete="new-password"
                                value={managerToken}
                                disabled={clearManagerToken}
                                placeholder={
                                    savedOutbound?.manager_token_configured
                                        ? t("settings.choice.token")
                                        : t("pages.init.manager.token.placeholder")
                                }
                                onChange={(e) => {
                                    invalidateManagerProbe()
                                    setManagerDirty(true)
                                    setManagerToken(e.target.value)
                                }}
                            />
                            {savedOutbound?.manager_token_configured && (
                                <Button
                                    type="button"
                                    variant={clearManagerToken ? "destructive" : "outline"}
                                    aria-pressed={clearManagerToken}
                                    onClick={() => {
                                        invalidateManagerProbe()
                                        setManagerDirty(true)
                                        setClearManagerToken((prev) => {
                                            const next = !prev
                                            if (next) setManagerToken("")
                                            return next
                                        })
                                    }}
                                >
                                    {t("settings.choice.clear")}
                                </Button>
                            )}
                        </div>
                    </div>

                    {managerVerifyMessage && (
                        <p className={`text-xs ${managerVerifyOk ? "text-green-600" : "text-destructive"}`}>
                            {managerVerifyMessage}
                        </p>
                    )}

                    <div className="flex flex-wrap items-center justify-between gap-2 pt-2">
                        <div className="flex flex-wrap gap-2">
                            <Button
                                type="button"
                                variant="outline"
                                size="sm"
                                onClick={() => openExternalUrl(resolveConsoleUrl(managerUrl, domain))}
                            >
                                <ExternalLink className="mr-1 h-3 w-3" />
                                {t("pages.init.manager.openConsole")}
                            </Button>
                            <Button
                                type="button"
                                variant="outline"
                                size="sm"
                                disabled={
                                    verifyingManager || (!managerUrl.trim() && !domain.trim())
                                }
                                onClick={() => void handleVerifyManager()}
                            >
                                {verifyingManager ? (
                                    <Loader2 className="mr-1 h-3 w-3 animate-spin" />
                                ) : (
                                    <ShieldCheck className="mr-1 h-3 w-3" />
                                )}
                                {t("pages.init.manager.verify")}
                            </Button>
                        </div>
                        <AsyncButton
                            pending={updateOutbound.isPending}
                            pendingLabel={t("common.saving")}
                            disabled={!savedOutbound || !managerDirty}
                            onClick={() => void handleSaveManager()}
                        >
                            <Save className="mr-1 h-4 w-4" />
                            {t("common.save")}
                        </AsyncButton>
                    </div>
                </CardContent>
            </Card>

            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.setupWizard.outbound.signalingTitle")}</CardTitle>
                    <CardDescription>
                        {t("pages.setupWizard.outbound.signalingDescription")}
                    </CardDescription>
                </CardHeader>
                <CardContent className="space-y-4">
                    <div className="space-y-2">
                        <Label htmlFor="wizard-signaling-url">
                            {t("pages.system.settings.signalingUrl")}
                        </Label>
                        <Input
                            id="wizard-signaling-url"
                            value={signalingUrl}
                            placeholder="wss://signal.example.com/api/desk/signaling"
                            onChange={(e) => {
                                invalidateSignalingProbe()
                                setSignalingDirty(true)
                                setSignalingUrl(e.target.value)
                            }}
                        />
                    </div>

                    <div className="space-y-2">
                        <div className="flex items-center justify-between">
                            <Label htmlFor="wizard-signaling-token">
                                {t("pages.system.settings.signalingToken")}
                            </Label>
                            {savedOutbound?.signaling_token_configured && (
                                <Badge variant="secondary">
                                    {t("pages.setupWizard.outbound.tokenSaved")}
                                </Badge>
                            )}
                        </div>
                        <div className="flex gap-2">
                            <Input
                                id="wizard-signaling-token"
                                type="password"
                                autoComplete="new-password"
                                value={signalingToken}
                                disabled={clearSignalingToken}
                                placeholder={
                                    savedOutbound?.signaling_token_configured
                                        ? t("settings.choice.token")
                                        : undefined
                                }
                                onChange={(e) => {
                                    invalidateSignalingProbe()
                                    setSignalingDirty(true)
                                    setSignalingToken(e.target.value)
                                }}
                            />
                            {savedOutbound?.signaling_token_configured && (
                                <Button
                                    type="button"
                                    variant={clearSignalingToken ? "destructive" : "outline"}
                                    aria-pressed={clearSignalingToken}
                                    onClick={() => {
                                        invalidateSignalingProbe()
                                        setSignalingDirty(true)
                                        setClearSignalingToken((prev) => {
                                            const next = !prev
                                            if (next) setSignalingToken("")
                                            return next
                                        })
                                    }}
                                >
                                    {t("settings.choice.clear")}
                                </Button>
                            )}
                        </div>
                    </div>

                    {signalingVerifyMessage && (
                        <p className={`text-xs ${signalingVerifyOk ? "text-green-600" : "text-destructive"}`}>
                            {signalingVerifyMessage}
                        </p>
                    )}

                    <div className="flex flex-wrap items-center justify-between gap-2 pt-2">
                        <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            disabled={verifyingSignaling || !signalingUrl.trim()}
                            onClick={() => void handleVerifySignaling()}
                        >
                            {verifyingSignaling ? (
                                <Loader2 className="mr-1 h-3 w-3 animate-spin" />
                            ) : (
                                <ShieldCheck className="mr-1 h-3 w-3" />
                            )}
                            {t("pages.init.manager.verify")}
                        </Button>
                        <AsyncButton
                            pending={updateOutbound.isPending}
                            pendingLabel={t("common.saving")}
                            disabled={!savedOutbound || !signalingDirty}
                            onClick={() => void handleSaveSignaling()}
                        >
                            <Save className="mr-1 h-4 w-4" />
                            {t("common.save")}
                        </AsyncButton>
                    </div>
                </CardContent>
            </Card>
        </div>
    )
}

function WizardSchemeHint({ status }: { status: SchemeStatus }) {
    const { t } = useTranslation()
    if (status.kind === "idle") return null
    if (status.kind === "checking") {
        return (
            <p className="flex items-center gap-1 text-xs text-muted-foreground">
                <Loader2 className="h-3 w-3 animate-spin" />
                {t("pages.init.manager.resolving")}
            </p>
        )
    }
    if (status.kind === "ok") {
        return (
            <div className="space-y-1">
                <p className="flex items-center gap-1 text-xs text-green-600">
                    <CheckCircle2 className="h-3 w-3" />
                    {status.scheme
                        ? t("pages.init.manager.resolvedScheme", { scheme: status.scheme })
                        : t("pages.init.manager.reachable")}
                </p>
                {status.insecure && (
                    <p className="flex items-start gap-1 text-xs text-amber-600">
                        <AlertTriangle className="mt-0.5 h-3 w-3 shrink-0" />
                        {t("pages.init.manager.insecureWarning")}
                    </p>
                )}
            </div>
        )
    }
    return (
        <p className="flex items-center gap-1 text-xs text-destructive">
            <XCircle className="h-3 w-3" />
            {status.message}
        </p>
    )
}
