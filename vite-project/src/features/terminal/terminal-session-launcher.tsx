import { SelectItem } from '@/components/ui/select';
import { SelectField } from '@/components/ui/select-field';
import { lazy, Suspense, useCallback, useState, useEffect } from "react"
import { useNavigate } from "react-router-dom"
import { ArrowLeft, Loader2, TerminalSquare } from "lucide-react"
import { useTranslation } from "react-i18next"

import { Button } from "@/components/ui/button"
import {
    Card,
    CardContent,
    CardDescription,
    CardHeader,
    CardTitle,
} from "@/components/ui/card"
import { Label } from "@/components/ui/label"
import type { AiAgentFeatureProfile } from '@/features/desk/ai-agent-features'
import { useDeviceTarget } from "@/features/desk/device-target-context"
import { readSessionGrant } from "@/features/desk/session-grant"
import { useListTerminal } from "@/services/hooks/terminalController/useListTerminal"

const TerminalView = lazy(() =>
    import("./terminal-session").then((module) => ({
        default: module.TerminalView,
    })),
)

type TerminalSessionLauncherProps = {
    orgId?: number
    agentFeatureProfile?: AiAgentFeatureProfile | null
}

function TerminalLoading() {
    return (
        <div className="flex h-full items-center justify-center">
            <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
        </div>
    )
}

function fallbackTerminalCommands(operationSystem: string | undefined): string[][] {
    switch (operationSystem) {
        case "Windows":
            return [["cmd.exe"], ["powershell.exe"]]
        case "Linux":
            return [["/bin/bash"], ["/bin/sh"]]
        case "Mac":
            return [["/bin/zsh"], ["/bin/bash"]]
        default:
            return []
    }
}

export default function TerminalSessionLauncher({
    orgId,
    agentFeatureProfile,
}: TerminalSessionLauncherProps = {}) {
    const target = useDeviceTarget()
    const { connectionId } = target
    const navigate = useNavigate()
    const { t } = useTranslation()
    const connection = target.connection
    const deviceId = connection?.device_id ?? undefined
    const grantSessionId = target.kind === 'session'
        ? readSessionGrant(connectionId)?.grantSessionId
        : undefined
    const effectiveAgentFeatureProfile = target.kind === 'session' ? null : agentFeatureProfile
    const operationSystem = connection?.peer?.operation_system
    const { data: terminalList, isLoading, isError, error } = useListTerminal(
        connectionId || '',
        { device_id: deviceId, org_id: orgId, grant_session_id: grantSessionId },
    )
    const [selectedCommand, setSelectedCommand] = useState("")

    const [pendingCommand, setPendingCommand] = useState<string>()
    useEffect(() => {
        setPendingCommand(undefined)
        setSelectedCommand("")
    }, [deviceId, connectionId, orgId, grantSessionId])

    const handleTerminalClose = useCallback(() => {
        setSelectedCommand("")
    }, [])

    const commands = terminalList?.commands?.length
        ? terminalList.commands
        : fallbackTerminalCommands(operationSystem)

    const preferred = terminalList?.commands?.[terminalList.current]?.join(",")
    const pending = pendingCommand ?? preferred ?? ""

    if (isLoading && commands.length === 0) {
        return <TerminalLoading />
    }

    if (selectedCommand && connectionId) {
        return (
            <Suspense fallback={<TerminalLoading />}>
                <TerminalView
                    connectionId={connectionId}
                    deviceId={deviceId}
                    command={selectedCommand}
                    operationSystem={operationSystem}
                    onClose={handleTerminalClose}
                    orgId={orgId}
                    agentFeatureProfile={effectiveAgentFeatureProfile}
                />
            </Suspense>
        )
    }

    return (
        <div className="flex h-full items-center justify-center bg-muted/40 p-4 relative">
            <div className="absolute top-4 left-4">
                <Button
                    variant="outline"
                    size="sm"
                    onClick={() => navigate(target.basePath)}
                >
                    <ArrowLeft className="mr-2 h-4 w-4" />
                    {t('pages.deskTerminal.dashboard')}
                </Button>
            </div>
            <Card className="w-full max-w-md">
                <CardHeader>
                    <CardTitle className="flex items-center gap-2">
                        <TerminalSquare className="h-6 w-6" />
                        {t('pages.deskTerminal.title')}
                    </CardTitle>
                    <CardDescription>
                        {t('pages.deskTerminal.selectShell')}
                    </CardDescription>
                </CardHeader>
                <CardContent className="grid gap-4">
                    {isError && commands.length === 0 && (
                        <p role="alert" className="text-sm text-destructive">
                            {error instanceof Error ? error.message : t('pages.deviceTarget.unavailable')}
                        </p>
                    )}
                    <div className="grid gap-2">
                        <Label htmlFor="shell">
                            {t('pages.deskTerminal.shellCommand')}
                        </Label>
                        <SelectField
                            id="shell"
                            className="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm ring-offset-background file:border-0 file:bg-transparent file:text-sm file:font-medium placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 disabled:cursor-not-allowed disabled:opacity-50"
                            value={pending}
                            onValueChange={nextValue =>
                                setPendingCommand(nextValue)
                            }
                        >
                            <SelectItem value="__empty__" disabled>
                                {t('pages.deskTerminal.shellPlaceholder')}
                            </SelectItem>
                            {commands.map((command: string[]) => {
                                const value = command.join(',')
                                return (
                                    <SelectItem key={value} value={value}>
                                        {command[0]}
                                    </SelectItem>
                                )
                            })}
                        </SelectField>
                    </div>
                    <Button disabled={!pending} onClick={() => setSelectedCommand(pending)}>
                        {t('pages.deskTerminal.connect')}
                    </Button>
                </CardContent>
            </Card>
        </div>
    )
}
