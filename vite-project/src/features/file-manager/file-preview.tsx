import { Component, lazy, Suspense, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { CodeBlock } from '@/components/code-block';
import { formatBytes } from '@/lib/utils';
import { deskErrorCodeEnum } from '@/services/types';
import { errorCodeOf } from '@/lib/desk-error-i18n';
import { decodePreviewText, previewLimit, type PreviewFormat } from './preview-format';
import type { PreviewCache } from './preview-cache';
import type { PreviewClient } from './preview-client';
import { mediaSource, prepareMediaWorker } from './preview-media';

export interface PreviewTarget { name: string; path: string; size?: number; format: PreviewFormat }
type Content =
    | { type: 'text'; text: string }
    | { type: 'object'; url: string }
    | { type: 'media'; source: ReturnType<typeof mediaSource> }
    | { type: 'error'; message: string };

function errorMessageKey(error: unknown, fallback = 'pages.fileManager.preview.failed') {
    if (error instanceof RangeError) return 'pages.fileManager.preview.tooLarge';
    switch (errorCodeOf(error)) {
        case deskErrorCodeEnum.FILE_PATH_NOT_FOUND: return 'pages.fileManager.preview.notFound';
        case deskErrorCodeEnum.PERMISSION_ERROR: return 'pages.fileError.transferDenied';
        case deskErrorCodeEnum.TIMEOUT: return 'pages.fileError.transferStalled';
        case deskErrorCodeEnum.NOT_IMPLEMENTED_YET: return 'pages.desk.fileUpload.unsupported';
        default: return fallback;
    }
}

const TextPreview = lazy(() => import('./text-preview'));

class TextFallback extends Component<{ text: string; children: React.ReactNode }, { failed: boolean }> {
    state = { failed: false };
    static getDerivedStateFromError() { return { failed: true }; }
    render() {
        return this.state.failed ? <CodeBlock text={this.props.text} expanded format="text" /> : this.props.children;
    }
}

interface PreviewProps {
    cache?: PreviewCache;
    file: PreviewTarget;
    prepare(signal: AbortSignal): Promise<PreviewClient>;
    close(): void;
    download(): void;
    trigger: HTMLElement | null;
}

export function FilePreview(props: PreviewProps) {
    return <PreviewDialog key={props.file.path} {...props} />;
}

function PreviewDialog({ file, cache, prepare, close, download, trigger }: PreviewProps) {
    const [searching, setSearching] = useState(false);
    const { t } = useTranslation();
    const [content, setContent] = useState<Content>();
    const [bytes, setBytes] = useState(0);
    const [waiting, setWaiting] = useState(false);
    const { kind, mime } = file.format;
    useEffect(() => {
        const controller = new AbortController();
        const { signal } = controller;
        let url: string | undefined;
        let failureKey = 'pages.fileManager.preview.failed';
        const load = async () => {
            if (kind === 'audio' || kind === 'video') {
                failureKey = 'pages.fileManager.preview.mediaUnavailable';
                if (!document.createElement(kind).canPlayType(mime)) throw new Error();
                const base = await prepareMediaWorker(signal);
                failureKey = 'pages.fileManager.preview.failed';
                const client = await prepare(signal);
                const reader = await client.open(file.path, signal, () => setWaiting(true));
                signal.throwIfAborted();
                const source = mediaSource(base, reader, mime, signal, error => {
                    if (signal.aborted) return;
                    setContent({ type: 'error', message: t(errorMessageKey(error)) });
                });
                setContent({ type: 'media', source });
                return;
            }
            const limit = previewLimit(kind);
            if (file.size != null && file.size > limit) throw new RangeError();
            const client = await prepare(signal);
            const blob = await client.blob(file.path, mime, limit, signal, setBytes, () => setWaiting(true), cache);
            signal.throwIfAborted();
            if (kind === 'text') {
                failureKey = 'pages.fileManager.preview.encoding';
                const text = decodePreviewText(await blob.arrayBuffer());
                signal.throwIfAborted();
                setContent({ type: 'text', text });
            } else {
                if (kind === 'pdf' && await blob.slice(0, 5).text() !== '%PDF-') throw new Error();
                signal.throwIfAborted();
                url = URL.createObjectURL(blob);
                setContent({ type: 'object', url });
            }
        };
        load().catch(error => {
            if (signal.aborted) return;
            setContent({ type: 'error', message: t(errorMessageKey(error, failureKey)) });
        });
        return () => { controller.abort(); if (url) URL.revokeObjectURL(url); };
    }, [cache, file, kind, mime, prepare, t]);
    const failed = () => setContent({ type: 'error', message: t('pages.fileManager.preview.failed') });
    const player = content?.type === 'media' && {
        src: content.source.url, controls: true, preload: 'metadata',
        onPlay: content.source.play, onPause: content.source.pause, onSeeking: content.source.seek,
        onProgress: (event: React.SyntheticEvent<HTMLMediaElement>) => content.source.update(event.currentTarget),
        onTimeUpdate: (event: React.SyntheticEvent<HTMLMediaElement>) => content.source.update(event.currentTarget),
        onError: () => { content.source.dispose(); failed(); },
    };
    return <Dialog open onOpenChange={open => { if (!open) close(); }}>
        <DialogContent aria-describedby={undefined}
            className="flex h-dvh max-w-none flex-col gap-3 p-4 sm:h-[85dvh] sm:max-w-4xl"
            onEscapeKeyDown={event => {
                if (searching) {
                    event.preventDefault();
                    setSearching(false);
                }
            }}
            onCloseAutoFocus={event => { event.preventDefault(); trigger?.focus({ preventScroll: true }); }}>
            <DialogHeader className="min-w-0 pr-8"><DialogTitle className="truncate">{file.name}</DialogTitle></DialogHeader>
            <div className="min-h-0 flex-1 overflow-auto">
                {!content && <p role="status">{t(waiting && !bytes ? 'pages.desk.fileUpload.awaiting_approval' : 'common.loading')} {bytes > 0 && formatBytes(bytes)}</p>}
                {content?.type === 'error' && <p role="alert">{content.message}</p>}
                {content?.type === 'text' && <TextFallback text={content.text}>
                    <Suspense fallback={<p role="status">{t('common.loading')}</p>}>
                        <TextPreview name={file.name} text={content.text} searching={searching} setSearching={setSearching} />
                    </Suspense>
                </TextFallback>}
                {content?.type === 'object' && (kind === 'pdf'
                    ? (navigator.pdfViewerEnabled && <iframe className="h-full w-full" title={file.name} src={content.url} />)
                    : <img alt={file.name} className="mx-auto max-h-full max-w-full object-contain" src={content.url} onError={failed} />)}
                {player && (kind === 'video' ? <video className="h-full w-full" {...player} playsInline />
                    : <audio className="w-full" {...player} />)}
            </div>
            <div className="flex justify-end gap-2">
                {kind === 'pdf' && content?.type === 'object' && <Button asChild variant="outline">
                    <a href={content.url} target="_blank" rel="noopener noreferrer">{t('pages.fileManager.preview.openPdf')}</a>
                </Button>}
                <Button variant="outline" onClick={download}>{t('pages.fileManager.download')}</Button>
            </div>
        </DialogContent>
    </Dialog>;
}
