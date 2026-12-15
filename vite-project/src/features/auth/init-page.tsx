import { SelectField } from '@/components/ui/select-field'
import { SelectItem } from '@/components/ui/select'
import { useConfirm } from '@/components/confirm-dialog';
import { useState } from "react"
import { useNavigate } from "react-router-dom"
import { useTranslation } from "react-i18next"
import { AlertTriangle, CheckCircle2, ChevronRight, Loader2, Lock, Settings2, User, XCircle } from "lucide-react"
import { useQueryClient } from "@tanstack/react-query"
import { queryServerInfoQueryKey } from "@/services/hooks/systemController/useQueryServerInfo"

import { openExternalUrl } from "@/lib/open-external"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Checkbox } from "@/components/ui/checkbox"
import { Collapsible, CollapsibleContent } from "@/components/ui/collapsible"
import { Card, CardContent, CardHeader, CardTitle, CardDescription } from "@/components/ui/card"
import { useToast } from "@/hooks/use-toast"
import { useInitSystem } from "@/services/hooks/systemController/useInitSystem"
import { useInitRequirements } from "@/services/hooks/systemController/useInitRequirements"
import { useVerifyConnection } from "@/services/hooks/connectionController/useVerifyConnection"
import { ModeToggle } from "@/components/mode-toggle"
import { LanguageToggle } from "@/components/language-toggle"
import { TelemetryDisclosure } from "@/components/telemetry-disclosure"
import { AgreementConsent } from "@/components/legal-agreement"
import {
    SECURITY_CAPABILITIES,
    type SecurityToggles,
    buildSecurityPayload,
    isInsecureConnection,
    isInsecureTransportRefused,
    isAccountStepValid,
    isManagerConfigured,
    managerNextDecision,
} from "@/features/auth/init/wizard-logic"
import { deskErrorCodeEnum, type ConnectionVerifyResult } from "@/services/types"
import { deskErrorMessage, errorCodeOf, type ErrorCodeKeyMap } from "@/lib/desk-error-i18n"

// Default manager domain prefilled into the wizard's domain field.
const DEFAULT_MANAGER_DOMAIN = "lcxbox.app"

// Light host[:port] validation: a bare host with an optional port, no scheme or
// path (the backend resolves wss/ws from this).
const DOMAIN_RE = /^[a-zA-Z0-9.-]+(:\d{1,5})?$/

const INIT_AUTH_ERROR_KEYS: ErrorCodeKeyMap = {
    [deskErrorCodeEnum.PERMISSION_ERROR]: "pages.init.bootstrap.invalid",
    [deskErrorCodeEnum.TOO_MANY_ATTEMPTS]: "pages.init.bootstrap.tooManyAttempts",
}

type SchemeStatus =
    | { kind: "idle" }
    | { kind: "checking" }
    | { kind: "ok"; scheme: string; insecure: boolean }
    | { kind: "error"; message: string }

