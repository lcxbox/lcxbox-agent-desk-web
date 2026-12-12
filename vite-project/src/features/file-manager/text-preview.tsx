import { lazy, memo, useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Check, CodeXml, Copy, Eye, Search, WrapText } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { CodeBlock } from '@/components/code-block';
import { textPresentation } from './text-preview-data';

const FileCodeView = lazy(() => import('./file-code-view'));
const FileMarkdown = lazy(() => import('./file-markdown'));

const DataTable = memo(function DataTable({ rows }: { rows: string[][] }) {
    return <div className="min-h-0 flex-1 overflow-auto" tabIndex={0}>
        <table className="w-full border-separate border-spacing-0 text-left text-sm">
            <thead className="sticky top-0 bg-muted text-foreground">
                <tr>{rows[0].map((value, i) =>
                    <th key={i} scope="col" className="whitespace-pre border-b border-r px-3 py-2 font-medium last:border-r-0">{value}</th>)}</tr>
            </thead>
            <tbody>{rows.slice(1).map((row, index) =>
                <tr key={index} className="even:bg-muted/30 hover:bg-accent">
                    {row.map((value, i) =>
                        <td key={i} className="whitespace-pre border-b border-r px-3 py-2 align-top last:border-r-0">{value}</td>)}
                </tr>)}</tbody>
        </table>
    </div>;
});

export default function TextPreview({ name, text, searching, setSearching, showCopy = true }: {
    name: string;
    text: string;
    searching: boolean;
    showCopy?: boolean;
    setSearching(open: boolean): void;
}) {
    const { t } = useTranslation();
    const ext = name.toLowerCase().split('.').at(-1)!;
    const view = useMemo(() => textPresentation(ext, text), [ext, text]);
    const [source, setSource] = useState(false);
    const [wrap, setWrap] = useState(false);
    const [copy, setCopy] = useState<'idle' | 'copied' | 'failed'>('idle');
    const searchButton = useRef<HTMLButtonElement>(null);
    const wasSearching = useRef(false);
    useEffect(() => {
        if (copy === 'idle') return;
        const timeout = setTimeout(() => setCopy('idle'), 2000);
        return () => clearTimeout(timeout);
    }, [copy]);
    useEffect(() => {
        if (wasSearching.current && !searching) searchButton.current?.focus();
        wasSearching.current = searching;
    }, [searching]);

    if (view.kind === 'literal') return <CodeBlock text={text} expanded format="text" showCopy={showCopy} />;
    const code = source || view.kind === 'source' || view.kind === 'json';
    const findLabel = t('pages.fileManager.preview.find');
    const copyLabel = t(copy === 'copied' ? 'pages.aiAgent.codeBlock.copied' : 'pages.aiAgent.codeBlock.copy');
    const wrapLabel = t('pages.aiAgent.codeBlock.wrap');
    return <div className="flex h-full min-w-0 flex-col overflow-hidden rounded-lg border" onKeyDown={event => {
        if (code && (event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'f') {
            event.preventDefault();
            setSearching(true);
        }
    }}>
        <div className="flex flex-wrap items-center justify-between gap-1 border-b bg-muted/40 px-2 py-1.5">
            {view.kind !== 'source'
                ? <div className="flex gap-0.5 rounded-lg bg-muted p-0.5">
                    {[false, true].map(raw => <Button key={String(raw)} type="button" size="sm"
                        variant={raw === source ? 'outline' : 'ghost'} aria-pressed={raw === source}
                        className="h-7 gap-1 px-2 text-xs" onClick={() => {
                            if (raw !== source) {
                                setSearching(false);
                                setSource(raw);
                            }
                        }}>
                        {raw ? <CodeXml className="hidden sm:block" /> : <Eye className="hidden sm:block" />}
                        {t(raw ? 'pages.fileManager.preview.source' : 'pages.fileManager.preview.formatted')}
                    </Button>)}
                </div>
                : <span className="pl-2 font-mono text-xs uppercase tracking-wide text-muted-foreground">{ext}</span>}
            <div className="ml-auto flex items-center gap-0.5">
                {code && <>
                    <Button type="button" ref={searchButton} variant="ghost" size="icon" className="size-8" aria-label={findLabel}
                        title={findLabel} aria-pressed={searching} onClick={() => setSearching(!searching)}><Search /></Button>
                    <Button type="button" variant="ghost" size="icon" className="size-8 aria-pressed:bg-accent" aria-label={wrapLabel}
                        title={wrapLabel} aria-pressed={wrap} onClick={() => setWrap(!wrap)}><WrapText /></Button>
                </>}
                {showCopy && <Button type="button" variant="ghost" size="icon" className="size-8" aria-label={copyLabel} title={copyLabel}
                    onClick={async () => {
                        try { await navigator.clipboard.writeText(text); setCopy('copied'); }
                        catch { setCopy('failed'); }
                    }}>{copy === 'copied' ? <Check /> : <Copy />}</Button>}
            </div>
        </div>
        {copy !== 'idle' && <p role="status" className={copy === 'copied' ? 'sr-only' : 'px-3 py-1 text-xs text-destructive'}>
            {copy === 'copied' ? copyLabel : t('pages.aiAgent.codeBlock.copyFailed')}
        </p>}
        {!source && view.kind === 'markdown'
            ? <div className="min-h-0 flex-1 overflow-auto" tabIndex={0}><FileMarkdown text={text} /></div>
            : !source && view.kind === 'table'
                ? <DataTable rows={view.rows} />
                : <FileCodeView key={String(source)} ext={ext} text={!source && view.kind === 'json' ? view.formatted : text}
                    wrap={wrap} searching={searching} closeSearch={() => setSearching(false)} />}
    </div>;
}
