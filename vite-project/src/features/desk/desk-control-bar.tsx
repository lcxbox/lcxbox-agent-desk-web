import { MobileDeskControls } from "./mobile-desk-controls"
import type { useMobileDeskInteraction } from "./use-mobile-desk-interaction"
import { AiAgentIcon } from "@/components/ai-agent-icon"
import { useEffect, useRef, useState } from "react"
import type { useDraggableControlBar } from './use-draggable-control-bar'
import { TOOLBAR_EDGES } from './toolbar-layout'
import { ToolbarScrollArea } from './toolbar-scroll-area'
import type {
    PointerEvent as ReactPointerEvent,
    RefObject,
} from "react"
import { useTranslation } from "react-i18next"
import {
    Activity,
    Clipboard,
    ClipboardX,
    Keyboard,
    Info,
    Loader2,
    Lock,
    Maximize,
    Menu,
    Mic,
    MicOff,
    Minimize,
    MousePointer2,
    PenTool,
    Power,
    Settings,
    ShieldCheck,
    ShieldOff,
    TerminalSquare,
    Volume2,
    VolumeX,
    XSquare,
} from "lucide-react"

import { Button } from "@/components/ui/button"
import {
    Dialog,
    DialogContent,
    DialogDescription,
    DialogHeader,
    DialogTitle,
} from "@/components/ui/dialog"
import type { OperationSystemEnum } from "@/services/types"
import {
    DropdownMenu,
    DropdownMenuContent,
    DropdownMenuItem,
    DropdownMenuLabel,
    DropdownMenuSeparator,
    DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import {
    Popover,
    PopoverContent,
    PopoverTrigger,
} from "@/components/ui/popover"
import { Slider } from "@/components/ui/slider"
import {
    Tooltip,
    TooltipContent,
    TooltipTrigger,
} from "@/components/ui/tooltip"
import type { RestrictedSession } from "./restricted-session"
import type { useDeskInput } from "./use-desk-input"
import {
    microphoneErrorTranslationKeys,
    type useDeskMicrophone,
} from "./use-desk-microphone"
import type { useDeskWhiteboard } from "./use-desk-whiteboard"
import { getKeyboardShortcuts } from "./keyboard-shortcuts"
import type { DesktopControllerPlatform } from "./keyboard-mapping"

type DeskControlBarProps = {
    toolbar?: ReturnType<typeof useDraggableControlBar>
    connectionAvailable?: boolean
    mobileInteraction?: ReturnType<typeof useMobileDeskInteraction>
    onToggleAgent?: () => void
    onOpenTerminal?: () => void
    agentOpen?: boolean
    audioVolume: number
    clipboardEnabled: boolean
    controlBarRef: RefObject<HTMLDivElement | null>
    hasControl: boolean
    isDragging: boolean
    isFullscreen: boolean
    isMuted: boolean
    isPrivateScreen: boolean
    isPrivateScreenPending: boolean
    isPrivateScreenSupported: boolean
    isWaitingApproval: boolean
    keyboardLockSupported: boolean
    microphone: ReturnType<typeof useDeskMicrophone>
    onChangeVolume: (value: number) => void
    onDisconnect: () => void
    onDragStart: (event: ReactPointerEvent) => void
    onOpenSettings: () => void
    onRequestControl: () => void
    onSendKeyboardEvents: ReturnType<typeof useDeskInput>["sendKeyboardEvents"]
    onToggleClipboard: () => void
    onToggleFullscreen: () => void
    onTogglePrivateScreen: () => void
    operationSystem?: OperationSystemEnum
    restricted: RestrictedSession
    setShowStats: (show: boolean) => void
    showStats: boolean
    macKeyboardMappingController?: DesktopControllerPlatform
    whiteboard: ReturnType<typeof useDeskWhiteboard>
}

export function DeskControlBar({
    toolbar,
    connectionAvailable = true,
    mobileInteraction,
    onToggleAgent,
    onOpenTerminal,
    agentOpen,
    audioVolume,
    clipboardEnabled,
    controlBarRef,
    hasControl,
    isDragging,
    isFullscreen,
    isMuted,
    isPrivateScreen,
    isPrivateScreenPending,
    isPrivateScreenSupported,
    isWaitingApproval,
    keyboardLockSupported,
    microphone,
    onChangeVolume,
    onDisconnect,
    onDragStart,
    onOpenSettings,
    onRequestControl,
    onSendKeyboardEvents,
    onToggleClipboard,
    onToggleFullscreen,
    onTogglePrivateScreen,
    operationSystem,
    restricted,
    setShowStats,
    showStats,
    macKeyboardMappingController,
    whiteboard,
}: DeskControlBarProps) {
    const { t } = useTranslation()
    const [isHovered, setIsHovered] = useState(false)
    const [hoverSuppressed, setHoverSuppressed] = useState(false)
    const [contentFocused, setContentFocused] = useState(false)
    const [positionMenu, setPositionMenu] = useState(false)
    const longPress = useRef<ReturnType<typeof setTimeout> | null>(null)
    useEffect(() => () => { if (longPress.current) clearTimeout(longPress.current) }, [])
    const pressPoint = useRef({ x: 0, y: 0 })
    const [isMenuOpen, setIsMenuOpen] = useState(false)
    const [isKeyboardMappingOpen, setIsKeyboardMappingOpen] = useState(false)
    const isExpanded = !!toolbar?.edge || !!toolbar?.preferences.expanded || isHovered && !hoverSuppressed || contentFocused || isMenuOpen || positionMenu
    const clearLongPress = () => { if (longPress.current) clearTimeout(longPress.current); longPress.current = null }
    const openPositionMenu = () => { clearLongPress(); toolbar?.cancel(); setPositionMenu(true) }
    const menuSide = toolbar?.edge === 'top' ? 'bottom' : toolbar?.edge === 'left' ? 'right' : toolbar?.edge === 'right' ? 'left' : 'top'
    const keyboardMappingVariables = macKeyboardMappingController === "Linux"
        ? {
            controller: t("pages.desk.keyboardMapping.controller.linux"),
            systemKey: "Super",
        }
        : {
            controller: t("pages.desk.keyboardMapping.controller.windows"),
            systemKey: "Win",
        }

    return (
        <div
            className="controlBar"
            data-edge={toolbar?.edge ?? 'floating'}
            data-dragging={isDragging || toolbar?.isInteracting || toolbar?.isSettling || undefined}
            style={toolbar?.controlBarStyle}
            onPointerDownCapture={() => mobileInteraction?.change(model => model.cancel(true))}
            onMouseEnter={() => setIsHovered(true)}
            onMouseLeave={() => { setIsHovered(false); setHoverSuppressed(false) }}
            ref={controlBarRef}
        >
            <button
                type="button"
                aria-label={t(toolbar?.edge ? 'pages.desk.toolbarLayout.handle' : 'pages.desk.mobile.toolbar')}
                aria-haspopup={toolbar?.edge ? 'menu' : undefined}
                aria-expanded={toolbar?.edge ? positionMenu : isExpanded}
                className="controlBarDragHandle"
                onPointerDown={event => {
                    onDragStart(event)
                    if (event.button !== 0) return
                    pressPoint.current = { x: event.clientX, y: event.clientY }
                    clearLongPress()
                    if (event.pointerType === 'touch') {
                        const target = event.currentTarget
                        longPress.current = setTimeout(() => { target.dataset.wasDragged = 'true'; openPositionMenu() }, 500)
                    }
                }}
                onPointerMove={event => { if (Math.hypot(event.clientX - pressPoint.current.x, event.clientY - pressPoint.current.y) >= 8) clearLongPress() }}
                onPointerUp={clearLongPress}
                onPointerCancel={clearLongPress}
                onContextMenu={event => { event.preventDefault(); openPositionMenu() }}
                onKeyDown={event => { if (event.key === 'ContextMenu' || event.shiftKey && event.key === 'F10') { event.preventDefault(); openPositionMenu() } }}
                onClick={event => {
                    if (event.currentTarget.dataset.wasDragged) {
                        delete event.currentTarget.dataset.wasDragged;
                    } else if (toolbar?.edge) openPositionMenu();
                    else if (toolbar) { toolbar.setExpanded(!isExpanded); setIsHovered(false); setHoverSuppressed(isExpanded) }
                    else setIsHovered(hovered => !hovered);
                }}
            >
                <Menu className="h-5 w-5" />
            </button>
            {toolbar && <DropdownMenu open={positionMenu} onOpenChange={setPositionMenu}>
                <DropdownMenuTrigger asChild><button type="button" className="toolbarMenuAnchor" tabIndex={-1} aria-hidden="true" /></DropdownMenuTrigger>
                <DropdownMenuContent side={menuSide} onCloseAutoFocus={event => {
                    event.preventDefault();
                    controlBarRef.current?.querySelector<HTMLButtonElement>('.controlBarDragHandle')?.focus();
                }}>
                    <DropdownMenuItem onSelect={toolbar.float}>{t('pages.desk.toolbarLayout.floating')}</DropdownMenuItem>
                    {TOOLBAR_EDGES.map(edge => <DropdownMenuItem key={edge} onSelect={() => toolbar.setPlacement({ kind: 'docked', edge, along: .5 })}>
                        {t(`pages.desk.toolbarLayout.${edge}`)}
                    </DropdownMenuItem>)}
                    <DropdownMenuSeparator />
                    <DropdownMenuItem onSelect={onToggleFullscreen}>{t(isFullscreen ? 'pages.desk.exitFullscreen' : 'pages.desk.fullscreen')}</DropdownMenuItem>
                    <DropdownMenuItem onSelect={onDisconnect}>{t('pages.desk.toolbarLayout.leave')}</DropdownMenuItem>
                </DropdownMenuContent>
            </DropdownMenu>}
            <ToolbarScrollArea
                expanded={isExpanded}
                vertical={toolbar?.vertical ?? false}
                onBlur={(event) => {
                    if (!controlBarRef.current?.contains(event.relatedTarget as Node)) {
                        setContentFocused(false)
                    }
                }}
                onFocus={() => setContentFocused(true)}
            >
                    {mobileInteraction && <MobileDeskControls side={menuSide} interaction={mobileInteraction} onOpenChange={setIsMenuOpen} />}
                    {onToggleAgent && (
                        <Tooltip>
                            <TooltipTrigger asChild>
                                <Button className={`controlButton ${agentOpen ? "bg-white/20" : ""}`} variant="ghost"
                                    onClick={onToggleAgent} aria-pressed={!!agentOpen}
                                    aria-label={t("pages.deskDashboard.aiAgent")}>
                                    <AiAgentIcon />
                                </Button>
                            </TooltipTrigger>
                            <TooltipContent side={menuSide}>{t("pages.deskDashboard.aiAgent")}</TooltipContent>
                        </Tooltip>
                    )}
                    {onOpenTerminal && (
                        <Tooltip>
                            <TooltipTrigger asChild>
                                <Button className="controlButton" variant="ghost"
                                    onClick={onOpenTerminal}
                                    aria-label={t("pages.deskDashboard.terminal")}>
                                    <TerminalSquare />
                                </Button>
                            </TooltipTrigger>
                            <TooltipContent side={menuSide}>{t("pages.deskDashboard.terminal")}</TooltipContent>
                        </Tooltip>
                    )}
                    {restricted.isRestricted && (
                        <Tooltip>
                            <TooltipTrigger asChild>
                                <span
                                    aria-label={t("pages.desk.restricted.indicator")}
                                    className="controlButton flex cursor-default items-center justify-center text-amber-400"
                                >
                                    <Lock />
                                </span>
                            </TooltipTrigger>
                            <TooltipContent side={menuSide}>
                                <p>{t("pages.desk.restricted.indicator")}</p>
                            </TooltipContent>
                        </Tooltip>
                    )}

                    {restricted.capabilityVisible("allow_remote_control") && (
                        <Tooltip>
                            <TooltipTrigger asChild>
                                <Button
                                    className="controlButton"
                                    disabled={isWaitingApproval || !connectionAvailable}
                                    onClick={onRequestControl}
                                    variant="ghost"
                                >
                                    {isWaitingApproval
                                        ? <Loader2 className="animate-spin" />
                                        : hasControl ? <XSquare /> : <MousePointer2 />}
                                </Button>
                            </TooltipTrigger>
                            <TooltipContent side={menuSide}>
                                <p>
                                    {isWaitingApproval
                                        ? t("pages.desk.waitingPermission")
                                        : hasControl
                                            ? t("pages.desk.exitControl")
                                            : t("pages.desk.requestControl")}
                                </p>
                            </TooltipContent>
                        </Tooltip>
                    )}

                    <Tooltip>
                        <TooltipTrigger asChild>
                            <Button
                                className="controlButton"
                                aria-label={isFullscreen ? t("pages.desk.exitFullscreen") : t("pages.desk.fullscreen")}
                                onClick={onToggleFullscreen}
                                variant="ghost"
                            >
                                {isFullscreen ? <Minimize /> : <Maximize />}
                            </Button>
                        </TooltipTrigger>
                        <TooltipContent side={menuSide}>
                            <p>{isFullscreen ? t("pages.desk.exitFullscreen") : t("pages.desk.fullscreen")}</p>
                        </TooltipContent>
                    </Tooltip>

                    {restricted.ownerPlaneVisible && (
                        <Tooltip>
                            <TooltipTrigger asChild>
                                <Button
                                    className="controlButton"
                                    onClick={onOpenSettings}
                                    variant="ghost"
                                >
                                    <Settings />
                                </Button>
                            </TooltipTrigger>
                            <TooltipContent side={menuSide}>
                                <p>{t("pages.desk.settings")}</p>
                            </TooltipContent>
                        </Tooltip>
                    )}

                    <Tooltip>
                        <TooltipTrigger asChild>
                            <Button
                                className={`controlButton ${showStats ? "bg-white/20" : ""}`}
                                onClick={() => setShowStats(!showStats)}
                                variant="ghost"
                            >
                                <Activity />
                            </Button>
                        </TooltipTrigger>
                        <TooltipContent side={menuSide}>
                            <p>{showStats ? t("pages.desk.hideStats") : t("pages.desk.showStats")}</p>
                        </TooltipContent>
                    </Tooltip>

                    {hasControl
                        && isPrivateScreenSupported
                        && restricted.capabilityVisible("allow_private_screen") && (
                        <Tooltip>
                            <TooltipTrigger asChild>
                                <Button
                                    className={`controlButton ${isPrivateScreen ? "bg-white/20 text-green-400" : ""}`}
                                    disabled={isPrivateScreenPending}
                                    aria-busy={isPrivateScreenPending || undefined}
                                    onClick={onTogglePrivateScreen}
                                    variant="ghost"
                                >
                                    {isPrivateScreenPending
                                        ? <Loader2 className="animate-spin" />
                                        : isPrivateScreen ? <ShieldCheck /> : <ShieldOff />}
                                </Button>
                            </TooltipTrigger>
                            <TooltipContent side={menuSide}>
                                <p>{isPrivateScreenPending
                                    ? t("pages.desk.updatingPrivateScreen")
                                    : isPrivateScreen
                                        ? t("pages.desk.disablePrivateScreen")
                                        : t("pages.desk.enablePrivateScreen")}</p>
                            </TooltipContent>
                        </Tooltip>
                    )}

                    {hasControl && restricted.capabilityVisible("allow_clipboard_sync") && (
                        <Tooltip>
                            <TooltipTrigger asChild>
                                <Button
                                    className={`controlButton ${clipboardEnabled ? "bg-white/20 text-blue-400" : "text-white/50"}`}
                                    onClick={(event) => {
                                        event.preventDefault()
                                        onToggleClipboard()
                                    }}
                                    variant="ghost"
                                >
                                    {clipboardEnabled ? <Clipboard /> : <ClipboardX />}
                                </Button>
                            </TooltipTrigger>
                            <TooltipContent side={menuSide}>
                                <p>
                                    {clipboardEnabled
                                        ? t("pages.desk.disableClipboardSync")
                                        : t("pages.desk.enableClipboardSync")}
                                    {!window.isSecureContext
                                        ? ` ${t("pages.desk.clipboardHttpsRequired")}`
                                        : ""}
                                </p>
                            </TooltipContent>
                        </Tooltip>
                    )}

                    {hasControl && (
                        <DropdownMenu>
                            <Tooltip>
                                <TooltipTrigger asChild>
                                    <DropdownMenuTrigger asChild>
                                        <Button className="controlButton" variant="ghost">
                                            <Keyboard />
                                        </Button>
                                    </DropdownMenuTrigger>
                                </TooltipTrigger>
                                <TooltipContent side={menuSide}>
                                    <p>{t("pages.desk.shortcuts")}</p>
                                </TooltipContent>
                            </Tooltip>
                            <DropdownMenuContent
                                side={menuSide}
                                align="end"
                                className="w-64 border-border bg-popover/95 backdrop-blur-md"
                            >
                                {operationSystem === "Linux" && (
                                    <>
                                        <DropdownMenuLabel className="whitespace-normal text-xs font-normal text-muted-foreground">
                                            {t("pages.desk.shortcut.linuxSuperHint")}
                                        </DropdownMenuLabel>
                                        <DropdownMenuSeparator />
                                    </>
                                )}
                                {getKeyboardShortcuts(operationSystem, {
                                    includeEscape: !keyboardLockSupported,
                                }).map((shortcut) => (
                                    <DropdownMenuItem
                                        key={shortcut.id}
                                        onClick={() => onSendKeyboardEvents(shortcut.events)}
                                    >
                                        {t(shortcut.labelKey)}
                                    </DropdownMenuItem>
                                ))}
                                {macKeyboardMappingController && (
                                    <DropdownMenuItem
                                        className="mt-1 border-t border-border pt-2"
                                        onClick={() => setIsKeyboardMappingOpen(true)}
                                    >
                                        <Info className="mr-2 h-4 w-4" />
                                        {t("pages.desk.keyboardMapping.menu")}
                                    </DropdownMenuItem>
                                )}
                            </DropdownMenuContent>
                        </DropdownMenu>
                    )}

                    {restricted.capabilityVisible("allow_whiteboard") && (
                        <Tooltip>
                            <TooltipTrigger asChild>
                                <Button
                                    className={`controlButton ${whiteboard.isActive ? "text-yellow-400" : ""}`}
                                    disabled={!whiteboard.canActivate}
                                    onClick={whiteboard.toggleWhiteboard}
                                    variant="ghost"
                                >
                                    <PenTool />
                                </Button>
                            </TooltipTrigger>
                            <TooltipContent side={menuSide}>
                                <p>
                                    {whiteboard.canActivate
                                        ? whiteboard.isActive
                                            ? t("pages.desk.closeWhiteboard")
                                            : t("pages.desk.openWhiteboard")
                                        : t("pages.desk.whiteboardUnavailable")}
                                </p>
                            </TooltipContent>
                        </Tooltip>
                    )}

                    <Tooltip>
                        <TooltipTrigger asChild>
                            <Button
                                className={`controlButton ${microphone.isMicActive ? "text-green-400" : ""} ${microphone.micError ? "text-red-400" : ""}`}
                                onClick={microphone.toggleMicrophone}
                                variant="ghost"
                            >
                                {microphone.isMicActive ? <Mic /> : <MicOff />}
                            </Button>
                        </TooltipTrigger>
                        <TooltipContent side={menuSide}>
                            <p>
                                {microphone.micError
                                    ? t(microphoneErrorTranslationKeys[microphone.micError])
                                    : microphone.isMicActive
                                        ? t("pages.desk.stopMic")
                                        : t("pages.desk.startMic")}
                            </p>
                        </TooltipContent>
                    </Tooltip>

                    <Popover onOpenChange={setIsMenuOpen}>
                        <Tooltip>
                            <TooltipTrigger asChild>
                                <PopoverTrigger asChild>
                                    <Button className="controlButton" variant="ghost">
                                        {isMuted || audioVolume === 0 ? <VolumeX /> : <Volume2 />}
                                    </Button>
                                </PopoverTrigger>
                            </TooltipTrigger>
                            <TooltipContent side={menuSide}>
                                <p>{t("pages.desk.audio")}</p>
                            </TooltipContent>
                        </Tooltip>
                        <PopoverContent
                            align="center"
                            className="flex w-32 flex-col items-center gap-2 border-border bg-popover/95 px-3 py-4 backdrop-blur-md"
                            onOpenAutoFocus={(event) => event.preventDefault()}
                            side={menuSide}
                            sideOffset={16}
                        >
                            <Slider
                                className="w-full"
                                max={100}
                                min={0}
                                onValueChange={(values) => onChangeVolume(values[0])}
                                step={1}
                                value={[audioVolume]}
                            />
                        </PopoverContent>
                    </Popover>

                    <div className="mx-1 h-6 w-px bg-white/20" />

                    <Tooltip>
                        <TooltipTrigger asChild>
                            <Button
                                className="controlButton text-red-500 hover:bg-red-500/20 hover:text-red-400"
                                onClick={onDisconnect}
                                variant="ghost"
                            >
                                <Power />
                            </Button>
                        </TooltipTrigger>
                        <TooltipContent side={menuSide}>
                            <p>{t("pages.desk.disconnect")}</p>
                        </TooltipContent>
                    </Tooltip>
            </ToolbarScrollArea>
            <Dialog open={isKeyboardMappingOpen} onOpenChange={setIsKeyboardMappingOpen}>
                <DialogContent className="sm:max-w-md">
                    <DialogHeader>
                        <DialogTitle>
                            {t("pages.desk.keyboardMapping.title", keyboardMappingVariables)}
                        </DialogTitle>
                        <DialogDescription>
                            {t("pages.desk.keyboardMapping.description", keyboardMappingVariables)}
                        </DialogDescription>
                    </DialogHeader>
                    <div className="space-y-2 text-sm">
                        {[
                            "leftCtrl",
                            "rightCtrl",
                            "alt",
                            "shift",
                            "capsLock",
                            "systemKey",
                        ].map((key) => (
                            <div
                                className="rounded-md border border-border/60 bg-muted/40 px-3 py-2"
                                key={key}
                            >
                                {t(`pages.desk.keyboardMapping.${key}`, keyboardMappingVariables)}
                            </div>
                        ))}
                    </div>
                    <p className="text-sm text-muted-foreground">
                        {t("pages.desk.keyboardMapping.examples")}
                    </p>
                    <p className="text-xs text-muted-foreground">
                        {macKeyboardMappingController === "Linux"
                            ? t("pages.desk.keyboardMapping.linuxSystemKeyNote")
                            : t("pages.desk.keyboardMapping.windowsSystemKeyNote")}
                    </p>
                </DialogContent>
            </Dialog>
        </div>
    )
}
