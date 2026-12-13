import { ArrowDown, ArrowLeft, ArrowRight, ArrowUp, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';

const arrows = [
    ['left', ArrowLeft, 'D'], ['up', ArrowUp, 'A'],
    ['down', ArrowDown, 'B'], ['right', ArrowRight, 'C'],
] as const;

type Props = {
    open: boolean;
    onOpenChange: (open: boolean) => void;
    onInput: (data: string) => void;
    onTab: () => void;
    applicationCursor: () => boolean;
};

export function TerminalKeys({ open, onOpenChange, onInput, onTab, applicationCursor }: Props) {
    const { t } = useTranslation();
    const keyStyle = 'h-11 min-w-11 flex-1 px-2 font-mono text-sm';
    return (
        <div className="terminal-keys relative shrink-0 border-t bg-card p-1 text-card-foreground"
            onMouseDown={event => event.preventDefault()}>
            {open && (
                <div role="group" aria-label={t('pages.deskTerminal.keys.ctrl')}
                    className="absolute inset-x-0 bottom-full z-20 grid max-h-[min(60cqh,20rem)] grid-cols-[repeat(auto-fit,minmax(2.75rem,1fr))] gap-1 overflow-y-auto overscroll-contain rounded-t-lg border bg-popover p-2 text-popover-foreground shadow-lg">
                    {Array.from('ABCDEFGHIJKLMNOPQRSTUVWXYZ', letter => (
                        <Button key={letter} variant="secondary" className={keyStyle + ' gap-0.5 px-1'}
                            aria-label={t('pages.deskTerminal.keys.combo', { letter })}
                            onClick={() => onInput(String.fromCharCode(letter.charCodeAt(0) - 64))}>
                            {letter}{(letter === 'J' || letter === 'M') && <span aria-hidden>↵</span>}
                        </Button>
                    ))}
                    <Button variant="ghost" className={keyStyle} onClick={() => onOpenChange(false)}
                        aria-label={t('pages.deskTerminal.keys.cancel')}><X /></Button>
                </div>
            )}
            <div className="flex w-full gap-1 overflow-x-auto overscroll-x-contain [scrollbar-width:none]">
                <Button className={keyStyle} variant={open ? 'default' : 'secondary'} aria-expanded={open}
                    onClick={() => onOpenChange(!open)}>{t('pages.deskTerminal.keys.ctrl')}</Button>
                <Button className={keyStyle + ' min-w-fit'} variant="secondary" onClick={() => onInput('\x03')}>
                    {t('pages.deskTerminal.keys.combo', { letter: 'C' })}
                </Button>
                <Button className={keyStyle} variant="secondary" onClick={() => onInput('\x1b')}>
                    {t('pages.deskTerminal.keys.esc')}
                </Button>
                <Button className={keyStyle} variant="secondary" onClick={onTab}>
                    {t('pages.deskTerminal.completion.acceptHint')}
                </Button>
                {arrows.map(([direction, Icon, suffix]) => (
                    <Button key={direction} className={keyStyle} variant="secondary"
                        aria-label={t('pages.deskTerminal.keys.' + direction)}
                        onClick={() => onInput('\x1b' + (applicationCursor() ? 'O' : '[') + suffix)}>
                        <Icon />
                    </Button>
                ))}
            </div>
        </div>
    );
}