export default function InitPage() {
    const { t } = useTranslation()
    const { confirm, dialog } = useConfirm();
    const navigate = useNavigate()
    const { toast } = useToast()
    const queryClient = useQueryClient()

    const { mutateAsync: initSystem } = useInitSystem()
    const { mutateAsync: verifyConnection } = useVerifyConnection()
    const {
        data: requirementsResponse,
        isLoading: requirementsLoading,
        isError: requirementsQueryError,
        refetch: refetchRequirements,
    } = useInitRequirements()
    const hostRequired = requirementsResponse?.data?.host_required === true
    const bootstrapTokenRequired = requirementsResponse?.data?.bootstrap_token_required === true
    const requirementsError =
        requirementsQueryError || (!requirementsLoading && requirementsResponse == null)

    // Message for a failed probe: a public plaintext refusal gets an actionable,
    // localized hint (use https/wss, or disable the switch in settings); other
    // failures fall back to the backend message or a generic "unreachable".
    const verifyFailureMessage = (result: ConnectionVerifyResult | null | undefined): string => {
        if (isInsecureTransportRefused(result)) {
            return t("pages.init.manager.insecureTransportRefused")
        }
        return result?.message || t("pages.init.manager.unreachable")
    }

    const [step, setStep] = useState(1)

    // Step 1: account
    const [username, setUsername] = useState("")
    const [password, setPassword] = useState("")
    const [confirmPassword, setConfirmPassword] = useState("")
    const [agreementAccepted, setAgreementAccepted] = useState(false)
    const [bootstrapToken, setBootstrapToken] = useState("")

    // Step 2: manager
    const [domain, setDomain] = useState(DEFAULT_MANAGER_DOMAIN)
    const [managerUrl, setManagerUrl] = useState("") // hidden; the persisted value
    const [managerToken, setManagerToken] = useState("")
    const [showAdvanced, setShowAdvanced] = useState(false)
    const [schemeStatus, setSchemeStatus] = useState<SchemeStatus>({ kind: "idle" })
    const [managerNextError, setManagerNextError] = useState<string | null>(null)
    const [verifyingToken, setVerifyingToken] = useState(false)
    const [advancingManager, setAdvancingManager] = useState(false)

    // Preselect allow for unattended access by the owner.
    const [security, setSecurity] = useState<SecurityToggles>({
        allow_remote_control: true,
        allow_clipboard_sync: true,
        allow_system_audio_capture: true,
        allow_private_screen: true,
        allow_whiteboard: true,
        allow_terminal: true,
        allow_file_browse: true,
        allow_file_delete: true,
        allow_file_transfer: true,
    })
    const [telemetryConsent, setTelemetryConsent] = useState(true)
    const [hostAccessIndicatorEnabled, setHostAccessIndicatorEnabled] = useState(true)
    // The device's AI command switch. The wizard offers it on; the stored
    // default for a device set up any other way stays off.
    const [aiExecEnabled, setAiExecEnabled] = useState(true)
    const [submitting, setSubmitting] = useState(false)

    const accountFieldsValid =
        username.trim().length >= 3 &&
        password.length >= 6 &&
        confirmPassword === password &&
        agreementAccepted
    const accountValid = isAccountStepValid(
        accountFieldsValid,
        {
            loading: requirementsLoading,
            error: requirementsError,
            bootstrapTokenRequired,
        },
        bootstrapToken,
    )

    const managerConfigured = isManagerConfigured(managerUrl, managerToken)

    const bootstrapPayload = bootstrapTokenRequired ? bootstrapToken.trim() : undefined

    const handleBootstrapGateError = (error: unknown): boolean => {
        const code = errorCodeOf(error)
        if (
            code !== deskErrorCodeEnum.PERMISSION_ERROR &&
            code !== deskErrorCodeEnum.TOO_MANY_ATTEMPTS
        ) {
            return false
        }
        const description = deskErrorMessage(
            t,
            INIT_AUTH_ERROR_KEYS,
            code,
            error instanceof Error ? error.message : undefined,
            t("pages.init.bootstrap.invalid"),
        )
        setSchemeStatus({ kind: "idle" })
        setStep(1)
        toast({ variant: "destructive", title: t("pages.init.failure"), description })
        return true
    }

    // Resolve the scheme (wss/ws) for the bare domain on blur, writing the full
    // resolved URL into the hidden manager URL field.
    const resolveDomainScheme = async () => {
        const value = domain.trim()
        if (!value) {
            setSchemeStatus({ kind: "idle" })
            return
        }
        if (!DOMAIN_RE.test(value)) {
            setSchemeStatus({ kind: "error", message: t("pages.init.manager.domainInvalid") })
            return
        }
        setSchemeStatus({ kind: "checking" })
        try {
            const res = await verifyConnection({ data: { target: "manager", input: value, bootstrap_token: bootstrapPayload } })
            const result = res.data
            if (result?.reached && result.resolved_url) {
                setManagerUrl(result.resolved_url)
                setSchemeStatus({
                    kind: "ok",
                    scheme: result.scheme || "wss",
                    insecure: isInsecureConnection(result),
                })
            } else {
                setSchemeStatus({
                    kind: "error",
                    message: verifyFailureMessage(result),
                })
            }
        } catch (error) {
            if (handleBootstrapGateError(error)) return
            setSchemeStatus({ kind: "error", message: t("pages.init.manager.unreachable") })
        }
    }

    // The advanced full-URL field was edited: probe it directly (no fallback).
    const resolveAdvancedUrl = async () => {
        const value = managerUrl.trim()
        if (!value) {
            setSchemeStatus({ kind: "idle" })
            return
        }
        setSchemeStatus({ kind: "checking" })
        try {
            const res = await verifyConnection({ data: { target: "manager", input: value, bootstrap_token: bootstrapPayload } })
            const result = res.data
            if (result?.reached) {
                setSchemeStatus({
                    kind: "ok",
                    scheme: result.scheme || "",
                    insecure: isInsecureConnection(result),
                })
            } else {
                setSchemeStatus({
                    kind: "error",
                    message: verifyFailureMessage(result),
                })
            }
        } catch (error) {
            if (handleBootstrapGateError(error)) return
            setSchemeStatus({ kind: "error", message: t("pages.init.manager.unreachable") })
        }
    }

    // Optional "verify connection" button: probe with the token for immediate
    // feedback on whether the token is accepted.
    const verifyManagerToken = async () => {
        if (!managerConfigured) return
        setVerifyingToken(true)
        setManagerNextError(null)
        try {
            const res = await verifyConnection({
                data: { target: "manager", input: managerUrl.trim(), token: managerToken.trim(), bootstrap_token: bootstrapPayload },
            })
            const result = res.data
            const decision = managerNextDecision(result)
            if (decision === "advance") {
                if (isInsecureConnection(result)) {
                    // Verified, but unencrypted (http/ws): a warning, not an error.
                    toast({
                        variant: "warning",
                        title: t("pages.init.manager.verifyOk"),
                        description: t("pages.init.manager.insecureWarning"),
                    })
                } else {
                    toast({ title: t("pages.init.manager.verifyOk") })
                }
            } else if (decision === "token") {
                setManagerNextError(t("pages.init.manager.tokenRejected"))
            } else {
                setManagerNextError(verifyFailureMessage(result))
            }
        } catch (error) {
            if (handleBootstrapGateError(error)) return
            setManagerNextError(t("pages.init.manager.unreachable"))
        } finally {
            setVerifyingToken(false)
        }
    }

    const openManagerConsole = () => {
        // The console is served under /console on the same origin as the manager,
        // over http(s) matching the resolved ws(s) scheme. Prefer the probe's
        // resolved URL (it carries scheme + host + port); fall back to the domain
        // field with https (the default for the public manager) before a probe has
        // run. Keep the port — a self-hosted manager may not use the default one.
        let origin: string | null = null
        const resolved = managerUrl.trim()
        if (resolved) {
            try {
                const u = new URL(resolved)
                const httpProtocol =
                    u.protocol === "ws:" ? "http:" : u.protocol === "wss:" ? "https:" : u.protocol
                origin = `${httpProtocol}//${u.host}`
            } catch {
                origin = null
            }
        }
        if (!origin) {
            const host = domain.trim() || DEFAULT_MANAGER_DOMAIN
            origin = `https://${host}`
        }
        openExternalUrl(`${origin}/console/`)
    }

    // Step 2 "next" for the configure-manager branch: re-verify with the token
    // and advance only if authentication passes.
    const handleManagerNext = async () => {
        if (!managerConfigured) return
        setAdvancingManager(true)
        setManagerNextError(null)
        try {
            const res = await verifyConnection({
                data: { target: "manager", input: managerUrl.trim(), token: managerToken.trim(), bootstrap_token: bootstrapPayload },
            })
            const result = res.data
            const decision = managerNextDecision(result)
            if (decision === "advance") {
                if (isInsecureConnection(result)) {
                    // Advancing over an unencrypted link is allowed — warn, don't block.
                    toast({
                        variant: "warning",
                        title: t("pages.init.manager.insecureWarningTitle"),
                        description: t("pages.init.manager.insecureWarning"),
                    })
                }
                setStep(3)
            } else if (decision === "token") {
                setManagerNextError(t("pages.init.manager.tokenRejected"))
            } else {
                setManagerNextError(verifyFailureMessage(result))
            }
        } catch (error) {
            if (handleBootstrapGateError(error)) return
            setManagerNextError(t("pages.init.manager.unreachable"))
        } finally {
            setAdvancingManager(false)
        }
    }

    // "Skip" is not gated: clear the manager fields and continue.
    const skipManager = () => {
        setDomain("")
        setManagerUrl("")
        setManagerToken("")
        setSchemeStatus({ kind: "idle" })
        setManagerNextError(null)
        setStep(3)
    }

    const finish = async () => {
        setSubmitting(true)
        try {
            const url = managerUrl.trim()
            const token = managerToken.trim()
            await initSystem({
                data: {
                    username: username.trim(),
                    password,
                    telemetry_consent: telemetryConsent,
                    host: hostRequired ? {
                        host_access_indicator_enabled: hostAccessIndicatorEnabled,
                        ai_exec_enabled: aiExecEnabled,
                        manager_url: url || undefined,
                        manager_api_token: token || undefined,
                        security: buildSecurityPayload(security),
                    } : undefined,
                    bootstrap_token: bootstrapPayload,
                },
            })
            setBootstrapToken("")
            queryClient.removeQueries({ queryKey: queryServerInfoQueryKey() })
            toast({ title: t("pages.init.success") })
            navigate("/")
        } catch (error) {
            if (handleBootstrapGateError(error)) return
            toast({
                variant: "destructive",
                title: t("pages.init.failure"),
                description: (error as Error).message,
            })
        } finally {
            setSubmitting(false)
        }
    }

    return (
        <div className="relative flex min-h-screen w-full flex-col bg-[url('https://mdn.alipayobjects.com/yuyan_qk0oxh/afts/img/V-_oS6r-i7wAAAAAAAAAAAAAFl94AQBr')] bg-cover bg-center">
            {dialog}
            <div className="absolute top-4 right-4 flex items-center gap-2">
                <LanguageToggle />
                <ModeToggle />
            </div>

            <main className="flex w-full flex-1 flex-col items-center justify-center px-4 py-20 animate-in fade-in slide-in-from-bottom-8 duration-1000">
                <div className="text-center mb-6 space-y-2">
                    <div className="flex justify-center mb-4">
                        <div className="p-3 bg-white/20 backdrop-blur-md rounded-2xl shadow-xl border border-white/30">
                            <img alt="logo" src="/logo.svg" className="h-12 w-12" />
                        </div>
                    </div>
                    <h1 className="text-3xl font-extrabold tracking-tight text-slate-900 dark:text-white drop-shadow-sm sm:text-4xl">
                        {t('pages.init.welcome')}
                    </h1>
                    <p className="text-lg text-slate-600 dark:text-white/80 font-medium">
                        {t('pages.init.subWelcome')}
                    </p>
                </div>

                <Card className="w-full max-w-[480px] shadow-2xl bg-white/95 backdrop-blur-md dark:bg-slate-950/95 border-none">
                    <CardHeader className="space-y-3 pb-2">
                        {hostRequired && <StepIndicator step={step} />}
                        <div className="text-center">
                            <CardTitle className="text-xl font-bold text-primary">
                                {step === 1 && t('pages.init.step.account')}
                                {step === 2 && t('pages.init.step.manager')}
                                {step === 3 && t(hostRequired ? 'pages.init.step.security' : 'pages.init.telemetry.label')}
                            </CardTitle>
                            <CardDescription className="text-sm">
                                {step === 1 && t('pages.init.step.account.description')}
                                {step === 2 && t('pages.init.step.manager.description')}
                                {step === 3 && hostRequired && t('pages.init.step.security.description')}
                            </CardDescription>
                        </div>
                    </CardHeader>
                    <CardContent className="pt-4">
                        {step === 1 && (
                            <div className="space-y-4">
                                <div className="relative group">
                                    <User className="absolute left-3 top-3 h-4 w-4 text-muted-foreground group-focus-within:text-primary transition-colors" />
                                    <Input value={username} onChange={e => setUsername(e.target.value)} placeholder={t('pages.init.username.placeholder')} className="pl-9 h-11" />
                                </div>
                                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                                    <div className="relative group">
                                        <Lock className="absolute left-3 top-3 h-4 w-4 text-muted-foreground group-focus-within:text-primary transition-colors" />
                                        <Input type="password" value={password} onChange={e => setPassword(e.target.value)} placeholder={t('pages.init.password.placeholder')} className="pl-9 h-11" />
                                    </div>
                                    <div className="relative group">
                                        <Lock className="absolute left-3 top-3 h-4 w-4 text-muted-foreground group-focus-within:text-primary transition-colors" />
                                        <Input type="password" value={confirmPassword} onChange={e => setConfirmPassword(e.target.value)} placeholder={t('pages.init.confirmPassword.placeholder')} className="pl-9 h-11" />
                                    </div>
                                </div>
                                {confirmPassword.length > 0 && confirmPassword !== password && (
                                    <p className="text-xs text-destructive">{t('pages.init.confirmPassword.match')}</p>
                                )}
                                {requirementsLoading && (
                                    <p className="text-xs text-muted-foreground">{t('pages.init.bootstrap.loading')}</p>
                                )}
                                {requirementsError && (
                                    <div className="flex items-center justify-between gap-2 rounded-md border border-destructive/40 p-3">
                                        <p className="text-xs text-destructive">{t('pages.init.bootstrap.loadError')}</p>
                                        <Button type="button" variant="outline" size="sm" onClick={() => void refetchRequirements()}>
                                            {t('pages.init.bootstrap.retry')}
                                        </Button>
                                    </div>
                                )}
                                {bootstrapTokenRequired && (
                                    <div className="space-y-2">
                                        <Label htmlFor="bootstrap-token">{t('pages.init.bootstrap.label')}</Label>
                                        <div className="relative group">
                                            <Lock className="absolute left-3 top-3 h-4 w-4 text-muted-foreground group-focus-within:text-primary transition-colors" />
                                            <Input
                                                id="bootstrap-token"
                                                type="password"
                                                autoComplete="off"
                                                value={bootstrapToken}
                                                onChange={event => setBootstrapToken(event.target.value)}
                                                placeholder={t('pages.init.bootstrap.placeholder')}
                                                className="pl-9 h-11"
                                            />
                                        </div>
                                        <p className="text-xs text-muted-foreground">{t('pages.init.bootstrap.description')}</p>
                                    </div>
                                )}
                                <AgreementConsent checked={agreementAccepted} onCheckedChange={setAgreementAccepted} />
                                <Button className="w-full h-11 text-base font-semibold" disabled={!accountValid} onClick={() => setStep(hostRequired ? 2 : 3)}>
                                    {t('pages.init.next')}
                                    <ChevronRight className="ml-1 h-4 w-4" />
                                </Button>
                            </div>
                        )}

                        {step === 2 && (
                            <div className="space-y-4">
                                <div className="space-y-2">
                                    <Label>{t('pages.init.manager.domain')}</Label>
                                    <Input value={domain} onChange={e => setDomain(e.target.value)} onBlur={resolveDomainScheme} placeholder={DEFAULT_MANAGER_DOMAIN} className="h-11" />
                                    <SchemeStatusHint status={schemeStatus} />
                                </div>

                                <Button type="button" variant="ghost" size="sm" className="h-7 px-2 text-xs" onClick={() => setShowAdvanced(v => !v)}>
                                    <Settings2 className="mr-1 h-3 w-3" />
                                    {t('pages.init.manager.advanced')}
                                </Button>
                                <Collapsible open={showAdvanced}>
                                    <CollapsibleContent className="space-y-2">
                                        <Label>{t('pages.init.manager.url')}</Label>
                                        <Input value={managerUrl} onChange={e => setManagerUrl(e.target.value)} onBlur={resolveAdvancedUrl} placeholder="wss://lcxbox.app/api/desk/signaling" className="h-11" />
                                        <p className="text-xs text-muted-foreground">{t('pages.init.manager.url.description')}</p>
                                    </CollapsibleContent>
                                </Collapsible>

                                <div className="space-y-2">
                                    <Label>{t('pages.init.manager.token')}</Label>
                                    <Input value={managerToken} onChange={e => setManagerToken(e.target.value)} placeholder={t('pages.init.manager.token.placeholder')} className="h-11" />
                                </div>

                                <div className="flex flex-wrap gap-2">
                                    <Button type="button" variant="outline" size="sm" onClick={openManagerConsole}>
                                        {t('pages.init.manager.openConsole')}
                                    </Button>
                                    <Button type="button" variant="outline" size="sm" disabled={!managerConfigured || verifyingToken} onClick={verifyManagerToken}>
                                        {verifyingToken && <Loader2 className="mr-1 h-3 w-3 animate-spin" />}
                                        {t('pages.init.manager.verify')}
                                    </Button>
                                </div>

                                {managerNextError && (
                                    <p className="text-xs text-destructive">{managerNextError}</p>
                                )}

                                <div className="flex items-center justify-between gap-2 pt-2">
                                    <Button type="button" variant="ghost" onClick={() => setStep(1)}>
                                        {t('pages.init.back')}
                                    </Button>
                                    <div className="flex gap-2">
                                        <Button type="button" variant="secondary" onClick={skipManager}>
                                            {t('pages.init.skip')}
                                        </Button>
                                        <Button type="button" disabled={!managerConfigured || advancingManager} onClick={handleManagerNext}>
                                            {advancingManager && <Loader2 className="mr-1 h-4 w-4 animate-spin" />}
                                            {t('pages.init.next')}
                                            <ChevronRight className="ml-1 h-4 w-4" />
                                        </Button>
                                    </div>
                                </div>
                            </div>
                        )}

                        {step === 3 && (
                            <div className="space-y-4">
                                {hostRequired && <><div className="space-y-3 rounded-lg border p-4">
                                    {SECURITY_CAPABILITIES.map(cap => (
                                        <div key={cap} className="flex items-center justify-between">
                                            <Label htmlFor={cap} className="text-sm font-normal cursor-pointer">
                                                {t(`pages.init.security.${cap}`)}
                                            </Label>
                                            <SelectField id={cap} value={security[cap] == null ? "ask" : security[cap] ? "allow" : "deny"}
                                                onValueChange={v => setSecurity(s => ({ ...s, [cap]: v === "ask" ? null : v === "allow" }))}>
                                                {(["ask", "allow", "deny"] as const).map(v => <SelectItem key={v} value={v}>{t(`settings.choice.${v}`)}</SelectItem>)}
                                            </SelectField>
                                        </div>
                                    ))}
                                    <p className="text-xs text-muted-foreground pt-1">{t('pages.init.security.hint')}</p>
                                </div>

                                <div className="flex items-center justify-between gap-4 rounded-xl border p-4">
                                    <div className="space-y-1">
                                        <Label htmlFor="ai-exec-enabled" className="text-sm font-semibold cursor-pointer">
                                            {t('pages.init.aiExec.label')}
                                        </Label>
                                        <p className="text-xs text-muted-foreground leading-relaxed">
                                            {t('pages.init.aiExec.description')}
                                        </p>
                                    </div>
                                    <Switch id="ai-exec-enabled" checked={aiExecEnabled} onCheckedChange={setAiExecEnabled} />
                                </div></>}

                                <div className="flex flex-row items-start space-x-3 rounded-xl border p-4">
                                    <Checkbox checked={telemetryConsent} onCheckedChange={v => setTelemetryConsent(v === true)} className="mt-1" />
                                    <div className="space-y-1 leading-none">
                                        <Label className="text-sm font-semibold cursor-pointer">{t('pages.init.telemetry.label')}</Label>
                                        <div className="flex items-center gap-2">
                                            <p className="text-xs text-muted-foreground leading-relaxed">{t('pages.init.telemetry.description')}</p>
                                            <TelemetryDisclosure />
                                        </div>
                                    </div>
                                </div>

                                {hostRequired && <div className="flex items-center justify-between gap-4 rounded-xl border p-4">
                                    <div className="space-y-1">
                                        <Label htmlFor="host-access-indicator" className="text-sm font-semibold cursor-pointer">
                                            {t('pages.init.hostAccessIndicator.label')}
                                        </Label>
                                        <p className="text-xs text-muted-foreground leading-relaxed">
                                            {t('pages.init.hostAccessIndicator.description')}
                                        </p>
                                    </div>
                                    <Switch
                                        id="host-access-indicator"
                                        checked={hostAccessIndicatorEnabled}
                                        onCheckedChange={async value => {
                                            if (
                                                !value
                                                && !await confirm({ title: t('pages.init.hostAccessIndicator.confirm') })
                                            ) {
                                                return
                                            }
                                            setHostAccessIndicatorEnabled(value)
                                        }}
                                    />
                                </div>}

                                <div className="flex items-center justify-between gap-2 pt-2">
                                    <Button type="button" variant="ghost" onClick={() => setStep(hostRequired ? 2 : 1)}>
                                        {t('pages.init.back')}
                                    </Button>
                                    <Button type="button" className="min-w-32" disabled={submitting} onClick={finish}>
                                        {submitting ? (
                                            <>
                                                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                                                {t('pages.init.submitting')}
                                            </>
                                        ) : (
                                            t('pages.init.finish')
                                        )}
                                    </Button>
                                </div>
                            </div>
                        )}
                    </CardContent>
                </Card>
            </main>

            <footer className="w-full px-4 pb-6 text-center text-sm font-medium text-white/60 drop-shadow-md">
                © {new Date().getFullYear()} LCXBOX Team. Built with Passion.
            </footer>
        </div>
    )
}

