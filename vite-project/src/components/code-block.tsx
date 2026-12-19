import { useEffect, useMemo, useState } from 'react';
import { Check, Copy, WrapText } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import type { ReactNode } from 'react';
import { formatJson } from '@/lib/format-json';

function highlight(text: string, renderText: (value: string, index?: number) => ReactNode) {
    // Bound DOM size for large results. React escapes every token as text.
    if (text.length > 64 * 1024) return text;
    const tokens = /("(?:\\.|[^"\\])*"\s*:|"(?:\\.|[^"\\])*"|\b(?:true|false|null)\b|-?\b\d+(?:\.\d+)?(?:[eE][+-]?\d+)?\b)/g;
    return text.split(tokens).map((token, index) => {
        const color = token.startsWith('"') ? (token.trimEnd().endsWith(':')
            ? 'text-sky-700 dark:text-sky-300' : 'text-emerald-700 dark:text-emerald-300')
            : /^(true|false|null)$/.test(token) ? 'text-violet-700 dark:text-violet-300'
                : /^-?\d/.test(token) ? 'text-amber-700 dark:text-amber-300' : undefined;
        const shown = renderText(token, index);
        return color ? <span key={index} className={color}>{shown}</span> : shown;
    });
}

const plainText = (value: string) => value;

export function CodeBlock({ text, label, format = 'auto', testId, renderText = plainText, expanded = false, showCopy = true, headerActions }: {
    renderText?: (value: string, index?: number) => ReactNode;
    expanded?: boolean;
    showCopy?: boolean;
    headerActions?: ReactNode;
    text: string;
    label?: string;
    format?: 'auto' | 'text';
    testId?: string;
}) {
    const { t } = useTranslation();
    const [wrap, setWrap] = useState(false);
    const [copyState, setCopyState] = useState<'idle' | 'copied' | 'failed'>('idle');
    const json = useMemo(() => format === 'auto' ? formatJson(text) : null, [text, format]);
    const content = useMemo(() => json !== null ? highlight(json, renderText) : renderText(text), [json, text, renderText]);
    useEffect(() => {
        if (copyState === 'idle') return;
        const timer = setTimeout(() => setCopyState('idle'), 2000);
        return () => clearTimeout(timer);
    }, [copyState]);
    const copyLabel = t(`pages.aiAgent.codeBlock.${copyState === 'copied' ? 'copied' : 'copy'}`);
    const wrapLabel = t('pages.aiAgent.codeBlock.wrap');
    return <div className="min-w-0 overflow-hidden rounded-lg border border-border bg-muted/40 text-xs">
        <div className="flex min-w-0 items-center justify-between gap-2 border-b border-border bg-muted/60 px-3 py-1.5">
            <div className="flex min-w-0 items-center gap-2">
                {label && <span className="truncate font-medium" title={label}>{label}</span>}
                <span className="font-mono text-[10px] uppercase tracking-wide text-muted-foreground">{json !== null ? 'JSON' : t('pages.aiAgent.codeBlock.text')}</span>
            </div>
            <div className="flex shrink-0 items-center gap-1">
                {headerActions}
                <Button type="button" variant="ghost" size="icon" className="agent-detail-icon size-7" aria-label={wrapLabel} title={wrapLabel} aria-pressed={wrap} onClick={() => setWrap(!wrap)}><WrapText className="size-3.5" /></Button>
                {showCopy && <Button type="button" variant="ghost" size="icon" className="agent-detail-icon size-7" aria-label={copyLabel} title={copyLabel} onClick={async () => {
                    try { await navigator.clipboard.writeText(text); setCopyState('copied'); }
                    catch { setCopyState('failed'); }
                }}>{copyState === 'copied' ? <Check className="size-3.5" /> : <Copy className="size-3.5" />}</Button>}
            </div>
        </div>
        <pre data-testid={testId} tabIndex={0} aria-label={label} className={`agent-scrollbar m-0 ${expanded ? '' : 'max-h-80'} overflow-auto p-3 font-mono text-xs leading-relaxed focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring ${wrap ? 'whitespace-pre-wrap [overflow-wrap:anywhere]' : 'whitespace-pre [overflow-wrap:normal]'}`}><code>{content}</code></pre>
        {copyState !== 'idle' && <p role="status" className="px-3 pb-2 text-muted-foreground">{t(`pages.aiAgent.codeBlock.${copyState === 'copied' ? 'copied' : 'copyFailed'}`)}</p>}
    </div>;
}
