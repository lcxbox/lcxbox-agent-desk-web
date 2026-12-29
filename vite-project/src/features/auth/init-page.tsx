import { useState } from "react"
import { useNavigate } from "react-router-dom"
import { useTranslation } from "react-i18next"
import { Loader2, Lock, User } from "lucide-react"
import { useQueryClient } from "@tanstack/react-query"
import { queryServerInfoQueryKey } from "@/services/hooks/systemController/useQueryServerInfo"

import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Checkbox } from "@/components/ui/checkbox"
import { Card, CardContent, CardHeader, CardTitle, CardDescription } from "@/components/ui/card"
import { useToast } from "@/hooks/use-toast"
import { useInitSystem } from "@/services/hooks/systemController/useInitSystem"
import { useInitRequirements } from "@/services/hooks/systemController/useInitRequirements"
import { ModeToggle } from "@/components/mode-toggle"
import { LanguageToggle } from "@/components/language-toggle"
import { TelemetryDisclosure } from "@/components/telemetry-disclosure"
import { AgreementConsent } from "@/components/legal-agreement"
import { isAccountStepValid } from "@/features/auth/init/wizard-logic"
import { deskErrorCodeEnum } from "@/services/types"
import { deskErrorMessage, errorCodeOf, type ErrorCodeKeyMap } from "@/lib/desk-error-i18n"

const INIT_AUTH_ERROR_KEYS: ErrorCodeKeyMap = {
    [deskErrorCodeEnum.PERMISSION_ERROR]: "pages.init.bootstrap.invalid",
    [deskErrorCodeEnum.TOO_MANY_ATTEMPTS]: "pages.init.bootstrap.tooManyAttempts",
}

