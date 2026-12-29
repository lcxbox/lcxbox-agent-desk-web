import { useOptionalDeviceTarget } from '@/features/desk/device-target-context';
import { appendBrowserPeerReport } from '@/features/desk/browser-peer-report';
import { AiAgentIcon } from '@/components/ai-agent-icon';

import { useEffect, useRef, useState, useCallback, useLayoutEffect } from "react"
import { Terminal } from "@xterm/xterm"
import { FitAddon } from "@xterm/addon-fit"
import { WebLinksAddon } from "@xterm/addon-web-links"
import "@xterm/xterm/css/xterm.css"
import { useTranslation } from "react-i18next"
import { Loader2, CornerDownLeft } from "lucide-react"
import { readSessionGrant } from "@/features/desk/session-grant"
import { Button } from "@/components/ui/button"
import { v4 } from "uuid"
import { useDeskSignaling } from "../desk/use-desk-signaling"
import { AiAgentWorkspace } from '../desk/ai-agent-page'
import { hasAiAgentBrowserEntry, type AiAgentFeatureProfile } from '../desk/ai-agent-features'
import { isAiAgentEnabled } from '../desk/ai-agent-switch'
import { useRestrictedSession } from '../desk/restricted-session'
import { useQueryServerInfo } from '@/services/hooks/systemController/useQueryServerInfo'
import { TerminalAgentPanel } from './terminal-agent-panel'
import { useTerminalOutput } from './use-terminal-output'
import { AiGeneratedMark, type AiProvenance } from "@/components/ai-generated-mark"
import { TerminalToolbar } from './terminal-toolbar'
import { TerminalKeys } from './terminal-keys'
import { useTerminalViewport } from './use-terminal-viewport'
import { trackTerminalInput } from './terminal-input'
import './terminal-controls.css'
import { onPageFrozen } from "@/lib/page-lifecycle"
import { deskErrorCodeEnum } from "@/services/types"
import { AdmissionRetrySchedule } from "../desk/admission-retry"
import {
    useTerminalComplete,
    pickLocalGhost,
    commonCommandsFor,
    type TerminalCompletionContext,
} from "./use-terminal-complete"
import { terminalWelcomeBanner } from "./terminal-welcome"
import { clientVersionErrorMessage, isClientVersionErrorCode } from "@/lib/desk-error-i18n"
import { terminalStartOutcome } from "./terminal-start-result"
import { useTerminalSessionGuard } from "./use-terminal-session-guard"
import type { OperationSystemEnum } from "@/services/types"
import { terminalOs, terminalShell } from "./terminal-environment"
import {
    SessionTargetDialog,
    parseSessionTargetList,
    type SessionTargetDescriptor,
} from '@/features/desk/session-target-selection'
import { SIGNALING_TYPE_CODE_ERROR } from '@/features/desk/constants'

// Max bytes of recent terminal scrollback kept as a non-authoritative completion
// prompt hint (the server re-redacts and re-caps it). Bounded so the ring buffer
// never grows without limit on a chatty session.
const COMPLETION_RECENT_OUTPUT_LIMIT = 8_192

// Legacy Signaling Constants
const SIGNALING_TYPE_CODE_REPLY = 10011
const SIGNALING_TYPE_CODE_DATA = 10008
const SIGNALING_TYPE_CODE_RESIZE = 10009
const SIGNALING_TYPE_CODE_TERMINAL_STARTED = 10013
const SIGNALING_TYPE_CODE_TERMINAL_CLOSED = 10014
const SIGNALING_TYPE_CODE_SEND_HEARTBEAT = 1
const TERMINAL_HEARTBEAT_INTERVAL_MS = 30_000

