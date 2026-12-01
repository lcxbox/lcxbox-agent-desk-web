import { forwardRef, useEffect, useLayoutEffect, useRef, useState, type ComponentProps, type FormEvent, type RefObject } from 'react';
import { useTranslation } from 'react-i18next';
import { Eye, EyeOff, KeyRound } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { Textarea } from '@/components/ui/textarea';
import { cn } from '@/lib/utils';
import { MAX_SECRETS_PER_INPUT, splitSecretText, validSecretValue } from '@/lib/agent-secret-text';
import { getAgentDataSettings } from './agent-data-api';

let availability: { at: number; value: Promise<boolean> } | null = null;

/** Whether the host can store owner secrets; read once a minute at most. */
export function useAgentSecretsAvailable(): boolean {
    const [available, setAvailable] = useState(false);
    useEffect(() => {
        let live = true;
        if (!availability || Date.now() - availability.at > 60_000) {
            availability = { at: Date.now(), value: getAgentDataSettings()
                .then(view => view.secrets_available === true, () => false) };
        }
        void availability.value.then(value => { if (live) setAvailable(value); });
        return () => { live = false; };
    }, []);
    return available;
}

/** Forget the cached availability (tests and settings changes). */
export function resetAgentSecretsAvailability() {
    availability = null;
}

const MIRRORED_STYLES = ['fontFamily', 'fontSize', 'fontWeight', 'fontStyle', 'letterSpacing', 'lineHeight',
    'paddingTop', 'paddingRight', 'paddingBottom', 'paddingLeft', 'textTransform', 'wordSpacing', 'textIndent',
    'tabSize', 'whiteSpace', 'overflowWrap', 'wordBreak'] as const;

/**
 * A textarea whose inserted-secret markers with a value are highlighted as
 * chips. A mirror of the text lies over the textarea with transparent glyphs,
 * so only the chip backgrounds show and editing stays native.
 */
export const SecretAwareTextarea = forwardRef<HTMLTextAreaElement, ComponentProps<typeof Textarea> & {
    secretKeys?: ReadonlySet<number>;
}>(({ secretKeys, onScroll, ...props }, ref) => {
    const field = useRef<HTMLTextAreaElement | null>(null);
    const mirror = useRef<HTMLDivElement | null>(null);
    const text = typeof props.value === 'string' ? props.value : '';
    const parts = secretKeys?.size ? splitSecretText(text) : [];
    const highlighted = parts.some(part => typeof part !== 'string' && secretKeys!.has(Number(part.secret.slice(2))));
    const sync = () => {
        const element = field.current;
        const overlay = mirror.current;
        if (!element || !overlay) return;
        const style = getComputedStyle(element);
        for (const name of MIRRORED_STYLES) overlay.style[name] = style[name];
        overlay.style.top = `${element.offsetTop + element.clientTop}px`;
        overlay.style.left = `${element.offsetLeft + element.clientLeft}px`;
        overlay.style.width = `${element.clientWidth}px`;
        overlay.style.height = `${element.clientHeight}px`;
        overlay.scrollTop = element.scrollTop;
        overlay.scrollLeft = element.scrollLeft;
    };
    useLayoutEffect(sync);
    useEffect(() => {
        const element = field.current;
        if (!highlighted || !element || typeof ResizeObserver === 'undefined') return;
        const observer = new ResizeObserver(sync);
        observer.observe(element);
        return () => observer.disconnect();
    }, [highlighted]);
    return <div className="relative">
        <Textarea {...props} ref={node => {
            field.current = node;
            if (typeof ref === 'function') ref(node);
            else if (ref) ref.current = node;
        }} onScroll={event => { sync(); onScroll?.(event); }} />
        {highlighted && <div ref={mirror} aria-hidden="true" data-testid="secret-highlights"
            className="pointer-events-none absolute overflow-hidden text-transparent">
            {parts.map((part, index) => typeof part === 'string' ? part
                : secretKeys!.has(Number(part.secret.slice(2)))
                    ? <span key={index} className="rounded bg-primary/15 ring-1 ring-primary/40">{part.text}</span>
                    : part.text)}
            {'​'}
        </div>}
    </div>;
});
SecretAwareTextarea.displayName = 'SecretAwareTextarea';

