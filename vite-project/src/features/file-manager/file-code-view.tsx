import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Compartment, EditorState } from '@codemirror/state';
import { EditorView, drawSelection, keymap, lineNumbers } from '@codemirror/view';
import { foldGutter, foldKeymap, syntaxHighlighting } from '@codemirror/language';
import { findNext, findPrevious, search, SearchQuery, setSearchQuery } from '@codemirror/search';
import { classHighlighter } from '@lezer/highlight';
import { ArrowDown, ArrowUp, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { fileLanguage } from './file-language';
import { MAX_HIGHLIGHT_LENGTH } from './text-preview-data';
import './file-code-view.css';

const language = new Compartment();
const wrapping = new Compartment();

export default function FileCodeView({ text, ext, wrap, searching, closeSearch }: {
    text: string;
    ext: string;
    wrap: boolean;
    searching: boolean;
    closeSearch: () => void;
}) {
    const { t } = useTranslation();
    const parent = useRef<HTMLDivElement>(null);
    const editor = useRef<EditorView | null>(null);
    const input = useRef<HTMLInputElement>(null);
    const [notFound, setNotFound] = useState(false);

    useEffect(() => {
        const view = new EditorView({
            parent: parent.current!,
            doc: text,
            extensions: [
                EditorState.readOnly.of(true),
                EditorView.editable.of(false),
                EditorView.contentAttributes.of({ tabindex: '0', 'aria-label': t('pages.fileManager.preview.source') }),
                EditorState.phrases.of({
                    'current match': t('pages.fileManager.preview.currentMatch'),
                    'on line': t('pages.fileManager.preview.onLine'),
                    'Fold line': t('pages.fileManager.preview.fold'),
                    'Unfold line': t('pages.fileManager.preview.unfold'),
                    'folded code': t('pages.fileManager.preview.folded'),
                    unfold: t('pages.fileManager.preview.unfold'),
                    'Folded lines': t('pages.fileManager.preview.folded'),
                    'Unfolded lines': t('pages.fileManager.preview.unfold'),
                    to: t('pages.fileManager.preview.to'),
                }),
                lineNumbers(), drawSelection(), search(), syntaxHighlighting(classHighlighter),
                language.of([]), wrapping.of([]),
            ],
        });
        editor.current = view;
        if (text.length <= MAX_HIGHLIGHT_LENGTH) {
            void fileLanguage(ext).then(extension => {
                if (editor.current !== view) return;
                view.dispatch({ effects: language.reconfigure([extension, foldGutter(), keymap.of(foldKeymap)]) });
            }).catch(() => { /* Keep the readable document if a language chunk is unavailable. */ });
        }
        return () => {
            editor.current = null;
            view.destroy();
        };
    }, [text, ext, t]);

    useEffect(() => {
        editor.current?.dispatch({ effects: wrapping.reconfigure(wrap ? EditorView.lineWrapping : []) });
    }, [wrap, text, ext, t]);

    useEffect(() => {
        setNotFound(false);
        if (searching) input.current?.focus();
    }, [searching]);

    function find(backwards = false, restart = false) {
        const view = editor.current;
        if (!view) return;
        const query = new SearchQuery({ search: input.current?.value ?? '', literal: true });
        if (restart) {
            view.dispatch({ selection: { anchor: 0 }, effects: setSearchQuery.of(query) });
            setNotFound(query.valid && !findNext(view));
        } else if (query.valid) {
            // A single match has no distinct previous or next occurrence.
            (backwards ? findPrevious : findNext)(view);
        }
    }

    return <>
        {searching && <div className="flex items-center gap-1 border-b p-2">
            <Input ref={input} className="h-8 min-w-0 flex-1" placeholder={t('pages.fileManager.preview.find')}
                aria-label={t('pages.fileManager.preview.find')} onChange={() => find(false, true)}
                onKeyDown={event => {
                    if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
                        event.preventDefault();
                        find(event.shiftKey);
                    }
                }} />
            {notFound && <span role="status" className="text-xs text-muted-foreground">{t('pages.fileManager.preview.noMatch')}</span>}
            <Button variant="ghost" size="icon" className="size-8" aria-label={t('pages.fileManager.preview.previous')} onClick={() => find(true)}><ArrowUp /></Button>
            <Button variant="ghost" size="icon" className="size-8" aria-label={t('pages.fileManager.preview.next')} onClick={() => find()}><ArrowDown /></Button>
            <Button variant="ghost" size="icon" className="size-8" aria-label={t('pages.fileManager.preview.closeFind')} onClick={closeSearch}><X /></Button>
        </div>}
        <div className="file-code-view min-h-0 flex-1" ref={parent} />
    </>;
}