export function TerminalView({ connectionId, deviceId, command, operationSystem, onClose, orgId, agentFeatureProfile }: { connectionId: string; deviceId?: string; command: string; operationSystem?: OperationSystemEnum; onClose: () => void; orgId?: number; agentFeatureProfile?: AiAgentFeatureProfile | null }) {
    const target = useOptionalDeviceTarget();
    const assertCurrent = target?.assertCurrent;
    const refreshTarget = target?.refresh;
    // AI works only on the requester's own device. The target detail says whether
    // the requester owns it (a UI hint; the server enforces ownership); access-code
    // sessions have no detail and never show AI entries.
    const restricted = useRestrictedSession(connectionId)
    const aiAvailable = target?.kind !== 'session'
        && target?.connection?.requester_is_owner === true
        && restricted.ownerPlaneVisible
    const personalOwner = aiAvailable && orgId == null && target?.orgId == null
    const serverInfo = useQueryServerInfo({ query: { enabled: personalOwner && agentFeatureProfile === undefined } })
    const profile = agentFeatureProfile === undefined ? serverInfo.data?.data?.ai_agent : agentFeatureProfile
    const agentAvailable = personalOwner && isAiAgentEnabled(target?.connection?.ai_agent_settings)
        && hasAiAgentBrowserEntry(profile)
    const { available, update: updateOutput, output } = useTerminalOutput()
    const [agentMounted, setAgentMounted] = useState(false)
    const [included, setIncluded] = useState(true)
    const { t } = useTranslation()
    const terminalRef = useRef<HTMLDivElement>(null)
    const [isConnected, setIsConnected] = useState(false)
    const xtermRef = useRef<Terminal | null>(null)
    const fitAddonRef = useRef<FitAddon | null>(null)
    const socketRef = useRef<WebSocket | null>(null)
    const resizeObserverRef = useRef<ResizeObserver | null>(null)
    const terminalStarted = useRef<boolean>(false)
    const heartbeatTimerRef = useRef<number | null>(null)
    const sessionTargetIdRef = useRef<string | undefined>(undefined)
    const resumeSessionTargetRef = useRef<((targetId: string) => void) | null>(null)
    const [sessionTargets, setSessionTargets] = useState<SessionTargetDescriptor[]>([])
    const { isAlive, markStarted: markTerminalStarted, markClosed: markTerminalClosed } = useTerminalSessionGuard()

    // Command completion uses its own connection, independent of agent availability.
    const { subscribe, sendMessage } = useDeskSignaling()
    // The manager-selected completion model, or null when the selector is hidden
    // (open-source signal) — then no `model_id` rides the completion ask.
    const [completionModelId, setCompletionModelId] = useState<number | null>(null)
    const complete = useTerminalComplete({
        connectionId,
        subscribe,
        sendMessage,
        modelId: completionModelId,
        orgId,
    })
    const [showAgent, setShowAgent] = useState(false)
    const recentOutputRef = useRef<string>("")
    const inputLineRef = useRef<string | null>("")
    const { host, top, bottom, left, right, compact } = useTerminalViewport()
    const [expanded, setExpanded] = useState<'more' | 'ctrl' | null>(null)
    const [showKeys, setShowKeys] = useState(() => window.matchMedia?.('(pointer: coarse)').matches ?? false)
    useEffect(() => {
        const pointer = window.matchMedia?.('(pointer: coarse)')
        if (!pointer) return
        const update = () => {
            setShowKeys(pointer.matches)
            setExpanded(null)
        }
        pointer.addEventListener('change', update)
        return () => pointer.removeEventListener('change', update)
    }, [])
    const agentVisible = agentAvailable && showAgent
    const covered = compact && agentVisible
    const restoreFocus = useRef(false)
    useLayoutEffect(() => {
        if (!agentVisible && restoreFocus.current) {
            restoreFocus.current = false
            xtermRef.current?.focus()
        }
    }, [agentVisible])
    const closeAgent = () => {
        restoreFocus.current = true
        setShowAgent(false)
    }

    // AI command completion (ghost text). A local toggle lets the operator silence
    // it; when on, the layered logic is L1 instant (recent-command history) plus a
    // debounced L2 AI ask. The accepted suffix is filled (never auto-run).
    const [completionToggle, setCompletionEnabled] = useState(true)
    const completionEnabled = completionToggle && aiAvailable
    const historyRef = useRef<string[]>([])
    const [ghost, setGhost] = useState<{ prefix: string; suffix: string; note: string; source: 'ai' | 'history'; provenance?: AiProvenance | null } | null>(null)
    const ghostRef = useRef(ghost)

    // Inject text into the shell input WITHOUT a trailing Enter — equivalent to the
    // operator typing it; they press Enter themselves. The AI path never runs a
    // command automatically (suggest-only invariant).
    const fillCommand = useCallback((text: string) => {
        const ws = socketRef.current
        if (ws && ws.readyState === WebSocket.OPEN && terminalStarted.current) {
            ws.send(JSON.stringify({
                request_id: v4(),
                signaling_type: SIGNALING_TYPE_CODE_DATA,
                to_connection_id: connectionId,
                signaling_data: { content: text },
            }))
        }
    }, [connectionId])

    // The (non-authoritative) environment hint for a completion ask.
    const completeContext = useCallback((): TerminalCompletionContext => {
        const shell = terminalShell(command)
        return {
            os: terminalOs(operationSystem),
            shell,
            recent_output: recentOutputRef.current.slice(-COMPLETION_RECENT_OUTPUT_LIMIT),
        }
    }, [command, operationSystem])

    const clearCompletion = complete.clear
    const invalidateCompletion = useCallback(() => {
        ghostRef.current = null
        setGhost(null)
        clearCompletion()
    }, [clearCompletion])

    const onInputChanged = useCallback((data: string) => {
        const { line, submitted } = trackTerminalInput(inputLineRef.current, data)
        inputLineRef.current = line
        if (submitted.length) {
            historyRef.current = [...historyRef.current, ...submitted].slice(-100)
        }
        invalidateCompletion()
        if (!completionEnabled || !line) return
        // L1: instant, zero-latency history match, then the known-command corpus.
        const shell = terminalShell(command)
        const local = pickLocalGhost(line, historyRef.current, commonCommandsFor(shell))
        setGhost(local ? { prefix: line, suffix: local, note: '', source: 'history' } : null)
        // L2: debounced AI ask (its result upgrades the ghost when it lands).
        complete.requestCompletion(line, completeContext())
    }, [complete, completeContext, command, invalidateCompletion, completionEnabled])
    const onInputChangedRef = useRef(onInputChanged)

    // Accept the current ghost: fill its suffix (no Enter — suggest-only) and fold
    // it into the tracked input line so the next keystroke continues from there.
    const acceptGhost = useCallback(() => {
        const g = ghostRef.current
        if (!g || inputLineRef.current === null) return false
        fillCommand(g.suffix)
        inputLineRef.current += g.suffix
        invalidateCompletion()
        xtermRef.current?.focus()
        return true
    }, [fillCommand, invalidateCompletion])
    const acceptGhostRef = useRef(acceptGhost)
    useLayoutEffect(() => {
        onInputChangedRef.current = onInputChanged
        acceptGhostRef.current = acceptGhost
        ghostRef.current = ghost
    }, [onInputChanged, acceptGhost, ghost])

    // When an AI result lands for the prefix still in the input, upgrade the ghost
    // from the L1 history guess to the (richer) AI suggestion.
    useEffect(() => {
        if (!completionEnabled) return
        if (complete.best && complete.completionPrefix === inputLineRef.current) {
            setGhost({ prefix: complete.completionPrefix, suffix: complete.best.completion, note: complete.best.note, source: 'ai', provenance: complete.provenance })
        }
    }, [complete.best, complete.completionPrefix, complete.provenance, completionEnabled])

    useEffect(() => {
        if (!terminalRef.current || !connectionId) return

        // Initialize xterm
        const term = new Terminal({
            cursorBlink: true,
            theme: {
                background: '#1e1e1e',
            },
            fontFamily: 'Menlo, Monaco, "Courier New"',
            fontSize: 14,
            allowProposedApi: true
        })

        const fitAddon = new FitAddon()
        fitAddonRef.current = fitAddon
        term.loadAddon(fitAddon)
        term.loadAddon(new WebLinksAddon())

        term.open(terminalRef.current)
        xtermRef.current = term

        // Safe fit function
        const safeFit = () => {
            if (terminalRef.current && terminalRef.current.clientWidth > 0 && terminalRef.current.clientHeight > 0) {
                try {
                    fitAddon.fit()
                } catch (e) {
                    console.warn("Fit error ignored:", e)
                }
            }
        }

        safeFit()
        term.write(terminalWelcomeBanner(term.cols))

        // Initial fit delay
        const initialFitTimer = window.setTimeout(safeFit, 100)

        // Connect to WebSocket
        let ws: WebSocket | null = null;
        let connectTimer: number;
        let admissionRetryTimer: number | null = null;
        let closeTimer: ReturnType<typeof setTimeout> | null = null;
        let disposed = false;
        const admissionRetry = new AdmissionRetrySchedule();
        const clearHeartbeatTimer = () => {
            if (heartbeatTimerRef.current !== null) {
                clearInterval(heartbeatTimerRef.current)
                heartbeatTimerRef.current = null
            }
        }
        // A page entering the back/forward cache must not keep the remote
        // shell open (see `page-lifecycle`); it reloads when restored.
        const offPageFrozen = onPageFrozen(() => {
            disposed = true;
            updateOutput()
            clearTimeout(initialFitTimer)
            clearTimeout(connectTimer);
            clearHeartbeatTimer();
            if (admissionRetryTimer !== null) {
                clearTimeout(admissionRetryTimer)
                admissionRetryTimer = null
            }
            if (closeTimer !== null) {
                clearTimeout(closeTimer)
                closeTimer = null
            }
            if (ws) {
                ws.onclose = null
                ws.close()
                ws = null
            }
        });

        try {
            const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
            const host = window.location.host;
            const url = new URL(`${protocol}//${host}/api/desk/terminal/${connectionId}`);
            appendBrowserPeerReport(url);
            if (orgId != null) url.searchParams.set("org_id", String(orgId));

            // Add command param
            // Legacy logic: command = encodeURIComponent(select_command.join(","))
            // The command prop passed here is already the "joined" string or the raw value?
            // Let's assume the parent passes the ready-to-use command string or array.
            // If the user selected a JSON stringified array, we need to parse and join.
            // But let's handle the parsing in the parent.
            url.searchParams.append("command", command);
            // device_id lets the enterprise manager route the WS to the instance
            // owning the connection; the OSS signal leaves it unset and routes by
            // the path connection_id (dual-target wire model).
            if (deviceId) url.searchParams.append("device_id", deviceId);
            // A capability-scoped code-session carries the grant it redeemed so the
            // central can stamp the terminal with the code's ceiling (the terminal WS
            // is a distinct connection that never does a RequestRemoteAccess). An owner
            // session has no grant and omits it (stamped with full control).
            const grant = target?.kind === 'device' ? null : readSessionGrant(connectionId);
            if (grant?.grantSessionId) {
                url.searchParams.append("grant_session_id", grant.grantSessionId);
            }

            const connectWS = async () => {
                try {
                    await assertCurrent?.();
                    if (disposed) return;
                    const connectUrl = new URL(url.toString());
                    if (sessionTargetIdRef.current) {
                        connectUrl.searchParams.set("session_target_id", sessionTargetIdRef.current);
                    }
                    updateOutput()
                    recentOutputRef.current = ""
                    const socket = new WebSocket(connectUrl.toString());
                    ws = socket;
                    socketRef.current = socket;

                    ws.onopen = () => {
                        if (disposed || socket !== ws) return
                        console.log("Terminal WebSocket connected")
                        if (xtermRef.current) setIsConnected(true)
                        term.write('\r\n\x1b[32mConnected to remote terminal\x1b[0m\r\n')
                        safeFit()

                        // Send initial size
                        sendResize({ rows: term.rows, cols: term.cols })

                        // Start heartbeat to keep connection alive through reverse proxy
                        if (heartbeatTimerRef.current !== null) {
                            clearInterval(heartbeatTimerRef.current)
                        }
                        heartbeatTimerRef.current = window.setInterval(() => {
                            if (socketRef.current && socketRef.current.readyState === WebSocket.OPEN) {
                                const heartbeat = {
                                    request_id: v4(),
                                    signaling_type: SIGNALING_TYPE_CODE_SEND_HEARTBEAT,
                                    signaling_data: null,
                                };
                                socketRef.current.send(JSON.stringify(heartbeat));
                            }
                        }, TERMINAL_HEARTBEAT_INTERVAL_MS)
                    }

                    ws.onmessage = (event) => {
                        if (disposed || socket !== ws || socket.readyState !== WebSocket.OPEN) return
                        if (typeof event.data === 'string') {
                            try {
                                const msg = JSON.parse(event.data)
                                if (
                                    msg.signaling_type === SIGNALING_TYPE_CODE_ERROR
                                    && !msg.from_connection_id
                                    && isClientVersionErrorCode(msg.response_state?.error_code)
                                ) {
                                    const versionMessage = clientVersionErrorMessage(
                                        t,
                                        msg.response_state.error_code,
                                        msg.response_state.message,
                                    )
                                    disposed = true
                                    updateOutput()
                                    terminalStarted.current = false
                                    setIsConnected(false)
                                    markTerminalClosed()
                                    clearHeartbeatTimer()
                                    term.write(`\r\n\x1b[31m${versionMessage}\x1b[0m\r\n`)
                                    ws!.onclose = null
                                    ws!.close()
                                    return
                                }
                                const startOutcome = terminalStarted.current
                                    ? null
                                    : terminalStartOutcome(
                                        t,
                                        msg.signaling_type,
                                        msg.response_state,
                                        msg.from_connection_id,
                                    )
                                if (
                                    !terminalStarted.current
                                    && (
                                        msg.response_state?.error_code
                                            === deskErrorCodeEnum.SESSION_SELECTION_REQUIRED
                                        || msg.response_state?.error_code
                                            === deskErrorCodeEnum.SESSION_TARGET_STALE
                                    )
                                ) {
                                    const list = parseSessionTargetList(msg.signaling_data)
                                    sessionTargetIdRef.current = undefined
                                    updateOutput()
                                    clearHeartbeatTimer()
                                    ws!.onclose = null
                                    ws!.close()
                                    setIsConnected(false)
                                    if (list?.targets.length) {
                                        setSessionTargets(list.targets)
                                        resumeSessionTargetRef.current = (targetId) => {
                                            if (disposed) return
                                            sessionTargetIdRef.current = targetId
                                            setSessionTargets([])
                                            connectWS()
                                        }
                                    } else {
                                        term.write(`\r\n\x1b[31m${t('pages.sessionTarget.unavailable')}\x1b[0m\r\n`)
                                    }
                                } else if (startOutcome?.kind === 'retry') {
                                    const delay = admissionRetry.nextDelay();
                                    updateOutput()
                                    clearHeartbeatTimer()
                                    ws!.onclose = null;
                                    ws!.close();
                                    if (delay === null) {
                                        term.write(`\r\n\x1b[33m${t('pages.desk.admissionRetry.exhausted')}\x1b[0m\r\n`);
                                        admissionRetryTimer = window.setTimeout(onClose, 1_000);
                                    } else {
                                        term.write(`\r\n\x1b[33m${t('pages.desk.admissionRetry.title')}\x1b[0m\r\n`);
                                        admissionRetryTimer = window.setTimeout(() => {
                                            admissionRetryTimer = null;
                                            if (!disposed) connectWS();
                                        }, delay);
                                    }
                                } else if (msg.signaling_type === SIGNALING_TYPE_CODE_REPLY) {
                                    const content = msg.signaling_data.content
                                    term.write(content)
                                    // Tap a bounded ring buffer of recent output for command completion.
                                    if (typeof content === 'string') {
                                        recentOutputRef.current = (recentOutputRef.current + content)
                                            .slice(-COMPLETION_RECENT_OUTPUT_LIMIT)
                                    }
                                    updateOutput(msg.signaling_data.agent_object_ref)
                                } else if (startOutcome?.kind === 'failed') {
                                    // The device refused the start, e.g. its security
                                    // policy denied the terminal or no local user approved it.
                                    term.write(`\r\n\x1b[31m${startOutcome.message}\x1b[0m\r\n`)
                                    // Keep the reason on screen: no reconnect spinner and no
                                    // automatic return to the shell selection.
                                    updateOutput()
                                    clearHeartbeatTimer()
                                    terminalStarted.current = false
                                    ws!.onclose = null
                                    ws!.close()
                                } else if (msg.signaling_type === SIGNALING_TYPE_CODE_TERMINAL_STARTED) {
                                    console.log("terminal started")
                                    admissionRetry.reset()
                                    if (admissionRetryTimer !== null) {
                                        window.clearTimeout(admissionRetryTimer)
                                        admissionRetryTimer = null
                                    }
                                    terminalStarted.current = true
                                    markTerminalStarted()
                                    // Send resize again after started to be safe
                                    sendResize({ rows: term.rows, cols: term.cols })
                                } else if (msg.signaling_type === SIGNALING_TYPE_CODE_TERMINAL_CLOSED) {
                                    console.log("terminal closed")
                                    updateOutput()
                                    terminalStarted.current = false
                                    markTerminalClosed()
                                    term.write('\r\n\x1b[31mTerminal connection closed by server.\x1b[0m\r\n')
                                    ws?.close()
                                }
                            } catch (e) {
                                updateOutput()
                                console.error('Error parsing JSON message:', e)
                                term.write(event.data)
                            }
                        } else {
                            updateOutput()
                            const reader = new FileReader();
                            reader.onload = () => {
                                if (reader.result instanceof ArrayBuffer) {
                                    term.write(new Uint8Array(reader.result))
                                } else if (typeof reader.result === 'string') {
                                    term.write(reader.result)
                                }
                            };
                            reader.readAsArrayBuffer(event.data);
                        }
                    }

                    ws.onclose = () => {
                        if (disposed || socket !== ws) return
                        clearHeartbeatTimer()
                        updateOutput()
                        void refreshTarget?.();
                        console.log("Terminal WebSocket disconnected")
                        if (xtermRef.current) {
                            setIsConnected(false)
                            term.write('\r\n\x1b[31mDisconnected. Returning to shell selection...\x1b[0m\r\n')
                        }
                        terminalStarted.current = false
                        markTerminalClosed()

                        // Trigger onClose after a brief delay so the user sees the disconnect message
                        closeTimer = setTimeout(() => {
                            if (!disposed) onClose()
                        }, 1000)
                    }

                    ws.onerror = (error) => {
                        if (disposed || socket !== ws) return
                        void refreshTarget?.();
                        setIsConnected(false)
                        term.write('\r\n\x1b[31mTerminal connection error.\x1b[0m\r\n')
                        console.error("Terminal WebSocket error", error)
                    }
                } catch (e) {
                    if (disposed) return;
                    clearHeartbeatTimer()
                    setIsConnected(false)
                    term.write('\r\n\x1b[31mFailed to connect to remote terminal.\x1b[0m\r\n')
                    void refreshTarget?.();
                    closeTimer = setTimeout(() => {
                        if (!disposed) onClose()
                    }, 1000)
                    console.error("WebSocket init error", e)
                }
            };

            connectTimer = window.setTimeout(connectWS, 300);

            term.onData(data => {
                if (socketRef.current && socketRef.current.readyState === WebSocket.OPEN && terminalStarted.current) {
                    const signal = {
                        request_id: v4(),
                        signaling_type: SIGNALING_TYPE_CODE_DATA,
                        to_connection_id: connectionId,
                        signaling_data: { content: data },
                    };
                    socketRef.current.send(JSON.stringify(signal));
                    onInputChangedRef.current(data)
                }
            })

            // Capture Tab to accept the current ghost completion (filling its suffix
            // without a trailing Enter). With no ghost, Tab passes through to the PTY
            // so native shell completion still works. Returning false skips xterm's own
            // handling, which is also what cancels the browser default, so the default
            // (moving focus to the next element) is cancelled here.
            term.attachCustomKeyEventHandler((e) => {
                if (
                    e.type === 'keydown'
                    && e.key === 'Tab'
                    && !e.isComposing
                    && e.keyCode !== 229
                    && !e.shiftKey
                    && !e.ctrlKey
                    && !e.altKey
                    && !e.metaKey
                    && ghostRef.current
                ) {
                    e.preventDefault()
                    acceptGhostRef.current()
                    return false
                }
                return true
            })

            const sendResize = (size: { cols: number, rows: number }) => {
                if (socketRef.current && socketRef.current.readyState === WebSocket.OPEN && terminalStarted.current) {
                    const signal = {
                        request_id: v4(),
                        signaling_type: SIGNALING_TYPE_CODE_RESIZE,
                        to_connection_id: connectionId,
                        signaling_data: { rows: size.rows, cols: size.cols },
                    };
                    socketRef.current.send(JSON.stringify(signal));
                }
            }

            term.onResize(sendResize)

        } catch (e) {
            console.error("WebSocket URL init error", e)
        }

        // Handle resize using ResizeObserver with debounce
        let resizeTimeout: ReturnType<typeof setTimeout>;
        const resizeObserver = new ResizeObserver(() => {
            clearTimeout(resizeTimeout)
            resizeTimeout = setTimeout(() => {
                if (xtermRef.current) {
                    safeFit()
                }
            }, 100)
        })

        resizeObserver.observe(terminalRef.current)
        resizeObserverRef.current = resizeObserver

        return () => {
            console.log("Cleaning up terminal session")
            offPageFrozen();
            disposed = true;
            updateOutput()
            resumeSessionTargetRef.current = null
            sessionTargetIdRef.current = undefined
            setSessionTargets([])
            terminalStarted.current = false
            markTerminalClosed()
            clearTimeout(initialFitTimer);
            clearTimeout(connectTimer);
            if (admissionRetryTimer !== null) {
                clearTimeout(admissionRetryTimer)
                admissionRetryTimer = null
            }
            clearHeartbeatTimer();
            if (ws) {
                // Remove onclose handler to avoid triggering onClose navigate when unmounting component normally
                ws.onclose = null
                ws.close()
                ws = null
            }
            if (resizeObserverRef.current) {
                resizeObserverRef.current.disconnect()
            }
            clearTimeout(resizeTimeout)
            if (closeTimer !== null) clearTimeout(closeTimer)

            xtermRef.current = null
            term.dispose()
        }
    }, [assertCurrent, refreshTarget, connectionId, deviceId, orgId, command, onClose, t, markTerminalStarted, markTerminalClosed, updateOutput])

    const selectSessionTarget = useCallback((targetId: string) => {
        const resume = resumeSessionTargetRef.current
        resumeSessionTargetRef.current = null
        resume?.(targetId)
    }, [])

    const sendKey = (data: string) => {
        setExpanded(null)
        xtermRef.current?.input(data)
        xtermRef.current?.focus()
    }

    return (
        <div ref={host} className="relative h-full min-h-0 w-full overflow-hidden bg-[#1e1e1e]">
            <SessionTargetDialog targets={sessionTargets} onSelect={selectSessionTarget} />
            <div className="absolute flex overflow-hidden" style={{ top, bottom, left, right }}>
                <div className="terminal-column relative flex min-w-0 flex-1 flex-col overflow-hidden"
                    inert={covered} onKeyDown={event => {
                        if (event.key === 'Escape' && expanded) setExpanded(null)
                    }}>
                    <TerminalToolbar shell={terminalShell(command)} aiAvailable={aiAvailable}
                        completionEnabled={completionEnabled} showAgent={agentVisible}
                        agentAvailable={agentAvailable} orgId={orgId}
                        more={expanded === 'more'} onMore={open => setExpanded(open ? 'more' : null)}
                        showKeys={showKeys}
                        onKeys={() => {
                            setExpanded(null)
                            setShowKeys(value => !value)
                        }}
                        onModel={setCompletionModelId}
                        onCompletion={() => {
                            setExpanded(null)
                            invalidateCompletion()
                            setCompletionEnabled(!completionEnabled)
                            xtermRef.current?.focus()
                        }}
                        onAgent={() => {
                            setExpanded(null)
                            if (showAgent) closeAgent()
                            else {
                                invalidateCompletion()
                                setIncluded(true)
                                setAgentMounted(true)
                                setShowAgent(true)
                            }
                        }}
                        onSwitch={onClose}
                    />
                    <div className="relative min-h-0 flex-1 overflow-hidden" onPointerDown={() => setExpanded(null)}>
                        <div className="terminal-screen absolute inset-2 overflow-hidden" ref={terminalRef} />
                        {!isConnected && (
                            <div className="pointer-events-none absolute inset-0 flex items-center justify-center gap-2 text-white">
                                <Loader2 className="size-6 animate-spin" />
                                <span>{t('pages.deskTerminal.connecting')}</span>
                            </div>
                        )}
                    </div>
                    {isAlive && completionEnabled && ghost && (
                        <div className="flex h-11 shrink-0 items-center gap-2 border-t bg-card pl-2 text-xs text-card-foreground">
                            <AiAgentIcon className="size-3.5 shrink-0 text-primary" />
                            <span className="min-w-0 flex-1 truncate font-mono font-medium text-foreground" title={ghost.suffix}>
                                <span className="text-muted-foreground">{ghost.prefix}</span>
                                {ghost.suffix}
                            </span>
                            {ghost.note && <span className="terminal-wide max-w-[32%] truncate text-muted-foreground">{ghost.note}</span>}
                            {ghost.source === 'ai' && <AiGeneratedMark provenance={ghost.provenance} className="shrink-0" />}
                            <Button variant="ghost" className="h-11 shrink-0 gap-1 px-2 text-xs text-foreground"
                                onMouseDown={event => event.preventDefault()} onClick={acceptGhost}>
                                <CornerDownLeft />{t('pages.deskTerminal.completion.accept')}
                                <kbd className="terminal-wide rounded border px-1 text-muted-foreground">
                                    {t('pages.deskTerminal.completion.acceptHint')}
                                </kbd>
                            </Button>
                        </div>
                    )}
                    {isAlive && showKeys && <TerminalKeys open={expanded === 'ctrl'}
                        onOpenChange={open => setExpanded(open ? 'ctrl' : null)}
                        onInput={sendKey}
                        onTab={() => {
                            setExpanded(null)
                            if (!acceptGhost()) sendKey('\t')
                        }}
                        applicationCursor={() => !!xtermRef.current?.modes.applicationCursorKeysMode}
                    />}
                </div>
                {agentAvailable && agentMounted && profile && (
                    <TerminalAgentPanel compact={compact} open={agentVisible} onClose={closeAgent}>
                        <AiAgentWorkspace key={connectionId} deskId={connectionId}
                            stableDeviceId={deviceId ?? target?.connection?.device_id ?? ''}
                            featureProfile={profile} agentEnabled
                            terminal={{
                                visible: agentVisible,
                                targetId: sessionTargetIdRef.current,
                                available,
                                included,
                                toggle: () => setIncluded(value => !value),
                                output,
                            }}
                        />
                    </TerminalAgentPanel>
                )}
            </div>
        </div>
    )
}
