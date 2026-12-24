import { LoaderCircle, Paperclip, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { formatBytes } from '@/lib/utils';
import type { AgentComposerUploadItem } from './use-agent-uploads';

export function AgentComposerUploads({ items, limitError, onRemove }: {
    items: readonly AgentComposerUploadItem[];
    limitError?: string | null;
    onRemove: (localId: string) => void;
}) {
    const { t } = useTranslation();
    if (!items.length && !limitError) return null;

    return (
        <div className="space-y-1.5" data-testid="agent-composer-uploads">
            {limitError && <p role="alert" className="text-xs text-destructive">{limitError}</p>}
            {items.length > 0 && (
                <div className="flex flex-wrap gap-1.5">
                    {items.map(item => (
                        <div
                            key={item.localId}
                            className={`flex max-w-full items-center gap-1.5 rounded-md border px-2 py-1 text-xs ${
                                item.status === 'error'
                                    ? 'border-destructive/50 bg-destructive/5 text-destructive'
                                    : 'bg-muted/40 text-foreground'
                            }`}
                        >
                            {item.kind === 'image' && item.previewUrl ? (
                                <span className="relative h-8 w-8 shrink-0 overflow-hidden rounded border bg-muted">
                                    <img
                                        src={item.previewUrl}
                                        alt={item.fileName}
                                        className="h-full w-full object-cover"
                                    />
                                    {item.status === 'uploading' && (
                                        <span className="absolute inset-0 flex items-center justify-center bg-background/60">
                                            <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden="true" />
                                        </span>
                                    )}
                                </span>
                            ) : item.status === 'uploading'
                                ? <LoaderCircle className="h-3.5 w-3.5 shrink-0 animate-spin" aria-hidden="true" />
                                : <Paperclip className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />}
                            <div className="flex min-w-0 flex-col">
                                <span className="max-w-44 truncate font-medium" title={item.fileName}>{item.fileName}</span>
                                <span className="flex items-center gap-1 text-[11px] text-muted-foreground">
                                    <span>{formatBytes(item.sizeBytes)}</span>
                                    {item.width != null && item.height != null && (
                                        <span>{item.width}×{item.height}</span>
                                    )}
                                </span>
                            </div>
                            {item.status === 'uploading' && (
                                <span className="sr-only">{t('pages.aiAgent.uploads.uploading')}</span>
                            )}
                            {item.error && (
                                <span role="alert" className="max-w-56 truncate" title={item.error}>{item.error}</span>
                            )}
                            <Button
                                type="button"
                                variant="ghost"
                                size="icon"
                                className="h-5 w-5 shrink-0"
                                aria-label={`${t('pages.aiAgent.uploads.remove')} ${item.fileName}`}
                                title={t('pages.aiAgent.uploads.remove')}
                                onClick={() => onRemove(item.localId)}
                            >
                                <X className="h-3 w-3" aria-hidden="true" />
                            </Button>
                        </div>
                    ))}
                </div>
            )}
        </div>
    );
}
