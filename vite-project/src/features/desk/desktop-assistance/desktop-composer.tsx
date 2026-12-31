import { useEffect, useRef, useState, type PointerEvent } from 'react';
import { createPortal } from 'react-dom';
import { useTranslation } from 'react-i18next';
import { ChevronDown, Maximize2, Mic, MicOff, Monitor, OctagonX, Pause, Play, Scan, Square, Volume2, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '@/components/ui/dialog';
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu';
import type { AgentDesktop } from './use-desktop-control';
import type { AgentDesktopState } from './use-agent-desktop';
import { focusRegionFromOverlayDrag, type DesktopAssistanceFocusRegion } from './annotation-state';
import type { FramePreview } from './use-desktop-frame';

function FocusBox({ focus }: { focus?: DesktopAssistanceFocusRegion | null }) {
    return focus && <span className="pointer-events-none absolute border-2 border-primary bg-primary/10 ring-1 ring-background"
        style={{ top: focus.y / 10 + '%', left: focus.x / 10 + '%', width: focus.width / 10 + '%', height: focus.height / 10 + '%' }} />;
}

function FrameAttachment({ preview, frame }: { preview: FramePreview; frame: AgentDesktopState['frame'] }) {
    const { t } = useTranslation();
    const [url, setUrl] = useState('');
    const [focus, setFocus] = useState(preview.focus);
    const start = useRef<{ x: number; y: number } | null>(null);
    useEffect(() => {
        const objectUrl = URL.createObjectURL(preview.image.blob);
        setUrl(objectUrl);
        return () => URL.revokeObjectURL(objectUrl);
    }, [preview.image.blob]);
    const draw = (event: PointerEvent<HTMLDivElement>) => {
        if (!start.current) return;
        const rect = event.currentTarget.getBoundingClientRect();
        const region = focusRegionFromOverlayDrag(start.current, { x: event.clientX, y: event.clientY },
            { offsetX: rect.x, offsetY: rect.y, width: rect.width, height: rect.height });
        setFocus(region ?? undefined);
    };
    const cancel = () => {
        if (!preview.focus) frame.invalidate();
        else {
            setFocus(preview.focus);
            frame.setPreview({ ...preview, selecting: false });
        }
    };
    return <div className="flex items-center gap-2 text-xs">
        <button type="button" className="relative shrink-0 overflow-hidden rounded border"
            onClick={() => frame.setPreview({ ...preview, selecting: true })}>
            {url && <img src={url} className="max-h-16 max-w-28" draggable={false} alt={t('pages.desktopAssist.capture')} />}
            <FocusBox focus={preview.focus} />
        </button>
        <span className="text-muted-foreground">{t('pages.desktopAssist.frameNotice')}</span>
        <Button type="button" variant="ghost" size="icon" className="ml-auto size-7 shrink-0"
            aria-label={t('pages.desktopAssist.removeFrame')} onClick={frame.invalidate}><X className="size-4" /></Button>
        <Dialog open={preview.selecting} onOpenChange={open => { if (!open) cancel(); }}>
            <DialogContent className="max-w-[min(96vw,90rem)]">
                <DialogTitle>{t('pages.desktopAssist.circleToAsk')}</DialogTitle>
                <DialogDescription>{t('pages.desktopAssist.selectRegion')}</DialogDescription>
                <div className="relative mx-auto w-fit max-w-full cursor-crosshair touch-none select-none"
                    data-testid="agent-focus-image" onPointerDown={event => {
                        if (!event.isPrimary || event.button !== 0) return;
                        event.preventDefault();
                        event.stopPropagation();
                        event.currentTarget.setPointerCapture(event.pointerId);
                        start.current = { x: event.clientX, y: event.clientY };
                    }} onPointerMove={draw} onPointerUp={event => { draw(event); start.current = null; }}
                    onPointerCancel={() => { start.current = null; setFocus(preview.focus); }}>
                    {url && <img src={url} draggable={false} className="block max-h-[65vh] max-w-full" alt={t('pages.desktopAssist.capture')} />}
                    <FocusBox focus={focus} />
                </div>
                <div className="flex justify-end gap-2">
                    <Button type="button" variant="ghost" onClick={cancel}>{t('pages.desktopAssist.cancel')}</Button>
                    <Button type="button" disabled={!focus} onClick={() => frame.setPreview({ ...preview, focus, selecting: false })}>
                        {t('pages.desktopAssist.useRegion')}
                    </Button>
                </div>
            </DialogContent>
        </Dialog>
    </div>;
}

function PauseButton({ state }: { state: AgentDesktopState }) {
    const { t } = useTranslation();
    const paused = state.control?.paused;
    const label = t(paused ? 'pages.desktopAssist.resumeAi' : 'pages.desktopAssist.pauseAi');
    return <Button type="button" variant="ghost" size="icon" className="size-7" title={label} aria-label={label}
        disabled={!state.control || state.pending || state.unconfirmed} onClick={() => state.command(paused ? 'resume' : 'pause')}>
        {paused ? <Play className="size-4" /> : <Pause className="size-4" />}
    </Button>;
}

export function DesktopSafetyControls({ desktop, state }: { desktop: AgentDesktop; state: AgentDesktopState }) {
    const { t } = useTranslation();
    if (!desktop.controls.current) return null;
    const capsule = desktop.minimized && desktop.open;
    return createPortal(<div data-file-drop-ignore className="absolute right-3 top-14 z-40 flex max-w-[90%] items-center gap-1 rounded-full border bg-background/95 px-2 py-1 text-xs shadow"
        onPointerDown={event => event.stopPropagation()} onPointerUp={event => event.stopPropagation()}>
        {capsule && <>
            <span className="px-1">{t(state.control?.paused ? 'pages.desktopAssist.capsulePaused'
                : state.running ? 'pages.desktopAssist.capsuleRunning' : 'pages.desktopAssist.capsuleIdle')}</span>
            <PauseButton state={state} />
            <Button type="button" variant="ghost" size="icon" className="size-7" aria-label={t('pages.desktopAssist.expand')}
                onClick={desktop.onExpand}><Maximize2 className="size-4" /></Button>
        </>}
        {state.unconfirmed && <span role="alert" className="text-destructive">{t('pages.desktopAssist.unconfirmed')}</span>}
        <Button type="button" size="sm" variant="ghost" className="h-7 gap-1 px-1.5 text-destructive"
            title={t('pages.desktopAssist.eStopHint')} onClick={() => state.command('emergency_stop')}>
            <OctagonX className="size-4" />{t('pages.desktopAssist.emergency')}
        </Button>
    </div>, desktop.controls.current);
}

export function DesktopComposer({ desktop, state, deviceScreenshot, disabled, steering, busy, replaceScreenshot }: {
    desktop: AgentDesktop;
    state: AgentDesktopState;
    deviceScreenshot: boolean;
    disabled: boolean;
    steering: boolean;
    busy: boolean;
    replaceScreenshot: () => void;
}) {
    const { t } = useTranslation();
    const { caps, frame, speech, control } = state;
    const [replace, setReplace] = useState<boolean>();
    const canTake = state.active && !disabled && !frame.capturing && !state.uploading && caps?.vision_available && desktop.videoReady;
    const capture = (region: boolean) => {
        if (deviceScreenshot) setReplace(region);
        else void frame.take(region);
    };
    return <div className="space-y-1.5">
        <div className="flex flex-wrap items-center gap-1">
            <DropdownMenu>
                <DropdownMenuTrigger asChild>
                    <Button type="button" size="sm" variant="outline" className="h-7 gap-1 px-2 text-xs" disabled={!control || state.pending}>
                        {control ? t(control.execution_scope === 'explain_only' ? 'pages.desktopAssist.scopeExplainOnly' : 'pages.desktopAssist.scopeExecutable')
                            : t('pages.desktopAssist.scope')}
                        <ChevronDown className="size-3" />
                    </Button>
                </DropdownMenuTrigger>
                <DropdownMenuContent>
                    {(['executable', 'explain_only'] as const).map(scope =>
                        <DropdownMenuItem key={scope} disabled={control?.execution_scope === scope}
                            onSelect={() => state.command('set_scope', scope)}>
                            {t(scope === 'explain_only' ? 'pages.desktopAssist.scopeExplainOnly' : 'pages.desktopAssist.scopeExecutable')}
                        </DropdownMenuItem>)}
                    <p className="max-w-56 px-2 py-1.5 text-xs text-muted-foreground">{t('pages.desktopAssist.limits')}</p>
                </DropdownMenuContent>
            </DropdownMenu>
            <Button type="button" variant="ghost" size="sm" className="h-7 gap-1 px-2 text-xs"
                disabled={!canTake} onClick={() => capture(false)}><Monitor className="size-4" />{t('pages.desktopAssist.capture')}</Button>
            <Button type="button" variant="ghost" size="icon" className="size-7" disabled={!canTake}
                title={t('pages.desktopAssist.circleToAsk')} aria-label={t('pages.desktopAssist.circleToAsk')}
                onClick={() => capture(true)}><Scan className="size-4" /></Button>
            {caps?.asr_available && <Button type="button" variant="ghost" size="icon" className="size-7"
                aria-pressed={speech.recording} disabled={desktop.remoteMicActive || !state.active || disabled}
                aria-label={t('pages.desktopAssist.dictation')} title={t(desktop.remoteMicActive ? 'pages.desktopAssist.remoteMicConflict' : 'pages.desktopAssist.dictation')}
                onClick={() => void speech.toggleMic()}>
                {speech.recording || speech.transcribing ? <MicOff className="size-4 text-destructive" /> : <Mic className="size-4" />}
            </Button>}
            {caps?.tts_available && <Button type="button" variant="ghost" size="icon" className="size-7" disabled={!state.active}
                aria-pressed={speech.reading} aria-label={t('pages.desktopAssist.autoRead')} title={t('pages.desktopAssist.autoRead')}
                onClick={() => { if (speech.reading) speech.stopPlayback(); speech.setReading(!speech.reading); }}>
                <Volume2 className={speech.reading ? 'size-4 text-primary' : 'size-4'} />
            </Button>}
            {speech.playing && <Button type="button" variant="ghost" size="icon" className="size-7"
                aria-label={t('pages.desktopAssist.stopRead')} onClick={speech.stopPlayback}><Square className="size-4" /></Button>}
            <PauseButton state={state} />
        </div>
        {replace !== undefined && deviceScreenshot && <div role="alert" className="flex items-center gap-2 text-xs">
            {t('pages.desktopAssist.replaceScreenshot')}
            <Button type="button" size="sm" variant="outline" disabled={!canTake}
                onClick={() => { replaceScreenshot(); void frame.take(replace); setReplace(undefined); }}>
                {t('pages.desktopAssist.replace')}
            </Button>
            <Button type="button" size="sm" variant="ghost" onClick={() => setReplace(undefined)}>{t('pages.desktopAssist.cancel')}</Button>
        </div>}
        {caps?.annotations_supported && <Button type="button" size="sm" variant={frame.annotationsOn ? 'secondary' : 'ghost'}
            aria-pressed={frame.annotationsOn} className="h-6 px-2 text-xs"
            onClick={() => frame.setAnnotationsOn(!frame.annotationsOn)}>
            {t('pages.desktopAssist.annotations')}
        </Button>}
        {frame.expired && <div role="alert" className="flex items-center gap-1 text-xs">
            {t('pages.desktopAssist.frameExpired')}
            <Button type="button" variant="ghost" size="sm" onClick={frame.invalidate}>
                {t('pages.desktopAssist.removeFrame')}
            </Button>
        </div>}
        {frame.preview && <FrameAttachment key={frame.preview.id} preview={frame.preview} frame={frame} />}
        {frame.preview && (steering || busy) && <p className="text-xs text-muted-foreground">
            {t(steering ? 'pages.desktopAssist.queueOnly' : 'pages.desktopAssist.queueExpiry')}
        </p>}
        {state.uploading && <p role="status" className="text-xs">{t('pages.desktopAssist.uploading')}</p>}
        {state.notice && <p role="status" className="text-xs">{state.notice}</p>}
        {state.error && <p role="alert" className="text-xs text-destructive">{state.error}</p>}
    </div>;
}