/** Insert `marker` over the current selection of `target`, or at the end. */
export function insertAtSelection(text: string, target: HTMLTextAreaElement | null, marker: string) {
    const start = Math.min(target?.selectionStart ?? text.length, text.length);
    const end = Math.max(start, Math.min(target?.selectionEnd ?? start, text.length));
    return { text: text.slice(0, start) + marker + text.slice(end), caret: start + marker.length };
}

/**
 * Opens a password field; confirming hands the value to `onInsert`, which
 * places the marker and returns the caret to restore in `target`.
 */
export function SecretInsertButton({ target, count, disabled, onInsert, className }: {
    target: RefObject<HTMLTextAreaElement | null>;
    count: number;
    disabled?: boolean;
    onInsert: (value: string) => number;
    className?: string;
}) {
    const { t } = useTranslation();
    const [open, setOpen] = useState(false);
    const [value, setValue] = useState('');
    const [visible, setVisible] = useState(false);
    const caret = useRef<number | null>(null);
    const label = t('pages.aiAgent.secrets.insert');
    const full = count >= MAX_SECRETS_PER_INPUT;
    const invalid = value !== '' && !validSecretValue(value);
    const close = (next: boolean) => {
        setOpen(next);
        if (!next) { setValue(''); setVisible(false); }
    };
    const submit = (event: FormEvent) => {
        event.preventDefault();
        event.stopPropagation();
        if (!validSecretValue(value) || full) return;
        caret.current = onInsert(value);
        close(false);
    };
    const VisibilityIcon = visible ? EyeOff : Eye;
    return <>
        <Button type="button" variant="ghost" size="icon" className={cn('h-11 w-11 shrink-0', className)}
            aria-label={label} title={label} disabled={disabled || full} onClick={() => { caret.current = null; setOpen(true); }}>
            <KeyRound className="h-4 w-4" aria-hidden="true" />
        </Button>
        <Dialog open={open} onOpenChange={close}>
            <DialogContent onCloseAutoFocus={event => {
                const element = target.current;
                if (caret.current === null || !element) return;
                event.preventDefault();
                element.focus();
                element.setSelectionRange(caret.current, caret.current);
            }}>
                <form className="grid gap-4" onSubmit={submit}>
                    <DialogHeader>
                        <DialogTitle>{label}</DialogTitle>
                        <DialogDescription>{t('pages.aiAgent.secrets.insertDescription')}</DialogDescription>
                    </DialogHeader>
                    <div className="flex items-center gap-2">
                        <Input type={visible ? 'text' : 'password'} autoFocus autoComplete="new-password" spellCheck={false}
                            aria-label={t('pages.aiAgent.secrets.value')} aria-invalid={invalid} value={value}
                            onChange={event => setValue(event.target.value)} />
                        <Button type="button" variant="ghost" size="icon" className="shrink-0"
                            aria-label={t(visible ? 'pages.aiAgent.secrets.hide' : 'pages.aiAgent.secrets.show')}
                            aria-pressed={visible} onClick={() => setVisible(current => !current)}>
                            <VisibilityIcon className="h-4 w-4" aria-hidden="true" />
                        </Button>
                    </div>
                    {invalid && <p role="alert" className="text-sm text-destructive">{t('pages.aiAgent.secrets.invalid')}</p>}
                    <DialogFooter>
                        <Button type="button" variant="outline" onClick={() => close(false)}>{t('pages.aiAgent.secrets.cancel')}</Button>
                        <Button type="submit" disabled={!validSecretValue(value)}>{t('pages.aiAgent.secrets.confirm')}</Button>
                    </DialogFooter>
                </form>
            </DialogContent>
        </Dialog>
    </>;
}