export default function InitPage() {
    const { t } = useTranslation()
    const navigate = useNavigate()
    const { toast } = useToast()
    const queryClient = useQueryClient()

    const { mutateAsync: initSystem } = useInitSystem()
    const {
        data: requirementsResponse,
        isLoading: requirementsLoading,
        isError: requirementsQueryError,
        refetch: refetchRequirements,
    } = useInitRequirements()
    const bootstrapTokenRequired = requirementsResponse?.data?.bootstrap_token_required === true
    const requirementsError =
        requirementsQueryError || (!requirementsLoading && requirementsResponse == null)

    const [username, setUsername] = useState("")
    const [password, setPassword] = useState("")
    const [confirmPassword, setConfirmPassword] = useState("")
    const [agreementAccepted, setAgreementAccepted] = useState(false)
    const [bootstrapToken, setBootstrapToken] = useState("")
    const [telemetryConsent, setTelemetryConsent] = useState(true)
    const [submitting, setSubmitting] = useState(false)

    const accountFieldsValid =
        username.trim().length >= 3
        && password.length >= 6
        && confirmPassword === password
        && agreementAccepted
    const accountValid = isAccountStepValid(
        accountFieldsValid,
        {
            loading: requirementsLoading,
            error: requirementsError,
            bootstrapTokenRequired,
        },
        bootstrapToken,
    )

    const bootstrapPayload = bootstrapTokenRequired ? bootstrapToken.trim() : undefined

    const handleBootstrapGateError = (error: unknown): boolean => {
        const code = errorCodeOf(error)
        if (
            code !== deskErrorCodeEnum.PERMISSION_ERROR
            && code !== deskErrorCodeEnum.TOO_MANY_ATTEMPTS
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
        toast({ variant: "destructive", title: t("pages.init.failure"), description })
        return true
    }

    const finish = async () => {
        if (!accountValid || submitting) return
        setSubmitting(true)
        try {
            await initSystem({
                data: {
                    username: username.trim(),
                    password,
                    telemetry_consent: telemetryConsent,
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
        <div className="relative flex min-h-screen w-full flex-col bg-gradient-to-br from-slate-100 via-background to-slate-200 dark:from-slate-950 dark:via-background dark:to-slate-900">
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
                        {t("pages.init.welcome")}
                    </h1>
                    <p className="text-lg text-slate-600 dark:text-white/80 font-medium">
                        {t("pages.init.subWelcome")}
                    </p>
                </div>

                <Card className="w-full max-w-[480px] shadow-2xl bg-white/95 backdrop-blur-md dark:bg-slate-950/95 border-none">
                    <CardHeader className="space-y-2 pb-2 text-center">
                        <CardTitle className="text-xl font-bold text-primary">
                            {t("pages.init.step.account")}
                        </CardTitle>
                        <CardDescription className="text-sm">
                            {t("pages.init.step.account.description")}
                        </CardDescription>
                    </CardHeader>
                    <CardContent className="pt-4">
                        <form
                            className="space-y-4"
                            onSubmit={(event) => {
                                event.preventDefault()
                                void finish()
                            }}
                        >
                            <div className="relative group">
                                <User className="absolute left-3 top-3 h-4 w-4 text-muted-foreground group-focus-within:text-primary transition-colors" />
                                <Input
                                    value={username}
                                    onChange={(e) => setUsername(e.target.value)}
                                    placeholder={t("pages.init.username.placeholder")}
                                    className="pl-9 h-11"
                                />
                            </div>
                            <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                                <div className="relative group">
                                    <Lock className="absolute left-3 top-3 h-4 w-4 text-muted-foreground group-focus-within:text-primary transition-colors" />
                                    <Input
                                        type="password"
                                        value={password}
                                        onChange={(e) => setPassword(e.target.value)}
                                        placeholder={t("pages.init.password.placeholder")}
                                        className="pl-9 h-11"
                                    />
                                </div>
                                <div className="relative group">
                                    <Lock className="absolute left-3 top-3 h-4 w-4 text-muted-foreground group-focus-within:text-primary transition-colors" />
                                    <Input
                                        type="password"
                                        value={confirmPassword}
                                        onChange={(e) => setConfirmPassword(e.target.value)}
                                        placeholder={t("pages.init.confirmPassword.placeholder")}
                                        className="pl-9 h-11"
                                    />
                                </div>
                            </div>
                            {confirmPassword.length > 0 && confirmPassword !== password && (
                                <p className="text-xs text-destructive">{t("pages.init.confirmPassword.match")}</p>
                            )}
                            {requirementsLoading && (
                                <p className="text-xs text-muted-foreground">{t("pages.init.bootstrap.loading")}</p>
                            )}
                            {requirementsError && (
                                <div className="flex items-center justify-between gap-2 rounded-md border border-destructive/40 p-3">
                                    <p className="text-xs text-destructive">{t("pages.init.bootstrap.loadError")}</p>
                                    <Button type="button" variant="outline" size="sm" onClick={() => void refetchRequirements()}>
                                        {t("pages.init.bootstrap.retry")}
                                    </Button>
                                </div>
                            )}
                            {bootstrapTokenRequired && (
                                <div className="space-y-2">
                                    <Label htmlFor="bootstrap-token">{t("pages.init.bootstrap.label")}</Label>
                                    <div className="relative group">
                                        <Lock className="absolute left-3 top-3 h-4 w-4 text-muted-foreground group-focus-within:text-primary transition-colors" />
                                        <Input
                                            id="bootstrap-token"
                                            type="password"
                                            autoComplete="off"
                                            value={bootstrapToken}
                                            onChange={(event) => setBootstrapToken(event.target.value)}
                                            placeholder={t("pages.init.bootstrap.placeholder")}
                                            className="pl-9 h-11"
                                        />
                                    </div>
                                    <p className="text-xs text-muted-foreground">{t("pages.init.bootstrap.description")}</p>
                                </div>
                            )}

                            <div className="flex flex-row items-start space-x-3 rounded-xl border p-4">
                                <Checkbox
                                    checked={telemetryConsent}
                                    onCheckedChange={(v) => setTelemetryConsent(v === true)}
                                    className="mt-1"
                                />
                                <div className="space-y-1 leading-none">
                                    <Label className="text-sm font-semibold cursor-pointer">
                                        {t("pages.init.telemetry.label")}
                                    </Label>
                                    <div className="flex items-center gap-2">
                                        <p className="text-xs text-muted-foreground leading-relaxed">
                                            {t("pages.init.telemetry.description")}
                                        </p>
                                        <TelemetryDisclosure />
                                    </div>
                                </div>
                            </div>

                            <AgreementConsent checked={agreementAccepted} onCheckedChange={setAgreementAccepted} />

                            <Button
                                type="submit"
                                className="w-full h-11 text-base font-semibold"
                                disabled={!accountValid || submitting}
                            >
                                {submitting ? (
                                    <>
                                        <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                                        {t("pages.init.submitting")}
                                    </>
                                ) : (
                                    t("pages.init.finish")
                                )}
                            </Button>
                        </form>
                    </CardContent>
                </Card>
            </main>

            <footer className="w-full px-4 pb-6 text-center text-sm font-medium text-white/60 drop-shadow-md">
                © {new Date().getFullYear()} LCXBOX Team. Built with Passion.
            </footer>
        </div>
    )
}
