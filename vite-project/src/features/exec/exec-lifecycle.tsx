import { useTranslation } from "react-i18next"
import { Loader2, Check, Ban, Square, Terminal as TerminalIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Badge } from "@/components/ui/badge"
import { SecretText } from "@/components/secret-placeholder"
import type { ExecEntry } from "./use-confirm-exec"
import type { ExecPtyClient } from './exec-pty-client'
import { ExecPtyTerminal } from './exec-pty-terminal'

function riskClass(risk: string): string {
    switch (risk) {
        case "low":
            return "border-green-500/40 bg-green-500/20 text-green-700 dark:text-green-300"
        case "medium":
            return "border-yellow-500/40 bg-yellow-500/20 text-yellow-800 dark:text-yellow-300"
        case "high":
            return "border-orange-500/40 bg-orange-500/20 text-orange-700 dark:text-orange-300"
        default:
            return "border-red-500/40 bg-red-500/20 text-red-700 dark:text-red-300"
    }
}

/**
 * The shared sealed-execution lifecycle card for one row that has already been
 * sent for classification: previewing -> a confirmation preview showing the
 * server's classification (impact / policy / timeout) -> explicit Approve or
 * Reject -> result. Nothing runs without an explicit Approve; a non-executable
 * preview (blocked / off-template / mode) is shown but not runnable.
 *
 * Feature-neutral: AI surfaces render it
 * once `useConfirmExec` has an entry for the row. The initial trigger (the
 * "Execute" / "Run" button shown before any entry exists) stays caller-specific,
 * since each surface places it differently.
 */
