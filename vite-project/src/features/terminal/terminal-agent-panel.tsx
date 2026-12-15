import { useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { AiAgentIcon } from '@/components/ai-agent-icon';

export function TerminalAgentPanel({ open, compact, onClose, children }: {
    open: boolean;
    compact: boolean;
    onClose: () => void;
    children: ReactNode;
}) {
    const { t } = useTranslation();
    const [width, setWidth] = useState(480);
    const panel = useRef<HTMLElement>(null);
    const close = useRef<HTMLButtonElement>(null);
    const drag = useRef<{ x: number; width: number } | null>(null);
    useLayoutEffect(() => {
        if (open) close.current?.focus({ preventScroll: true });
    }, [open]);
    return (
        <section ref={panel} hidden={!open} inert={!open} aria-label={t('pages.deskTerminal.agent.title')}
            className={'flex-col overflow-hidden bg-background text-foreground ' + (compact
                ? 'absolute inset-0 z-30' : 'relative h-full max-w-[55%] shrink-0 border-l')}
            style={{ display: open ? 'flex' : 'none', width: compact ? undefined : width }}>
            {!compact && <div role="separator" aria-orientation="vertical"
                aria-label={t('pages.deskTerminal.agent.resizePanel')}
                className="absolute inset-y-0 left-0 z-20 w-1 cursor-col-resize touch-none hover:bg-primary/40"
                onPointerDown={event => {
                    if (event.button !== 0) return;
                    drag.current = { x: event.clientX, width: panel.current!.clientWidth };
                    event.currentTarget.setPointerCapture(event.pointerId);
                    event.preventDefault();
                }}
                onPointerMove={event => {
                    const start = drag.current;
                    if (start) setWidth(Math.max(320, Math.min(720, start.width + start.x - event.clientX)));
                }}
                onLostPointerCapture={() => { drag.current = null; }}
            />}
            <header className="flex shrink-0 items-center gap-2 border-b pl-3 pr-1">
                <AiAgentIcon className="size-4 text-primary" />
                <span className="mr-auto truncate font-medium">{t('pages.deskTerminal.agent.title')}</span>
                <Button ref={close} variant="ghost" size="icon" className="size-11 shrink-0"
                    aria-label={t('pages.deskTerminal.agent.close')} onClick={onClose}>
                    <X />
                </Button>
            </header>
            {children}
        </section>
    );
}