function StepIndicator({ step }: { step: number }) {
    return (
        <div className="flex items-center justify-center gap-2">
            {[1, 2, 3].map(n => (
                <div key={n} className="flex items-center gap-2">
                    <div
                        className={`flex h-7 w-7 items-center justify-center rounded-full text-xs font-semibold transition-colors ${
                            n === step
                                ? "bg-primary text-primary-foreground"
                                : n < step
                                  ? "bg-primary/20 text-primary"
                                  : "bg-muted text-muted-foreground"
                        }`}
                    >
                        {n < step ? <CheckCircle2 className="h-4 w-4" /> : n}
                    </div>
                    {n < 3 && <div className={`h-0.5 w-8 ${n < step ? "bg-primary/40" : "bg-muted"}`} />}
                </div>
            ))}
        </div>
    )
}

function SchemeStatusHint({ status }: { status: SchemeStatus }) {
    const { t } = useTranslation()
    if (status.kind === "idle") return null
    if (status.kind === "checking") {
        return (
            <p className="flex items-center gap-1 text-xs text-muted-foreground">
                <Loader2 className="h-3 w-3 animate-spin" />
                {t('pages.init.manager.resolving')}
            </p>
        )
    }
    if (status.kind === "ok") {
        return (
            <div className="space-y-1">
                <p className="flex items-center gap-1 text-xs text-green-600">
                    <CheckCircle2 className="h-3 w-3" />
                    {status.scheme ? t('pages.init.manager.resolvedScheme', { scheme: status.scheme }) : t('pages.init.manager.reachable')}
                </p>
                {status.insecure && (
                    <p className="flex items-start gap-1 text-xs text-amber-600">
                        <AlertTriangle className="mt-0.5 h-3 w-3 shrink-0" />
                        {t('pages.init.manager.insecureWarning')}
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