export function ExecLifecycle({
    entry,
    onApprove,
    onReject,
    onCancel,
    onDismiss,
    ptyClient,
    approvalDisabled = false,
}: {
    entry: ExecEntry
    onApprove: () => void
    onReject: () => void
    /** Ask the host to stop a running command. Omitted where no surface offers it. */
    onCancel?: () => void
    onDismiss: () => void
    ptyClient?: ExecPtyClient | null
    /** Prevent a new execution while preserving reject, cancel, and result controls. */
    approvalDisabled?: boolean
}) {
    const { t } = useTranslation()

    if (entry.phase === "previewing") {
        return (
            <div className="mt-2 flex items-center gap-2 text-xs text-primary">
                <Loader2 className="h-3 w-3 animate-spin" />
                {t("pages.exec.classifying")}
            </div>
        )
    }

    if (entry.phase === "awaiting" && entry.preview) {
        const p = entry.preview
        return (
            <div className="mt-2 flex flex-col gap-1.5 rounded-md border border-amber-500/40 bg-amber-500/10 p-2">
                <div className="flex items-center justify-between gap-2">
                    <span className="text-xs font-semibold text-amber-800 dark:text-amber-200">
                        {t("pages.exec.confirmTitle")}
                    </span>
                    <Badge
                        variant="outline"
                        className={riskClass(p.risk)}
                    >
                        {t(`pages.exec.risk.${p.risk}`, p.risk)}
                    </Badge>
                </div>
                <div className="flex items-center gap-1 text-[10px] uppercase text-muted-foreground">
                    <TerminalIcon className="h-3 w-3" />
                    {p.shell}
                </div>
                <pre className="overflow-x-auto whitespace-pre-wrap break-all rounded bg-muted p-1.5 font-mono text-xs text-green-700 dark:text-green-300">
                    <SecretText text={p.command} />
                </pre>
                {p.execution_basis === "owner_blocklist_only" && (
                    <div className="rounded border border-red-500/50 bg-destructive/10 p-1.5 text-[11px] font-medium text-red-700 dark:text-red-300">
                        {t("pages.exec.freeformWarning")}
                    </div>
                )}
                <div className="text-[10px] text-muted-foreground">
                    {t("pages.exec.timeout")}: {Math.round(p.timeout_ms / 1000)}s
                </div>
                {p.io_mode.type === 'pty' && (
                    <div className="rounded border border-blue-500/40 bg-blue-500/10 p-1.5 text-[11px] text-blue-700 dark:text-blue-200">
                        {t('pages.exec.ptyNotice')}
                    </div>
                )}
                <div className="mt-1 flex gap-2">
                    <Button
                        type="button"
                        size="sm"
                        variant="destructive"
                        className="h-7 flex-1 text-xs"
                        onClick={onApprove}
                        disabled={approvalDisabled}
                    >
                        <Check className="mr-1 h-3 w-3" />
                        {t("pages.exec.approve")}
                    </Button>
                    <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        className="h-7 flex-1 text-xs"
                        onClick={onReject}
                    >
                        <Ban className="mr-1 h-3 w-3" />
                        {t("pages.exec.reject")}
                    </Button>
                </div>
            </div>
        )
    }

    if (entry.phase === 'preparing_carrier') {
        return (
            <div className="mt-2 flex items-center gap-2 text-xs text-primary">
                <Loader2 className="h-3 w-3 animate-spin" />
                {t('pages.exec.preparingCarrier')}
            </div>
        )
    }

    // Waiting for the host to say it started. Distinct from `running`, which is
    // only ever entered because the host reported it — an approval that never
    // reached a host must not look like a command that is working.
    if (entry.phase === "dispatching") {
        return (
            <>
                <div className="mt-2 flex items-center gap-2 text-xs text-primary">
                    <Loader2 className="h-3 w-3 animate-spin" />
                    {t("pages.exec.dispatching")}
                </div>
                {ptyClient && <ExecPtyTerminal client={ptyClient} />}
            </>
        )
    }

    if (entry.phase === "running") {
        return (
            <>
                <div className="mt-2 flex items-center gap-2 text-xs text-primary">
                    <Loader2 className="h-3 w-3 animate-spin" />
                    <span>
                        {t("pages.exec.running")}
                        {entry.runningMs !== null &&
                            ` (${Math.round(entry.runningMs / 1000)}s)`}
                    </span>
                    {entry.cancelRequested ? (
                        <span className="text-muted-foreground">{t("pages.exec.cancelRequested")}</span>
                    ) : (
                        onCancel && (
                            <Button
                                size="sm"
                                variant="ghost"
                                className="h-6 px-2 text-[10px]"
                                onClick={onCancel}
                            >
                                <Square className="mr-1 h-3 w-3" />
                                {t("pages.exec.cancel")}
                            </Button>
                        )
                    )}
                </div>
                {ptyClient && <ExecPtyTerminal client={ptyClient} />}
            </>
        )
    }

    if (entry.phase === "done" && entry.output) {
        const o = entry.output
        const ok = o.exit_code === 0
        const split = o.streams.type === 'split' ? o.streams : null
        const terminal = o.streams.type === 'pty_combined' ? o.streams : null
        return (
            <div className="mt-2 flex flex-col gap-1 rounded-md border border-border bg-muted/50 p-2">
                <div className="flex items-center justify-between">
                    <Badge
                        variant="outline"
                        className={
                            ok
                                ? "bg-green-500/20 text-green-700 dark:text-green-300 border-green-500/40"
                                : "bg-red-500/20 text-red-700 dark:text-red-300 border-red-500/40"
                        }
                    >
                        {t("pages.exec.exit")} {o.exit_code}
                    </Badge>
                    <span className="text-[10px] text-muted-foreground">{o.duration_ms}ms</span>
                </div>
                {split?.stdout && (
                    <pre className="max-h-32 overflow-auto whitespace-pre-wrap break-all font-mono text-[10px] text-foreground">
                        {split.stdout}
                        {split.stdout_truncated && " …"}
                    </pre>
                )}
                {split?.stderr && (
                    <pre className="max-h-24 overflow-auto whitespace-pre-wrap break-all font-mono text-[10px] text-red-700 dark:text-red-300">
                        {split.stderr}
                        {split.stderr_truncated && " …"}
                    </pre>
                )}
                {terminal?.terminal && (
                    <pre className="max-h-40 overflow-auto whitespace-pre-wrap break-all font-mono text-[10px] text-foreground">
                        {terminal.terminal}
                        {terminal.truncated && " …"}
                    </pre>
                )}
                <Button
                    size="sm"
                    variant="ghost"
                    className="h-6 self-end text-[10px]"
                    onClick={onDismiss}
                >
                    {t("pages.exec.dismiss")}
                </Button>
            </div>
        )
    }

    // error (blocked / off-template / mode-disabled / execution failure)
    return (
        <div className="mt-2 flex flex-col gap-1 rounded-md border border-red-500/30 bg-red-500/10 p-2">
            <div className="flex items-start gap-1 text-xs text-red-700 dark:text-red-300">
                <Ban className="mt-0.5 h-3 w-3 shrink-0" />
                <span>{entry.error ?? t("pages.exec.notExecutable")}</span>
            </div>
            <Button
                size="sm"
                variant="ghost"
                className="h-6 self-end text-[10px]"
                onClick={onDismiss}
            >
                {t("pages.exec.dismiss")}
            </Button>
        </div>
    )
}
